//! GDI bitmap helpers shared by both builds: reading a bitmap's size and
//! pixels, turning a shell image into a premultiplied frame, and decoding icons.

use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
    GetObjectW, HBITMAP, HDC, HGDIOBJ, ReleaseDC,
};
use windows::Win32::UI::WindowsAndMessaging::{GetIconInfo, HICON, ICONINFO};

/// Converts a shell image into a premultiplied frame and frees the bitmap.
/// Bitmaps larger than `max_side` on either axis are refused.
pub(crate) fn frame_from_bitmap(
    bitmap: windows::Win32::Graphics::Gdi::HBITMAP,
    max_side: i32,
) -> Option<crate::animation::FrameBuffer> {
    let result = (|| {
        let (width, height) = crate::tasks::bitmap_dims(bitmap)?;
        if width > max_side || height > max_side {
            return None;
        }
        let screen = unsafe { GetDC(None) };
        if screen.is_invalid() {
            return None;
        }
        let pixels = crate::tasks::dib_bits(screen, bitmap, width, height, 32);
        unsafe { ReleaseDC(None, screen) };
        let mut pixels = pixels?;
        let has_alpha = pixels.chunks_exact(4).any(|pixel| pixel[3] != 0);
        for pixel in pixels.chunks_exact_mut(4) {
            if !has_alpha {
                pixel[3] = 255;
            }
            for channel in 0..3 {
                pixel[channel] = (u16::from(pixel[channel]) * u16::from(pixel[3]) / 255) as u8;
            }
        }
        Some(crate::animation::FrameBuffer {
            width: width as u32,
            height: height as u32,
            pixels_pbgra: pixels,
            scale: 1.0,
        })
    })();
    let _ = unsafe { DeleteObject(bitmap.into()) };
    result
}

/// Native icon dimensions from a GDI bitmap handle.
pub(crate) fn bitmap_dims(hbm: HBITMAP) -> Option<(i32, i32)> {
    let mut bm = BITMAP::default();
    if unsafe {
        GetObjectW(
            HGDIOBJ(hbm.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some((&raw mut bm).cast()),
        )
    } == 0
    {
        return None;
    }
    (bm.bmWidth > 0 && bm.bmHeight > 0).then_some((bm.bmWidth, bm.bmHeight))
}

/// Reads `h` top-down rows of a GDI bitmap as bytes: 32bpp BGRA, or 1bpp
/// stride-padded rows with MSB first for masks.
pub(crate) fn dib_bits(hdc: HDC, hbm: HBITMAP, w: i32, h: i32, bpp: u16) -> Option<Vec<u8>> {
    let stride = if bpp == 1 {
        (w as usize).div_ceil(32) * 4
    } else {
        w as usize * 4
    };
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: bpp,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = vec![0u8; stride * h as usize];
    let lines = unsafe {
        GetDIBits(
            hdc,
            hbm,
            0,
            h as u32,
            Some(bits.as_mut_ptr() as *mut core::ffi::c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    if lines != h {
        return None;
    }
    Some(bits)
}

/// Combines DrawIconEx image bits with the AND-mask bits into premultiplied
/// BGRA. `mask` is white where the icon is transparent; `mask_valid` tells
/// whether the mask pass succeeded. Classic XOR/AND icons leave image alpha
/// at 0 with the glyph composited on black — the mask (not a blind opaque
/// force) decides those pixels. Alpha-channel icons carry an empty mask, so
/// they keep per-pixel alpha. A failed mask pass leaves image alpha
/// untouched rather than inventing boxes.
fn apply_icon_mask(pixels: &mut [u8], mask: &[u8], mask_valid: bool) {
    for (px, m) in pixels.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
        if mask_valid {
            let luma = (u32::from(m[0]) + u32::from(m[1]) + u32::from(m[2])) / 3;
            if luma > 127 {
                px[0] = 0;
                px[1] = 0;
                px[2] = 0;
                px[3] = 0;
                continue;
            }
        }
        if px[3] == 0 && (px[0] > 0 || px[1] > 0 || px[2] > 0) {
            // Legacy XOR pixel under an opaque mask bit: solid color.
            px[3] = 255;
        } else {
            let a = u32::from(px[3]);
            px[0] = (u32::from(px[0]) * a / 255) as u8;
            px[1] = (u32::from(px[1]) * a / 255) as u8;
            px[2] = (u32::from(px[2]) * a / 255) as u8;
        }
    }
}

/// AND-mask bits (true = transparent) for a `w`x`h` icon mask.
fn and_mask(hdc: HDC, hbm: HBITMAP, w: i32, h: i32) -> Option<Vec<bool>> {
    let bits = dib_bits(hdc, hbm, w, h, 1)?;
    let stride = (w as usize).div_ceil(32) * 4;
    let mut out = Vec::with_capacity((w * h) as usize);
    for y in 0..h as usize {
        for x in 0..w as usize {
            out.push((bits[y * stride + x / 8] >> (7 - (x % 8))) & 1 == 1);
        }
    }
    Some(out)
}

/// Extracts an HICON into premultiplied BGRA at native size: the color
/// bitmap's alpha channel is real for 32bpp icons, and the 1bpp AND mask
/// decides legacy XOR art. Returns `None` for undecodable or
pub(crate) fn decode_icon(hicon: HICON) -> Option<(u32, u32, Vec<u8>)> {
    let mut info = ICONINFO::default();
    if unsafe { GetIconInfo(hicon, &mut info) }.is_err() {
        return None;
    }
    let screen = unsafe { GetDC(None) };
    if screen.is_invalid() {
        free_icon_bitmaps(&info);
        return None;
    }
    let result = decode_icon_bits(screen, &info);
    unsafe {
        let _ = ReleaseDC(None, screen);
    }
    free_icon_bitmaps(&info);
    result
}

/// Frees the caller-owned bitmaps from [`GetIconInfo`].
pub(crate) fn free_icon_bitmaps(info: &ICONINFO) {
    unsafe {
        if !info.hbmColor.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(info.hbmColor.0));
        }
        if !info.hbmMask.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(info.hbmMask.0));
        }
    }
}

