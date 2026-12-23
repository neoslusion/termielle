//! The blurred picture behind see-through panels (`shell.json`
//! `appearance.transparency`).
//!
//! Hyprland blurs behind Caelestia's panels. Windows only does that while its
//! own "Transparency effects" are on, and then in square boxes, so the shell
//! does it: slide-in panels take a small copy of the screen as they open, and
//! the bar, frame and island, which sit over the desktop, use the wallpaper.
//! The copy is kept at an eighth of the size, which is most of the blur.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::SystemTime;

use termielle_wm::dotfiles::Transparency;
use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, GetDC, GetMonitorInfoW, HALFTONE, MONITOR_DEFAULTTONEAREST,
    MONITORINFO, MonitorFromPoint, ReleaseDC, SRCCOPY, SelectObject, SetStretchBltMode, StretchBlt,
};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
use windows::core::w;

use crate::animation::FrameBuffer;
use crate::theme::wallpaper::{self, CaelestiaScheme};

/// Screen pixels per pixel of the kept copy.
const SHRINK: i32 = 8;
/// Box blur radius on the kept copy, and how often it runs.
const BLUR_RADIUS: usize = 3;
const BLUR_PASSES: usize = 3;

/// A file and when it was last changed.
pub(super) type Stamp = (PathBuf, Option<SystemTime>);
/// A picture of the moving wallpaper, and the file it shows.
pub(super) type LivePicture = Arc<(Stamp, FrameBuffer)>;

thread_local! {
    static LOOK: Cell<Option<Transparency>> = const { Cell::new(None) };
    /// Opacity of panel backgrounds, as last given by [`styled`].
    static BASE: Cell<u8> = const { Cell::new(255) };
    /// The wallpaper as blurred for each monitor drawn so far.
    static WALLPAPERS: RefCell<Vec<(RECT, Option<Rc<Backdrop>>)>> = const { RefCell::new(Vec::new()) };
    static WALLPAPER: RefCell<Option<Stamp>> = const { RefCell::new(None) };
    /// A picture of the moving wallpaper, while that is in use.
    static LIVE: RefCell<Option<LivePicture>> = const { RefCell::new(None) };
    /// The player shows the moving wallpaper blurred behind the bar and frame.
    static LIVE_BEHIND: Cell<bool> = const { Cell::new(false) };
    static GENERATION: Cell<u64> = const { Cell::new(0) };
    static ISLAND_GENERATION: Cell<u64> = const { Cell::new(0) };
}

/// Sets the look of everything this thread draws.
pub(super) fn set_look(transparency: Transparency) {
    let look = transparency.enabled.then(|| transparency.clamped());
    LOOK.set(look);
    if look.is_none() {
        WALLPAPERS.with_borrow_mut(Vec::clear);
    }
}

pub(super) fn is_on() -> bool {
    LOOK.get().is_some()
}

/// `scheme` with the see-through surfaces the look asks for.
pub(super) fn styled(mut scheme: CaelestiaScheme) -> CaelestiaScheme {
    if let Some(look) = LOOK.get() {
        let light = scheme.bar_tint[1] > 128;
        let alpha = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        scheme.bar_tint[3] = alpha(look.base - if light { 0.1 } else { 0.0 });
        BASE.set(scheme.bar_tint[3]);
        scheme.surface[3] = alpha(look.layers);
        scheme.raised[3] = alpha(look.layers + 0.25);
    }
    scheme
}

/// Changes when the bar and frame need a redraw.
pub(super) fn generation() -> u64 {
    GENERATION.get()
}

/// Changes when the island needs a redraw.
pub(super) fn island_generation() -> u64 {
    ISLAND_GENERATION.get()
}

/// Sets the picture that stands for the moving wallpaper; `None` goes back to
/// Windows' own. With `behind`, the player shows the wallpaper blurred behind
/// the bar and frame, so they only need to be see-through. The island also
/// lies over windows, so it always uses the picture.
pub(super) fn set_live(picture: Option<LivePicture>, behind: bool) {
    let same = LIVE.with_borrow(|old| match (old, &picture) {
        (Some(old), Some(new)) => Arc::ptr_eq(old, new),
        (None, None) => true,
        _ => false,
    });
    let moved = LIVE_BEHIND.replace(behind) != behind;
    if same && !moved {
        return;
    }
    LIVE.set(picture);
    WALLPAPERS.with_borrow_mut(Vec::clear);
    ISLAND_GENERATION.set(ISLAND_GENERATION.get() + 1);
    if moved || !behind {
        GENERATION.set(GENERATION.get() + 1);
    }
}

