//! Drawing: rounded shapes, bitmaps and text into a [`FrameBuffer`].
//!
//! Coordinates are logical pixels; every operation scales them by the frame's
//! own scale, so the result has full device resolution.

use crate::animation::{FrameBuffer, dwrite};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, CreateFontW,
    DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE,
    DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, FONT_CHARSET, FONT_CLIP_PRECISION,
    FONT_OUTPUT_PRECISION, FONT_QUALITY, GetDC, HGDIOBJ, ReleaseDC, SelectObject, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::core::PCWSTR;

/// Maps one logical design unit to device pixels for `frame`. At 1.0 this
/// is the identity, so unscaled frames render bit-identically to before.
pub(crate) fn sx(frame: &FrameBuffer, v: i32) -> i32 {
    (v as f32 * frame.scale).round() as i32
}

/// Same for unsigned extents (sizes, radii, font heights).
pub(crate) fn su(frame: &FrameBuffer, v: u32) -> u32 {
    ((v as f32 * frame.scale).round() as i64).clamp(0, i64::from(u32::MAX)) as u32
}

pub fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0).max(f32::EPSILON)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Composites a premultiplied content frame over `dst`, offset by (`dx`,
/// `dy`) and scaled by a global `alpha` (0-255). This is how content rides
/// a morph: the entering presentation fades in and slides into place while
/// the container is still springing. `dx` carries whole-frame effects like
/// the failed-turn shake.
pub fn blend_frame_over(dst: &mut FrameBuffer, content: &FrameBuffer, dx: i32, dy: i32, alpha: u8) {
    if alpha == 0 || content.width == 0 || content.height == 0 {
        return;
    }
    // Both buffers share device dimensions; the ride offset reads logical.
    let (dx, dy) = (sx(dst, dx), sx(dst, dy));
    let scale = u32::from(alpha);
    for y in 0..content.height as i32 {
        let ty = y + dy;
        if ty < 0 || ty >= dst.height as i32 {
            continue;
        }
        for x in 0..content.width as i32 {
            let tx = x + dx;
            if tx < 0 || tx >= dst.width as i32 {
                continue;
            }
            let si = ((y * content.width as i32 + x) * 4) as usize;
            let pixel = &content.pixels_pbgra[si..si + 4];
            if pixel[3] == 0 {
                continue;
            }
            blend_pixel(
                dst,
                tx as u32,
                ty as u32,
                [
                    (u32::from(pixel[0]) * scale / 255) as u8,
                    (u32::from(pixel[1]) * scale / 255) as u8,
                    (u32::from(pixel[2]) * scale / 255) as u8,
                    (u32::from(pixel[3]) * scale / 255) as u8,
                ],
            );
        }
    }
}

/// Bilinear sample of a premultiplied BGRA frame at fractional source
/// coordinates. Taps clamp to the edge texel, so the four weights always sum
/// to one. Filtering premultiplied components (alpha included) keeps the
/// result a valid premultiplied texel — the same rule the GIF compositor
/// relies on — so filtered edges composite exactly like authored ones.
fn sample_bilinear(src: &FrameBuffer, fx: f32, fy: f32) -> [u8; 4] {
    sample_bilinear_pixels(&src.pixels_pbgra, src.width, src.height, fx, fy)
}

fn sample_bilinear_pixels(pixels: &[u8], width: u32, height: u32, fx: f32, fy: f32) -> [u8; 4] {
    if width == 0 || height == 0 || pixels.len() < (width as usize * height as usize * 4) {
        return [0, 0, 0, 0];
    }
    let fx = fx.clamp(0.0, width as f32 - 1.0);
    let fy = fy.clamp(0.0, height as f32 - 1.0);
    let x0 = fx.floor() as u32;
    let y0 = fy.floor() as u32;
    let x1 = (x0 + 1).min(width - 1);
    let y1 = (y0 + 1).min(height - 1);
    let tx = fx - fx.floor();
    let ty = fy - fy.floor();
    let tap = |x: u32, y: u32| -> [f32; 4] {
        let i = ((y * width + x) * 4) as usize;
        [
            f32::from(pixels[i]),
            f32::from(pixels[i + 1]),
            f32::from(pixels[i + 2]),
            f32::from(pixels[i + 3]),
        ]
    };
    let taps = [tap(x0, y0), tap(x1, y0), tap(x0, y1), tap(x1, y1)];
    let weights = [
        (1.0 - tx) * (1.0 - ty),
        tx * (1.0 - ty),
        (1.0 - tx) * ty,
        tx * ty,
    ];
    let mut out = [0u8; 4];
    for ch in 0..4 {
        let mut acc = 0.0f32;
        for (tap, weight) in taps.iter().zip(weights.iter()) {
            acc += tap[ch] * weight;
        }
        out[ch] = acc.round().clamp(0.0, 255.0) as u8;
    }
    out
}

/// Resamples `src` to exactly (`w`, `h`) with bilinear filtering. Sizes are
/// device pixels (pass-through, never scaled): dest pixel
/// centers map into source space, so a downscale averages source texels and
/// an upscale ramps between them instead of stair-stepping. The 1:1 case
/// lands exactly on texel centers and copies.
pub fn resample_bilinear(src: &FrameBuffer, w: u32, h: u32) -> FrameBuffer {
    let mut out = FrameBuffer {
        width: w,
        height: h,
        pixels_pbgra: vec![0u8; (w as usize) * (h as usize) * 4],
        scale: src.scale,
    };
    if src.width == 0 || src.height == 0 || w == 0 || h == 0 {
        return out;
    }
    for ty in 0..h {
        let fy = (ty as f32 + 0.5) * src.height as f32 / h as f32 - 0.5;
        for tx in 0..w {
            let fx = (tx as f32 + 0.5) * src.width as f32 / w as f32 - 0.5;
            let px = sample_bilinear(src, fx, fy);
            let i = ((ty * w + tx) * 4) as usize;
            out.pixels_pbgra[i..i + 4].copy_from_slice(&px);
        }
    }
    out
}

/// Blits a premultiplied BGRA frame with squircle rounded corners.
pub fn blit_rounded(
    frame: &mut FrameBuffer,
    src: &FrameBuffer,
    x: i32,
    y: i32,
    tw: u32,
    th: u32,
    radius: u32,
) {
    blit_rounded_pixels(
        frame,
        &src.pixels_pbgra,
        src.width,
        src.height,
        x,
        y,
        tw,
        th,
        radius,
    );
}

/// Allocation-free rounded blit for borrowed thumbnail/task pixel buffers.
#[allow(clippy::too_many_arguments)]
pub fn blit_rounded_pixels(
    frame: &mut FrameBuffer,
    src: &[u8],
    src_width: u32,
    src_height: u32,
    x: i32,
    y: i32,
    tw: u32,
    th: u32,
    radius: u32,
) {
    if src_width == 0 || src_height == 0 || tw == 0 || th == 0 {
        return;
    }
    let (x, y, tw, th) = (sx(frame, x), sx(frame, y), su(frame, tw), su(frame, th));
    let r = su(frame, radius).min(tw / 2).min(th / 2) as f32;
    for ty in 0..th as i32 {
        let dst_y = y + ty;
        if dst_y < 0 || dst_y >= frame.height as i32 {
            continue;
        }
        let fy = ty as f32 + 0.5;
        for tx in 0..tw as i32 {
            let dst_x = x + tx;
            if dst_x < 0 || dst_x >= frame.width as i32 {
                continue;
            }
            let fx = tx as f32 + 0.5;
            let sd = signed_distance_rounded_rect(fx, fy, tw as f32, th as f32, r, false);
            let cov = ((0.5 - sd).clamp(0.0, 1.0) * 255.0) as u32;
            if cov == 0 {
                continue;
            }
            let sample_x = (tx as f32 + 0.5) * src_width as f32 / tw as f32 - 0.5;
            let sample_y = (ty as f32 + 0.5) * src_height as f32 / th as f32 - 0.5;
            let pixel = sample_bilinear_pixels(src, src_width, src_height, sample_x, sample_y);
            let alpha = (pixel[3] as u32 * cov / 255) as u8;
            if alpha == 0 {
                continue;
            }
            blend_pixel(
                frame,
                dst_x as u32,
                dst_y as u32,
                [
                    (pixel[0] as u32 * cov / 255) as u8,
                    (pixel[1] as u32 * cov / 255) as u8,
                    (pixel[2] as u32 * cov / 255) as u8,
                    alpha,
                ],
            );
        }
    }
}

/// Renders native Windows GDI antialiased text into the frame. Position,
/// width, and size read logical; glyphs rasterize from the scaled size (at
/// 2x scratch and downsampled on blend), so text lands at full device
/// resolution instead of being filtered up afterwards.
pub use super::dwrite::Face;
pub use super::text_cache::Align;

/// Text for the shell's panels: digits all take the same width, so a changing
/// number stays put, and capitals sit on the middle of `rect`, level with an
/// icon beside them.
#[allow(clippy::too_many_arguments)]
pub fn draw_label(
    frame: &mut FrameBuffer,
    text: &str,
    rect: (i32, i32, u32, u32),
    font_size: i32,
    bold: bool,
    color: [u8; 4],
    align: Align,
    face: Face,
) {
    draw_aligned(
        frame, text, rect, font_size, bold, color, align, true, "", face,
    );
}

/// Centred text in an installed font of the user's choice; the shell's own
/// when `family` is empty.
pub fn draw_label_in(
    frame: &mut FrameBuffer,
    text: &str,
    rect: (i32, i32, u32, u32),
    font_size: i32,
    color: [u8; 4],
    family: &str,
) {
    // The adjustments a label gets are measured on the shell's fonts.
    let label = family.is_empty();
    draw_aligned(
        frame,
        text,
        rect,
        font_size,
        false,
        color,
        Align::Centre,
        label,
        family,
        Face::Text,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_aligned(
    frame: &mut FrameBuffer,
    text: &str,
    rect: (i32, i32, u32, u32),
    font_size: i32,
    bold: bool,
    color: [u8; 4],
    align: Align,
    label: bool,
    family: &str,
    face: Face,
) {
    let (x, y, max_w, height) = rect;
    if text.is_empty() || max_w == 0 || font_size <= 0 {
        return;
    }
    // Icon glyphs live in the private-use area, which text fonts leave empty.
    let icons = text.chars().all(|c| ('\u{E000}'..='\u{F8FF}').contains(&c));
    let style = (label && !icons)
        .then(|| dwrite::style(face, font_size, bold))
        .flatten();
    let size_dp = style.as_ref().map_or(font_size as f32, |(_, size)| *size);
    let style_id = style.as_ref().map_or(0, |(style, _)| style.id);
    let (x, y, max_w, font_size) = (
        sx(frame, x),
        sx(frame, y),
        su(frame, max_w),
        (size_dp * frame.scale).round() as i32,
    );
    let h = su(frame, height);
    let w = max_w;
    if let Some(mask) =
        super::text_cache::get(text, w, h, font_size, bold, align, label, family, style_id)
    {
        paint_text_mask(frame, &mask, x, y, color);
        return;
    }
    let key = super::text_cache::TextKey {
        text: text.to_owned(),
        width: w,
        height: h,
        font_size,
        bold,
        align,
        label,
        family: family.to_owned(),
        style: style_id,
    };
    if let Some((style, _)) = style
        && let Some(mask) = dwrite::mask(text, (w, h), &style, font_size, align)
    {
        let mask = super::text_cache::insert(key, mask);
        paint_text_mask(frame, &mask, x, y, color);
        return;
    }
    // Supersampled scratch dimensions. The 2x2 box average in the blend loop
    // below is what turns the extra raster into extra edge information.
    let (sw, sh) = (w * 2, h * 2);

    // Segoe UI Variable's 1 is narrower than its other digits. Segoe UI has the
    // same measurements with even digits.
    let number =
        label && text.chars().any(|c| c.is_ascii_digit()) && !text.chars().any(char::is_alphabetic);
    let font_name = crate::win_util::encode_wide(if !family.is_empty() {
        family
    } else if icons {
        "Segoe Fluent Icons"
    } else if number {
        "Segoe UI"
    } else {
        "Segoe UI Variable Text"
    });
    let weight = if bold { 700 } else { 400 };
    let font = unsafe {
        CreateFontW(
            -font_size * 2,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            FONT_CHARSET(0),
            FONT_OUTPUT_PRECISION(0),
            FONT_CLIP_PRECISION(0),
            FONT_QUALITY(4), // ANTIALIASED_QUALITY: grayscale AA. ClearType
            // subpixel rendering assumes an opaque background and fringes on
            // a transparent layered window; grayscale stays neutral.
            0,
            PCWSTR(font_name.as_ptr()),
        )
    };
    if font.is_invalid() {
        return;
    }

    let screen_dc = unsafe { GetDC(Some(HWND::default())) };
    if screen_dc.is_invalid() {
        let _ = unsafe { DeleteObject(HGDIOBJ(font.0)) };
        return;
    }
    let memory_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
    if memory_dc.is_invalid() {
        let _ = unsafe { ReleaseDC(None, screen_dc) };
        let _ = unsafe { DeleteObject(HGDIOBJ(font.0)) };
        return;
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: sw as i32,
            biHeight: -(sh as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    let dib =
        unsafe { CreateDIBSection(Some(memory_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) };
    let Ok(dib) = dib else {
        let _ = unsafe { DeleteDC(memory_dc) };
        let _ = unsafe { ReleaseDC(None, screen_dc) };
        let _ = unsafe { DeleteObject(HGDIOBJ(font.0)) };
        return;
    };
    if bits.is_null() {
        let _ = unsafe { DeleteObject(HGDIOBJ(dib.0)) };
        let _ = unsafe { DeleteDC(memory_dc) };
        let _ = unsafe { ReleaseDC(None, screen_dc) };
        let _ = unsafe { DeleteObject(HGDIOBJ(font.0)) };
        return;
    }

    let prev_obj = unsafe { SelectObject(memory_dc, HGDIOBJ(dib.0)) };
    let prev_font = unsafe { SelectObject(memory_dc, HGDIOBJ(font.0)) };

    let total_bytes = (sw * sh * 4) as usize;
    unsafe {
        std::ptr::write_bytes(bits as *mut u8, 0, total_bytes);
        SetBkMode(memory_dc, TRANSPARENT);
        SetTextColor(memory_dc, windows::Win32::Foundation::COLORREF(0x00FFFFFF));
    }

    // In both fonts the middle of a capital is 0.064 em below the middle of
    // the line. The raster is at twice the size.
    let lift = if label && !icons {
        (font_size as f32 * 2.0 * 0.064).round() as i32
    } else {
        0
    };
    let mut rect = RECT {
        left: 0,
        top: -lift,
        right: sw as i32,
        bottom: sh as i32 - lift,
    };
    let mut wide_text = crate::win_util::encode_wide(text);
    if wide_text.ends_with(&[0]) {
        wide_text.pop();
    }
    unsafe {
        DrawTextW(
            memory_dc,
            &mut wide_text,
            &mut rect,
            match align {
                Align::Left => DT_LEFT,
                Align::Centre => DT_CENTER,
                Align::Right => DT_RIGHT,
            } | DT_NOPREFIX
                | DT_SINGLELINE
                | DT_END_ELLIPSIS
                | DT_VCENTER,
        );
    }

    let src_slice = unsafe { std::slice::from_raw_parts(bits as *const u8, total_bytes) };

    let mut mask = Vec::new();
    for row in 0..h as i32 {
        for col in 0..w as i32 {
            // Box-average the 2x2 supersampled block into one coverage
            // value: luminance per tap, then the mean of four. Grayscale AA
            // keeps channels in agreement, so no subpixel fringes survive.
            let mut acc = 0u32;
            for dy in 0..2i32 {
                for dx in 0..2i32 {
                    let src_idx = (((row * 2 + dy) * sw as i32 + (col * 2 + dx)) * 4) as usize;
                    acc += u32::from(src_slice[src_idx]) * 77
                        + u32::from(src_slice[src_idx + 1]) * 150
                        + u32::from(src_slice[src_idx + 2]) * 29;
                }
            }
            let val = ((acc / 4 + 128) / 256) as u8;
            if val == 0 {
                continue;
            }
            if let (Ok(cx), Ok(cy)) = (u16::try_from(col), u16::try_from(row)) {
                mask.push((cx, cy, val));
            }
        }
    }

    unsafe {
        let _ = SelectObject(memory_dc, prev_font);
        let _ = SelectObject(memory_dc, prev_obj);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(memory_dc);
        let _ = ReleaseDC(None, screen_dc);
        let _ = DeleteObject(HGDIOBJ(font.0));
    }
    let mask = super::text_cache::insert(key, mask);
    paint_text_mask(frame, &mask, x, y, color);
}

fn paint_text_mask(
    frame: &mut FrameBuffer,
    mask: &super::text_cache::Coverage,
    x: i32,
    y: i32,
    color: [u8; 4],
) {
    for &(col, row, coverage) in mask {
        let tx = x + col as i32;
        let ty = y + row as i32;
        if tx < 0 || ty < 0 || tx >= frame.width as i32 || ty >= frame.height as i32 {
            continue;
        }
        let alpha = u32::from(coverage) * u32::from(color[3]) / 255;
        let pixel = [
            (u32::from(color[0]) * alpha / 255) as u8,
            (u32::from(color[1]) * alpha / 255) as u8,
            (u32::from(color[2]) * alpha / 255) as u8,
            alpha as u8,
        ];
        blend_pixel(frame, tx as u32, ty as u32, pixel);
    }
}

/// Blits a premultiplied BGRA frame (the termielle face) scaled to
/// (tw, th) at (x, y), bilinear-filtered so downscaled faces and thumbnails
/// average source texels instead of dropping rows and columns.
pub fn blit_scaled(frame: &mut FrameBuffer, src: &FrameBuffer, x: i32, y: i32, tw: u32, th: u32) {
    if src.width == 0 || src.height == 0 || tw == 0 || th == 0 {
        return;
    }
    // Dest rect reads logical; source texels are sampled by the device-size
    // ratio, so the filter stays correct at any authoring scale.
    let (x, y, tw, th) = (sx(frame, x), sx(frame, y), su(frame, tw), su(frame, th));
    for ty in 0..th as i32 {
        let dst_y = y + ty;
        if dst_y < 0 || dst_y >= frame.height as i32 {
            continue;
        }
        let fy = (ty as f32 + 0.5) * src.height as f32 / th as f32 - 0.5;
        for tx in 0..tw as i32 {
            let dst_x = x + tx;
            if dst_x < 0 || dst_x >= frame.width as i32 {
                continue;
            }
            let fx = (tx as f32 + 0.5) * src.width as f32 / tw as f32 - 0.5;
            let px = sample_bilinear(src, fx, fy);
            if px[3] == 0 {
                continue;
            }
            blend_pixel(frame, dst_x as u32, dst_y as u32, px);
        }
    }
}

/// Draws a smooth rounded rectangle / card with an anti-aliased fill and border.
///
/// `bg`/`border` are straight-alpha BGRA; they are premultiplied here for the
/// PBGRA frame.
#[allow(clippy::too_many_arguments)] // paint ops take explicit geometry; a struct would churn every call site.
pub fn draw_rounded_rect(
    frame: &mut FrameBuffer,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    radius: u32,
    bg: [u8; 4],
    border: [u8; 4],
) {
    if w == 0 || h == 0 {
        return;
    }
    let (sx_val, sy_val, sw_val, sh_val) = (sx(frame, x), sx(frame, y), su(frame, w), su(frame, h));
    let r = (su(frame, radius) as f32)
        .min(sw_val as f32 / 2.0)
        .min(sh_val as f32 / 2.0);
    let stroke = 1.0 * frame.scale;
    let edge = stroke.ceil() as i32 + 1;
    let corner = edge.max(r.ceil() as i32 + 1);

    for ty in 0..sh_val as i32 {
        let py = sy_val + ty;
        if py < 0 || py >= frame.height as i32 {
            continue;
        }
        let fy = ty as f32 + 0.5;
        // The middle of a row is solid; only its ends need the distance maths.
        let from_edge = ty.min(sh_val as i32 - 1 - ty);
        let inset = if from_edge >= corner {
            edge
        } else if from_edge >= edge {
            corner
        } else {
            sw_val as i32
        };
        let solid_start = (sx_val + inset).clamp(0, frame.width as i32);
        let solid_end = (sx_val + sw_val as i32 - inset).clamp(0, frame.width as i32);
        if solid_start < solid_end {
            fill_span(frame, py as u32, solid_start as u32..solid_end as u32, bg);
        }
        let paint_edge_x = |tx: i32, frame: &mut FrameBuffer| {
            let px = sx_val + tx;
            if px < 0 || px >= frame.width as i32 {
                return;
            }
            let fx = tx as f32 + 0.5;
            let sd = signed_distance_rounded_rect(fx, fy, sw_val as f32, sh_val as f32, r, false);
            let cov = ((0.5 - sd).clamp(0.0, 1.0) * 255.0) as u32;
            if cov == 0 {
                return;
            }
            let paint = |c: [u8; 4]| {
                let a = c[3] as u32;
                [
                    (c[0] as u32 * a * cov / 65025) as u8,
                    (c[1] as u32 * a * cov / 65025) as u8,
                    (c[2] as u32 * a * cov / 65025) as u8,
                    (a * cov / 255) as u8,
                ]
            };
            let color = if border[3] > 0 && sd >= -stroke {
                paint(border)
            } else if bg[3] > 0 {
                paint(bg)
            } else {
                return;
            };
            blend_pixel(frame, px as u32, py as u32, color);
        };
        if solid_start < solid_end {
            let left_end = (solid_start - sx_val).clamp(0, sw_val as i32);
            let right_start = (solid_end - sx_val).clamp(left_end, sw_val as i32);
            for tx in 0..left_end {
                paint_edge_x(tx, frame);
            }
            for tx in right_start..sw_val as i32 {
                paint_edge_x(tx, frame);
            }
        } else {
            for tx in 0..sw_val as i32 {
                paint_edge_x(tx, frame);
            }
        }
    }
}

#[inline]
fn div255(v: u32) -> u32 {
    (v + (v >> 8) + 1) >> 8
}

/// Blends the straight-alpha `color` over one row's `xs`, which must lie
/// inside the frame.
fn fill_span(frame: &mut FrameBuffer, y: u32, xs: std::ops::Range<u32>, color: [u8; 4]) {
    let a = u32::from(color[3]);
    if a == 0 {
        return;
    }
    let at = |x: u32| ((y * frame.width + x) * 4) as usize;
    let (start, end) = (at(xs.start), at(xs.end));
    if a == 255 {
        let opaque = [color[0], color[1], color[2], 255];
        for px in frame.pixels_pbgra[start..end].chunks_exact_mut(4) {
            px.copy_from_slice(&opaque);
        }
        return;
    }
    let inv = 255 - a;
    let src = [color[0], color[1], color[2], 255].map(|c| div255(u32::from(c) * a));
    for px in frame.pixels_pbgra[start..end].chunks_exact_mut(4) {
        for (dst, s) in px.iter_mut().zip(src) {
            *dst = (s + div255(u32::from(*dst) * inv)).min(255) as u8;
        }
    }
}

/// Draws a smooth cubic-Hermite vertical fade strip over `rect` (logical dp)
/// blending `tint_bgra` from ~90% at the outer edge down to 0% at the inner edge.
pub(crate) fn draw_vertical_fade(
    frame: &mut FrameBuffer,
    rect: (i32, i32, u32, u32),
    tint_bgra: [u8; 4],
    from_top: bool,
) {
    let (x, y, w, h) = rect;
    if w == 0 || h == 0 || frame.width == 0 || frame.height == 0 {
        return;
    }
    let sx0 = sx(frame, x).clamp(0, frame.width as i32) as u32;
    let sy0 = sx(frame, y).clamp(0, frame.height as i32) as u32;
    let sx1 = sx(frame, x + w as i32).clamp(0, frame.width as i32) as u32;
    let sy1 = sx(frame, y + h as i32).clamp(0, frame.height as i32) as u32;
    if sx0 >= sx1 || sy0 >= sy1 {
        return;
    }
    let span_y = (sy1 - sy0) as f32;
    let max_alpha = 0.90f32;
    for py in sy0..sy1 {
        let frac = ((py - sy0) as f32 + 0.5) / span_y;
        let t = if from_top { 1.0 - frac } else { frac };
        let a = (smoothstep(0.0, 1.0, t) * max_alpha * 255.0).round() as u8;
        if a == 0 {
            continue;
        }
        fill_span(
            frame,
            py,
            sx0..sx1,
            [tint_bgra[0], tint_bgra[1], tint_bgra[2], a],
        );
    }
}

/// Draws a sleek horizontal mini progress bar with rounded ends.
#[allow(clippy::too_many_arguments)] // same paint-op convention as draw_rounded_rect.
pub fn draw_progress_bar(
    frame: &mut FrameBuffer,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    pct: u8,
    track_color: [u8; 4],
    fill_color: [u8; 4],
) {
    if w == 0 || h == 0 {
        return;
    }
    let r = (h / 2).max(1);
    draw_rounded_rect(frame, x, y, w, h, r, track_color, [0, 0, 0, 0]);
    if pct > 0 {
        let fill_w = ((w as f32 * (pct.min(100) as f32 / 100.0)).round() as u32)
            .max(h.min(w))
            .min(w);
        draw_rounded_rect(frame, x, y, fill_w, h, r, fill_color, [0, 0, 0, 0]);
    }
}

// ---- geometry helpers -----------------------------------------------------

fn signed_distance_rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32, attached: bool) -> f32 {
    // Transform to centered coordinates with origin at rect center
    // For notch attached, top edge is flat y=0, so rect is [0,w] x [0,h] with bottom rounding only.
    // For island, full rounding.
    if attached {
        // Flat top, rounded bottom: shape = rect minus top corners
        // Inside if x in [0,w] and y in [0,h] and (not in top corner outside? top is square so no rounding)
        // Bottom corners: distance to (r, h-r) and (w-r, h-r)
        if x < 0.0 || x >= w || y < 0.0 || y >= h {
            // Outside bounding box — compute distance to closest edge/corner
            let dx = (if x < 0.0 {
                -x
            } else if x >= w {
                x - w + 1.0
            } else {
                0.0
            })
            .max(0.0);
            let dy = (if y < 0.0 {
                -y
            } else if y >= h {
                y - h + 1.0
            } else {
                0.0
            })
            .max(0.0);
            if dx == 0.0 && dy == 0.0 {
                // Actually inside but near edge
                -1.0
            } else if y >= h - r && (x < r || x >= w - r) {
                let cx = if x < r { r } else { w - r };
                let cy = h - r;
                ((x - cx).powi(2) + (y - cy).powi(2)).sqrt() - r
            } else {
                (dx * dx + dy * dy).sqrt()
            }
        } else if y < h - r {
            // Upper part (square)
            -f32::min(
                f32::min(x + 0.5, w - x - 0.5),
                f32::min(y + 0.5, h - y - 0.5),
            )
        } else if x >= r && x < w - r {
            // Center bottom strip
            -f32::min(x + 0.5, w - x - 0.5).min(h - y - 0.5)
        } else {
            // Corner arcs
            let cx = if x < r { r } else { w - r };
            let cy = h - r;
            ((x - cx).powi(2) + (y - cy).powi(2)).sqrt() - r
        }
    } else {
        // Full pill: standard rounded rect SDF
        let half_w = w / 2.0;
        let half_h = h / 2.0;
        let cx = half_w;
        let cy = half_h;
        let px = (x - cx).abs() - (half_w - r);
        let py = (y - cy).abs() - (half_h - r);
        let ax = px.max(0.0);
        let ay = py.max(0.0);
        let outside = (ax * ax + ay * ay).sqrt();
        let inside = px.max(py).min(0.0);
        outside + inside - r
    }
}

// ---- pixel helpers --------------------------------------------------------

fn blend_pixel(frame: &mut FrameBuffer, x: u32, y: u32, src: [u8; 4]) {
    if x >= frame.width || y >= frame.height {
        return;
    }
    let idx = ((y * frame.width + x) * 4) as usize;
    let dst = &mut frame.pixels_pbgra[idx..idx + 4];
    // src is premultiplied, blend over dst (also premultiplied)
    let sa = src[3] as u32;
    let ia = 255 - sa;
    dst[0] = (src[0] as u32 + dst[0] as u32 * ia / 255).min(255) as u8;
    dst[1] = (src[1] as u32 + dst[1] as u32 * ia / 255).min(255) as u8;
    dst[2] = (src[2] as u32 + dst[2] as u32 * ia / 255).min(255) as u8;
    dst[3] = (sa + dst[3] as u32 * ia / 255) as u8;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rounded rectangle worked out pixel by pixel.
    fn reference(
        frame: &mut FrameBuffer,
        (x, y, w, h): (i32, i32, u32, u32),
        radius: u32,
        bg: [u8; 4],
        border: [u8; 4],
    ) {
        let (x, y, w, h) = (sx(frame, x), sx(frame, y), su(frame, w), su(frame, h));
        let r = (su(frame, radius) as f32)
            .min(w as f32 / 2.0)
            .min(h as f32 / 2.0);
        for ty in 0..h as i32 {
            for tx in 0..w as i32 {
                let sd = signed_distance_rounded_rect(
                    tx as f32 + 0.5,
                    ty as f32 + 0.5,
                    w as f32,
                    h as f32,
                    r,
                    false,
                );
                let cov = ((0.5 - sd).clamp(0.0, 1.0) * 255.0) as u32;
                let c = if border[3] > 0 && sd >= -frame.scale {
                    border
                } else {
                    bg
                };
                let a = u32::from(c[3]);
                let (px, py) = (x + tx, y + ty);
                if cov > 0 && a > 0 && px >= 0 && py >= 0 {
                    let part = |v: u8| (u32::from(v) * a * cov / 65025) as u8;
                    blend_pixel(
                        frame,
                        px as u32,
                        py as u32,
                        [part(c[0]), part(c[1]), part(c[2]), (a * cov / 255) as u8],
                    );
                }
            }
        }
    }

    #[test]
    fn rounded_rects_match_the_per_pixel_shape() {
        let rects = [
            (0, 0, 60, 40),
            (-7, -9, 50, 30),
            (30, 20, 60, 60),
            (5, 5, 6, 30),
            (5, 5, 40, 3),
            (2, 2, 1, 1),
        ];
        for scale in [1.0, 1.25, 1.5, 2.0] {
            for rect in rects {
                for radius in [0, 4, 12, 40] {
                    for (bg, border) in [
                        ([200, 90, 30, 255], [0; 4]),
                        ([200, 90, 30, 140], [250, 250, 250, 60]),
                        ([0; 4], [9, 200, 9, 255]),
                    ] {
                        let mut want = FrameBuffer::default();
                        want.resize_cleared((70.0 * scale) as u32, (50.0 * scale) as u32, scale);
                        for px in want.pixels_pbgra.chunks_exact_mut(4) {
                            px.copy_from_slice(&[40, 50, 60, 180]);
                        }
                        let mut got = FrameBuffer::default();
                        got.resize_cleared(want.width, want.height, scale);
                        got.pixels_pbgra.copy_from_slice(&want.pixels_pbgra);
                        reference(&mut want, rect, radius, bg, border);
                        let (x, y, w, h) = rect;
                        draw_rounded_rect(&mut got, x, y, w, h, radius, bg, border);
                        assert!(
                            got.pixels_pbgra == want.pixels_pbgra,
                            "{rect:?} r{radius} at {scale}x, {bg:?} {border:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn vertical_fade_blends_outer_edge_and_leaves_outside_untouched() {
        let mut frame = FrameBuffer::default();
        frame.resize_cleared(20, 20, 1.0);
        for px in frame.pixels_pbgra.chunks_exact_mut(4) {
            px.copy_from_slice(&[10, 10, 10, 255]);
        }
        let tint = [200, 180, 160, 255];
        draw_vertical_fade(&mut frame, (4, 2, 10, 10), tint, true);

        let pixel = |x: u32, y: u32| {
            let i = ((y * 20 + x) * 4) as usize;
            [
                frame.pixels_pbgra[i],
                frame.pixels_pbgra[i + 1],
                frame.pixels_pbgra[i + 2],
                frame.pixels_pbgra[i + 3],
            ]
        };
        // Top row blends strongly toward tint; bottom row inside fade is nearly untouched.
        assert!(pixel(8, 2)[0] > 160);
        assert!(pixel(8, 11)[0] < 20);
        // Outside rect stays exact base color.
        assert_eq!(pixel(1, 5), [10, 10, 10, 255]);
        assert_eq!(pixel(8, 15), [10, 10, 10, 255]);
    }
}