/// Core extraction once the device context and icon info are in hand.
fn decode_icon_bits(screen: HDC, info: &ICONINFO) -> Option<(u32, u32, Vec<u8>)> {
    if info.hbmColor.is_invalid() {
        return decode_monochrome_icon(screen, info);
    }
    let (w, h) = bitmap_dims(info.hbmColor)?;
    if w <= 0 || h <= 0 || w > 256 || h > 256 {
        return None;
    }
    let mut pixels = dib_bits(screen, info.hbmColor, w, h, 32)?;
    if pixels.chunks_exact(4).any(|px| px[3] != 0) {
        // True alpha channel (opaque art included): premultiply in place.
        for px in pixels.chunks_exact_mut(4) {
            let a = u32::from(px[3]);
            px[0] = (u32::from(px[0]) * a / 255) as u8;
            px[1] = (u32::from(px[1]) * a / 255) as u8;
            px[2] = (u32::from(px[2]) * a / 255) as u8;
        }
    } else {
        // Legacy XOR art: the AND mask (same dims for color icons) decides.
        // A mismatched mask would shear the image, so bail instead.
        let (mw, mh) = bitmap_dims(info.hbmMask)?;
        if (mw, mh) != (w, h) {
            return None;
        }
        let mask = and_mask(screen, info.hbmMask, w, h)?;
        let mut mask32 = vec![0u8; pixels.len()];
        for (slot, transparent) in mask32.chunks_exact_mut(4).zip(mask.iter()) {
            let v = u8::from(*transparent) * 255;
            slot.copy_from_slice(&[v, v, v, 255]);
        }
        apply_icon_mask(&mut pixels, &mask32, true);
    }
    if !pixels.chunks_exact(4).any(|px| px[3] > 0) {
        return None;
    }
    Some((w as u32, h as u32, pixels))
}

/// Monochrome fallback: no color bitmap, so the mask stacks the AND mask
/// over the XOR image, each `h` tall. White XOR pixels light up.
fn decode_monochrome_icon(screen: HDC, info: &ICONINFO) -> Option<(u32, u32, Vec<u8>)> {
    let (w, mh) = bitmap_dims(info.hbmMask)?;
    if w <= 0 || mh <= 0 || w > 256 || mh > 512 || mh % 2 != 0 {
        return None;
    }
    let h = mh / 2;
    let bits = dib_bits(screen, info.hbmMask, w, mh, 1)?;
    let stride = (w as usize).div_ceil(32) * 4;
    let bit = |x: usize, y: usize| (bits[y * stride + x / 8] >> (7 - (x % 8))) & 1 == 1;
    let mut pixels = vec![0u8; (w * h * 4) as usize];
    let mut visible = false;
    for y in 0..h as usize {
        for x in 0..w as usize {
            let o = (y * w as usize + x) * 4;
            if bit(x, y) {
                // AND set: transparent.
                pixels[o..o + 4].copy_from_slice(&[0, 0, 0, 0]);
            } else {
                visible = true;
                let v = if bit(x, y + h as usize) { 255 } else { 0 };
                pixels[o..o + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
    }
    visible.then_some((w as u32, h as u32, pixels))
}