/// Looks for a new wallpaper; returns whether surfaces need a redraw.
pub(super) fn refresh_wallpaper() -> bool {
    if !is_on() {
        return false;
    }
    let now = wallpaper_stamp();
    let changed = WALLPAPER.with_borrow_mut(|seen| {
        let changed = *seen != now;
        *seen = now;
        changed
    });
    if changed {
        WALLPAPERS.with_borrow_mut(Vec::clear);
        GENERATION.set(GENERATION.get() + 1);
        ISLAND_GENERATION.set(ISLAND_GENERATION.get() + 1);
    }
    changed
}

/// Windows' wallpaper image, or its own copy when the original is gone.
fn wallpaper_stamp() -> Option<Stamp> {
    let path = wallpaper::current_wallpaper_path().or_else(|| {
        let copy = PathBuf::from(std::env::var_os("APPDATA")?)
            .join(r"Microsoft\Windows\Themes\TranscodedWallpaper");
        copy.exists().then_some(copy)
    })?;
    let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
    Some((path, modified))
}

/// Puts the blurred wallpaper of `monitor` under `frame`, a part of the bar or
/// frame shown at `origin`, unless the player shows it there itself.
pub(super) fn under_wallpaper(frame: &mut FrameBuffer, origin: (i32, i32), monitor: RECT) {
    if !LIVE_BEHIND.get() {
        under_island(frame, origin, monitor);
    }
}

/// The same for the island.
pub(super) fn under_island(frame: &mut FrameBuffer, origin: (i32, i32), monitor: RECT) {
    if !is_on() {
        return;
    }
    let backdrop = WALLPAPERS.with_borrow_mut(|all| {
        if let Some((_, found)) = all.iter().find(|(m, _)| *m == monitor) {
            return found.clone();
        }
        let made = Backdrop::from_wallpaper(monitor).map(Rc::new);
        all.push((monitor, made.clone()));
        made
    });
    if let Some(backdrop) = backdrop {
        backdrop.put_under(frame, origin, BASE.get());
    }
}

/// What was on screen behind a slide-in panel when it opened.
#[derive(Default)]
pub(super) struct PanelBackdrop(Option<Backdrop>);

impl PanelBackdrop {
    /// Puts the blurred screen under `frame`. The first call after
    /// [`clear`](Self::clear) copies the screen, so it must come before the
    /// panel is shown.
    pub(super) fn put_under(&mut self, frame: &mut FrameBuffer, origin: (i32, i32)) {
        if !is_on() {
            return;
        }
        if self.0.is_none() {
            let centre = POINT {
                x: origin.0 + frame.width as i32 / 2,
                y: origin.1 + frame.height as i32 / 2,
            };
            self.0 = Backdrop::from_screen(centre);
        }
        if let Some(backdrop) = &self.0 {
            backdrop.put_under(frame, origin, BASE.get());
        }
    }

    pub(super) fn clear(&mut self) {
        self.0 = None;
    }

    /// Bright stripes instead of the screen, for the design previews.
    #[cfg(test)]
    pub(super) fn sample(area: RECT) -> Self {
        let (w, h) = Backdrop::small_size(area);
        let pixels = (0..w * h)
            .flat_map(|i| match (i % w + i / w) / 14 % 3 {
                0 => [40, 90, 240, 255],
                1 => [245, 245, 245, 255],
                _ => [230, 140, 30, 255],
            })
            .collect();
        Self(Some(Backdrop::new(area, w as usize, h as usize, pixels)))
    }
}

/// A small blurred BGRA picture of the screen area `area`.
struct Backdrop {
    area: RECT,
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

impl Backdrop {
    fn new(area: RECT, width: usize, height: usize, mut pixels: Vec<u8>) -> Self {
        let mut other = vec![0; pixels.len()];
        for _ in 0..BLUR_PASSES {
            // Each pass blurs rows and turns the picture on its side.
            blur_rows_turned(&pixels, &mut other, width, height);
            blur_rows_turned(&other, &mut pixels, height, width);
        }
        Self {
            area,
            width,
            height,
            pixels,
        }
    }

    fn small_size(area: RECT) -> (i32, i32) {
        (
            ((area.right - area.left) / SHRINK).max(1),
            ((area.bottom - area.top) / SHRINK).max(1),
        )
    }

