//! Caelestia signature continuous outer rounded screen frame (`border.thickness`
//! and `border.rounding` concave inner corners) built with **zero fullscreen DWM
//! overlay**.
//!
//! Instead of covering the entire `2560x1440` monitor with a single topmost
//! `WS_EX_LAYERED` surface (which forces `dwm.exe` to alpha-composite over every
//! pixel and breaks Windows Multi-Plane Overlay / VRR / DirectFlip), the frame
//! is split into small perimeter-only pieces:
//! - Top, Bottom, Right (and optional Left) thin bezel strips (`thickness_px`)
//! - 4 tiny concave corner quads (`rounding_px x rounding_px`)
//!
//! Result: ~98% of the screen — the entire active desktop interior — has **zero**
//! layered overlay windows above it, while preserving the exact pixel-perfect
//! Caelestia concave rounded frame look.

use super::backdrop;
use crate::animation::FrameBuffer;
use crate::runtime::layered::present_layered;
use crate::theme::wallpaper::CaelestiaScheme;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, HTTRANSPARENT, HWND_TOPMOST, MA_NOACTIVATE,
    RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_SHOWWINDOW, SetWindowPos, ShowWindow, WM_MOUSEACTIVATE, WM_NCHITTEST, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

const FRAME_CLASS: PCWSTR = w!("TermielleCaelestiaFrame");

unsafe extern "system" fn frame_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct FrameKey {
    monitor: RECT,
    opening: RECT,
    radius: u32,
    tint: [u8; 4],
    backdrop: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

struct Piece {
    hwnd: HWND,
    visible: bool,
}

impl Piece {
    fn create(instance: HINSTANCE) -> windows::core::Result<Self> {
        let ex_style =
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                FRAME_CLASS,
                w!(""),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(instance),
                None,
            )?
        };
        crate::win_util::mark_shell_overlay(hwnd);
        Ok(Self {
            hwnd,
            visible: false,
        })
    }

    fn hide(&mut self) {
        if self.visible {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
        }
    }

    fn present(&mut self, buf: &mut FrameBuffer, monitor: RECT, x: i32, y: i32) {
        backdrop::under_wallpaper(buf, (x, y), monitor);
        let _ = present_layered(self.hwnd, buf, (x, y), 255);
        if !self.visible {
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            self.visible = true;
        }
    }
}

impl Drop for Piece {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

/// The desktop left open by the bar and frame, within `monitor`, and the
/// radius of its corners, in pixels.
pub(super) fn opening(
    monitor: RECT,
    scale: f32,
    left_inset_dp: u32,
    thickness_dp: u32,
    rounding_dp: u32,
) -> (RECT, u32) {
    let px = |dp: u32| (dp as f32 * scale).round() as i32;
    let w = (monitor.right - monitor.left).max(1);
    let h = (monitor.bottom - monitor.top).max(1);
    let thickness = px(thickness_dp);
    let left = px(left_inset_dp).max(thickness).min(w * 2 / 5);
    let top = thickness.min(h * 2 / 5);
    let right = (w - thickness).max(left + 2);
    let bottom = (h - thickness).max(top + 2);
    let radius = px(rounding_dp)
        .min((right - left) / 2)
        .min((bottom - top) / 2);
    let opening = RECT {
        left,
        top,
        right,
        bottom,
    };
    (opening, radius as u32)
}

/// Manages the click-through concave rounded outer screen frame using only
/// thin perimeter strips and 4 tiny corner windows (zero fullscreen overlay).
pub(crate) struct OuterFrame {
    top: Piece,
    bottom: Piece,
    left: Piece,
    right: Piece,
    corners: [Piece; 4],
    visible: bool,
    last_key: Option<FrameKey>,
    scratch: FrameBuffer,
}

impl OuterFrame {
    pub(crate) fn new() -> windows::core::Result<Self> {
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None)?.into() };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(frame_wndproc),
            hInstance: instance,
            lpszClassName: FRAME_CLASS,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }
        Ok(Self {
            top: Piece::create(instance)?,
            bottom: Piece::create(instance)?,
            left: Piece::create(instance)?,
            right: Piece::create(instance)?,
            corners: [
                Piece::create(instance)?,
                Piece::create(instance)?,
                Piece::create(instance)?,
                Piece::create(instance)?,
            ],
            visible: false,
            last_key: None,
            scratch: FrameBuffer::default(),
        })
    }

    pub(crate) fn hide(&mut self) {
        if !self.visible {
            return;
        }
        self.top.hide();
        self.bottom.hide();
        self.left.hide();
        self.right.hide();
        for c in &mut self.corners {
            c.hide();
        }
        self.visible = false;
    }

    /// Synchronizes frame geometry and palette; no-ops if nothing changed.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn sync(
        &mut self,
        enabled: bool,
        fullscreen_suppressed: bool,
        monitor: RECT,
        scale: f32,
        left_inset_dp: u32,
        thickness_dp: u32,
        rounding_dp: u32,
        scheme: CaelestiaScheme,
    ) {
        if !enabled || fullscreen_suppressed || (thickness_dp == 0 && rounding_dp == 0) {
            self.hide();
            return;
        }
        let (opening, r) = opening(monitor, scale, left_inset_dp, thickness_dp, rounding_dp);

        // Keep frame opaque enough to match Caelestia's crisp architectural border.
        let tint = super::ui::tint(scheme, 236);
        let key = FrameKey {
            monitor,
            opening,
            radius: r,
            tint,
            backdrop: backdrop::generation(),
        };
        if self.visible && self.last_key == Some(key) {
            return;
        }

        let w = (monitor.right - monitor.left).max(1) as u32;
        let h = (monitor.bottom - monitor.top).max(1) as u32;
        let [in_l, in_t, in_r, in_b] =
            [opening.left, opening.top, opening.right, opening.bottom].map(|v| v as u32);

        // When the vertical bar occupies the left edge, let it own `[0..in_l]`
        // cleanly so top/bottom/left strips never overlap it.
        let has_vertical_bar = in_l > in_t;
        let hstrip_x = if has_vertical_bar { in_l } else { 0 };
        let hstrip_w = w.saturating_sub(hstrip_x);

        // 1. Top bezel strip
        if in_t > 0 && hstrip_w > 0 {
            paint_bezel_strip(&mut self.scratch, hstrip_w, in_t, scale, tint);
            self.top.present(
                &mut self.scratch,
                monitor,
                monitor.left + hstrip_x as i32,
                monitor.top,
            );
        } else {
            self.top.hide();
        }

        // 2. Bottom bezel strip
        let bot_h = h.saturating_sub(in_b);
        if bot_h > 0 && hstrip_w > 0 {
            paint_bezel_strip(&mut self.scratch, hstrip_w, bot_h, scale, tint);
            self.bottom.present(
                &mut self.scratch,
                monitor,
                monitor.left + hstrip_x as i32,
                monitor.top + in_b as i32,
            );
        } else {
            self.bottom.hide();
        }

        // 3. Right bezel strip (between top and bottom strips)
        let vstrip_h = in_b.saturating_sub(in_t);
        let right_w = w.saturating_sub(in_r);
        if right_w > 0 && vstrip_h > 0 {
            paint_bezel_strip(&mut self.scratch, right_w, vstrip_h, scale, tint);
            self.right.present(
                &mut self.scratch,
                monitor,
                monitor.left + in_r as i32,
                monitor.top + in_t as i32,
            );
        } else {
            self.right.hide();
        }

        // 4. Left bezel strip (only when vertical bar is off)
        if !has_vertical_bar && in_l > 0 && vstrip_h > 0 {
            paint_bezel_strip(&mut self.scratch, in_l, vstrip_h, scale, tint);
            self.left.present(
                &mut self.scratch,
                monitor,
                monitor.left,
                monitor.top + in_t as i32,
            );
        } else {
            self.left.hide();
        }

        // 5. Four tiny concave corner quads (`r+1 x r+1`) tucked right inside the
        //    four inner corners of the open desktop cutout.
        if r > 0 {
            let sz = r + 1;
            let specs = [
                (
                    Corner::TopLeft,
                    monitor.left + in_l as i32,
                    monitor.top + in_t as i32,
                ),
                (
                    Corner::TopRight,
                    monitor.left + in_r.saturating_sub(sz) as i32,
                    monitor.top + in_t as i32,
                ),
                (
                    Corner::BottomLeft,
                    monitor.left + in_l as i32,
                    monitor.top + in_b.saturating_sub(sz) as i32,
                ),
                (
                    Corner::BottomRight,
                    monitor.left + in_r.saturating_sub(sz) as i32,
                    monitor.top + in_b.saturating_sub(sz) as i32,
                ),
            ];
            for (idx, (corner, x, y)) in specs.into_iter().enumerate() {
                paint_concave_corner(&mut self.scratch, sz, r, scale, corner, tint);
                self.corners[idx].present(&mut self.scratch, monitor, x, y);
            }
        } else {
            for c in &mut self.corners {
                c.hide();
            }
        }

        self.visible = true;
        self.last_key = Some(key);
    }
}