    /// The monitor at `point` as it looks now.
    fn from_screen(point: POINT) -> Option<Self> {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
        unsafe { GetMonitorInfoW(monitor, &mut info) }.ok().ok()?;
        let area = info.rcMonitor;
        let (w, h) = Self::small_size(area);
        let header = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let screen = GetDC(None);
            let dc = CreateCompatibleDC(Some(screen));
            let mut bits = std::ptr::null_mut();
            let bitmap =
                CreateDIBSection(Some(dc), &header, DIB_RGB_COLORS, &mut bits, None, 0).ok();
            let mut pixels = None;
            if let Some(bitmap) = bitmap {
                let previous = SelectObject(dc, bitmap.into());
                SetStretchBltMode(dc, HALFTONE);
                let copied = StretchBlt(
                    dc,
                    0,
                    0,
                    w,
                    h,
                    Some(screen),
                    area.left,
                    area.top,
                    area.right - area.left,
                    area.bottom - area.top,
                    SRCCOPY,
                );
                if copied.as_bool() && !bits.is_null() {
                    let len = (w * h * 4) as usize;
                    pixels = Some(std::slice::from_raw_parts(bits.cast::<u8>(), len).to_vec());
                }
                SelectObject(dc, previous);
                let _ = DeleteObject(bitmap.into());
            }
            let _ = DeleteDC(dc);
            ReleaseDC(None, screen);
            Some(Self::new(area, w as usize, h as usize, pixels?))
        }
    }

    /// The wallpaper as Windows' "Fill" puts it on `area`. Other fits give
    /// `None`: a picture in the wrong place looks worse than no blur.
    fn from_wallpaper(area: RECT) -> Option<Self> {
        if let Some(live) = LIVE.with_borrow(Clone::clone) {
            return Some(Self::from_picture(area, &live.1));
        }
        if !wallpaper_fills() {
            return None;
        }
        let (path, _) = wallpaper_stamp()?;
        let (w, h) = Self::small_size(area);
        let (w, h) = (w as u32, h as u32);
        let (iw, ih, image) = wallpaper::decode_scaled(&path, |iw, ih| {
            let k = (w as f32 / iw as f32).max(h as f32 / ih as f32);
            (
                ((iw as f32 * k).round() as u32).max(w),
                ((ih as f32 * k).round() as u32).max(h),
            )
        })?;
        let (left, top) = ((iw - w) / 2, (ih - h) / 2);
        let pixels = (0..h)
            .flat_map(|y| {
                let start = (((top + y) * iw + left) * 4) as usize;
                &image[start..start + w as usize * 4]
            })
            .copied()
            .collect();
        Some(Self::new(area, w as usize, h as usize, pixels))
    }

    /// `picture` cropped to cover `area`, as the moving wallpaper is. Picking
    /// single pixels is enough, since the result is blurred.
    fn from_picture(area: RECT, picture: &FrameBuffer) -> Self {
        let (w, h) = Self::small_size(area);
        let (w, h) = (w as usize, h as usize);
        let (pw, ph) = (picture.width as usize, picture.height as usize);
        let k = (pw as f32 / w as f32).min(ph as f32 / h as f32);
        let at = |i: usize, len: usize, full: usize| {
            let pos = full as f32 / 2.0 + (i as f32 + 0.5 - len as f32 / 2.0) * k;
            (pos.max(0.0) as usize).min(full - 1)
        };
        let pixels = (0..h)
            .flat_map(|y| (0..w).map(move |x| (at(y, h, ph) * pw + at(x, w, pw)) * 4))
            .flat_map(|i| [0, 1, 2, 3].map(|c| picture.pixels_pbgra[i + c]))
            .collect();
        Self::new(area, w, h, pixels)
    }

    /// Shows this picture through the see-through parts of `frame`, whose top
    /// left is at `origin` on screen. `base` is the opacity its background was
    /// painted with; fainter pixels are the shape's soft edge and stay soft.
    fn put_under(&self, frame: &mut FrameBuffer, origin: (i32, i32), base: u8) {
        let base = u32::from(base.max(1));
        // The two nearest picture pixels, and the second one's share of 256.
        let nearest = |at: i32, len: usize| {
            let pos = ((at as f32 + 0.5) / SHRINK as f32 - 0.5).clamp(0.0, (len - 1) as f32);
            let first = pos as usize;
            let share = ((pos - first as f32) * 256.0) as u32;
            (first, (first + 1).min(len - 1), share)
        };
        let columns: Vec<_> = (0..frame.width as i32)
            .map(|x| nearest(origin.0 - self.area.left + x, self.width))
            .collect();
        let stride = self.width * 4;
        let mut row = vec![0u32; stride];
        for (y, line) in frame
            .pixels_pbgra
            .chunks_exact_mut((frame.width as usize * 4).max(1))
            .enumerate()
        {
            let (r0, r1, share) = nearest(origin.1 - self.area.top + y as i32, self.height);
            for (i, out) in row.iter_mut().enumerate() {
                let (a, b) = (self.pixels[r0 * stride + i], self.pixels[r1 * stride + i]);
                *out = u32::from(a) * (256 - share) + u32::from(b) * share;
            }
            for (px, &(c0, c1, share)) in line.chunks_exact_mut(4).zip(&columns) {
                let alpha = u32::from(px[3]);
                if alpha == 0 || alpha == 255 {
                    continue;
                }
                let cover = (alpha * 255 / base).clamp(alpha, 255);
                let room = cover - alpha;
                for c in 0..3 {
                    let behind = (row[c0 * 4 + c] * (256 - share) + row[c1 * 4 + c] * share) >> 16;
                    px[c] = (u32::from(px[c]) + behind * room / 255).min(255) as u8;
                }
                px[3] = cover as u8;
            }
        }
    }
}