#[inline]
fn premul(bgra: [u8; 4], alpha_scale: f32) -> [u8; 4] {
    let a = (f32::from(bgra[3]) * alpha_scale).clamp(0.0, 255.0);
    let f = a / 255.0;
    [
        (f32::from(bgra[0]) * f).round() as u8,
        (f32::from(bgra[1]) * f).round() as u8,
        (f32::from(bgra[2]) * f).round() as u8,
        a.round() as u8,
    ]
}

fn paint_bezel_strip(buf: &mut FrameBuffer, width: u32, height: u32, scale: f32, tint: [u8; 4]) {
    buf.resize_cleared(width, height, scale);
    let solid = premul(tint, 1.0);
    for px in buf.pixels_pbgra.chunks_exact_mut(4) {
        px.copy_from_slice(&solid);
    }
}

/// Paints a single tiny concave inner-corner quad (`size x size`) whose open
/// desktop cutout is an anti-aliased quarter-circle of radius `radius_px`.
pub(crate) fn paint_concave_corner(
    buf: &mut FrameBuffer,
    size: u32,
    radius_px: u32,
    scale: f32,
    corner: Corner,
    tint: [u8; 4],
) {
    buf.resize_cleared(size, size, scale);
    let r = radius_px as f32;
    let s = size as f32;
    let (cx, cy) = match corner {
        Corner::TopLeft => (r, r),
        Corner::TopRight => (s - r, r),
        Corner::BottomLeft => (r, s - r),
        Corner::BottomRight => (s - r, s - r),
    };
    let solid = premul(tint, 1.0);
    let stride = size as usize;

    for y in 0..size {
        let py = y as f32 + 0.5;
        let row = y as usize * stride;
        for x in 0..size {
            let px = x as f32 + 0.5;
            // Only the outer quadrant of the circle is part of the concave wedge;
            // pixels past the tangent line belong to the open desktop.
            let in_wedge = match corner {
                Corner::TopLeft => px <= cx && py <= cy,
                Corner::TopRight => px >= cx && py <= cy,
                Corner::BottomLeft => px <= cx && py >= cy,
                Corner::BottomRight => px >= cx && py >= cy,
            };
            if !in_wedge {
                continue;
            }
            let sd = (px - cx).hypot(py - cy) - r;
            if sd <= -0.75 {
                continue;
            }
            let idx = (row + x as usize) * 4;
            if sd >= 1.75 {
                buf.pixels_pbgra[idx..idx + 4].copy_from_slice(&solid);
                continue;
            }
            let cov = (sd + 0.5).clamp(0.0, 1.0);
            buf.pixels_pbgra[idx..idx + 4].copy_from_slice(&premul(tint, cov));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concave_corner_paints_wedge_and_keeps_inner_cutout_transparent() {
        let mut buf = FrameBuffer::default();
        paint_concave_corner(&mut buf, 25, 24, 1.0, Corner::TopLeft, [20, 20, 20, 240]);
        // Very top-left pixel `(0, 0)` is outside the quarter-circle => opaque frame wedge.
        assert!(buf.pixels_pbgra[3] >= 230);
        // Bottom-right pixel `(23, 23)` is inside the open desktop circle => 100% transparent.
        let inner_idx = (23 * 25 + 23) * 4;
        assert_eq!(&buf.pixels_pbgra[inner_idx..inner_idx + 4], &[0, 0, 0, 0]);
    }
}