/// Whether Windows shows the wallpaper with its "Fill" fit.
fn wallpaper_fills() -> bool {
    let mut value = [0u16; 8];
    let mut bytes = size_of_val(&value) as u32;
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Control Panel\Desktop"),
            w!("WallpaperStyle"),
            RRF_RT_REG_SZ,
            None,
            Some(value.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    read.is_ok() && String::from_utf16_lossy(&value).trim_end_matches('\0') == "10"
}

/// Box-blurs the rows of the `width` x `height` BGRA picture `src` into `dst`,
/// swapping rows and columns.
fn blur_rows_turned(src: &[u8], dst: &mut [u8], width: usize, height: usize) {
    let count = (BLUR_RADIUS * 2 + 1) as u32;
    for y in 0..height {
        let row = &src[y * width * 4..][..width * 4];
        for c in 0..4 {
            let at = |x: isize| u32::from(row[x.clamp(0, width as isize - 1) as usize * 4 + c]);
            let r = BLUR_RADIUS as isize;
            let mut sum: u32 = (-r..=r).map(at).sum();
            for x in 0..width {
                dst[(x * height + y) * 4 + c] = ((sum + count / 2) / count) as u8;
                let x = x as isize;
                sum = sum + at(x + r + 1) - at(x - r);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: RECT = RECT {
        left: 100,
        top: 0,
        right: 260,
        bottom: 80,
    };

    #[test]
    fn blur_spreads_an_edge_and_keeps_flat_colour() {
        let (w, h) = (20, 10);
        let half: Vec<u8> = (0..w * h)
            .flat_map(|i| [if i % w < w / 2 { 0 } else { 200 }, 90, 90, 255])
            .collect();
        let b = Backdrop::new(AREA, w, h, half);
        let blue = |x: usize| b.pixels[(5 * w + x) * 4];
        assert_eq!((blue(0), blue(w - 1)), (0, 200), "far from the edge");
        assert!(
            blue(8) > 10 && blue(8) < blue(11) && blue(11) < 190,
            "soft edge"
        );
        assert!(b.pixels.chunks_exact(4).all(|p| p[1] == 90 && p[3] == 255));
    }

    #[test]
    fn shows_through_the_panel_but_not_around_it() {
        let b = Backdrop::new(AREA, 20, 10, [200, 100, 50, 255].repeat(200));
        let mut f = FrameBuffer::default();
        f.resize_cleared(4, 1, 1.0);
        // Outside, background at half opacity, its soft edge, solid text.
        f.pixels_pbgra = [
            [0, 0, 0, 0],
            [10, 10, 10, 128],
            [5, 5, 5, 64],
            [255, 255, 255, 255],
        ]
        .concat();
        b.put_under(&mut f, (120, 20), 128);
        let px: Vec<_> = f.pixels_pbgra.chunks_exact(4).collect();
        assert_eq!(px[0], [0, 0, 0, 0]);
        assert_eq!(px[1], [109, 59, 34, 255], "opaque: panel over the blur");
        assert_eq!(px[2][3], 127, "the edge stays soft");
        assert_eq!(px[3], [255, 255, 255, 255]);
    }

    #[test]
    fn a_wide_picture_is_cropped_at_its_sides() {
        // Red, green, green, red columns on a square area: only green shows.
        let mut picture = FrameBuffer::default();
        picture.resize_cleared(400, 200, 1.0);
        for (i, p) in picture.pixels_pbgra.chunks_exact_mut(4).enumerate() {
            let green = (100..300).contains(&(i % 400));
            p.copy_from_slice(if green {
                &[0, 255, 0, 255]
            } else {
                &[0, 0, 255, 255]
            });
        }
        let area = RECT {
            left: 0,
            top: 0,
            right: 800,
            bottom: 800,
        };
        let made = Backdrop::from_picture(area, &picture);
        assert!(made.pixels.chunks_exact(4).all(|p| p[1] > 250 && p[2] < 5));
    }
}
