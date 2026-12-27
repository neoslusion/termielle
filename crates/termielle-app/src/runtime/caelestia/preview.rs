//! Live preview of a window for the window info popout, after Caelestia's
//! window preview: a DWM thumbnail of the window, which the compositor keeps
//! live by itself at no cost to the shell.
//!
//! DWM draws the thumbnail into a plain (non-layered) popup laid over the
//! card's preview slot: the card is a per-pixel layered window, which DWM
//! thumbnails do not reliably draw into. The popup lets clicks through to
//! the card below it.

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_VISIBLE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmQueryThumbnailSourceSize,
    DwmRegisterThumbnail, DwmSetWindowAttribute, DwmUnregisterThumbnail,
    DwmUpdateThumbnailProperties,
};
use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, FillRect, GetStockObject, HBRUSH, HDC};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, HTTRANSPARENT, HWND_TOPMOST,
    MA_NOACTIVATE, RegisterClassW, SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowPos,
    ShowWindow, WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST, WNDCLASSW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

const PREVIEW_CLASS: PCWSTR = w!("TermielleCaelestiaPreview");

unsafe extern "system" fn preview_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        // Clicks fall through to the window info card underneath.
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => {
            let mut rect = RECT::default();
            unsafe {
                let _ = GetClientRect(hwnd, &raw mut rect);
                FillRect(
                    HDC(wparam.0 as _),
                    &raw const rect,
                    HBRUSH(GetStockObject(BLACK_BRUSH).0),
                );
            }
            LRESULT(1)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

pub(crate) struct LivePreview {
    hwnd: HWND,
    /// DWM thumbnail id; 0 when none is registered.
    thumb: isize,
    source: isize,
}

impl LivePreview {
    pub(crate) fn new() -> windows::core::Result<Self> {
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None)?.into() };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(preview_wndproc),
            hInstance: instance,
            lpszClassName: PREVIEW_CLASS,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                PREVIEW_CLASS,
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
        let round = DWMWCP_ROUND;
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&raw const round).cast(),
                size_of_val(&round) as u32,
            );
        }
        Ok(Self {
            hwnd,
            thumb: 0,
            source: 0,
        })
    }

    /// Follows window `source`; returns its size, or `None` when DWM has no
    /// thumbnail for it.
    pub(crate) fn attach(&mut self, source: isize) -> Option<(i32, i32)> {
        if source != self.source || self.thumb == 0 {
            self.release();
            self.thumb = unsafe { DwmRegisterThumbnail(self.hwnd, HWND(source as _)) }.ok()?;
            self.source = source;
        }
        let size = unsafe { DwmQueryThumbnailSourceSize(self.thumb) }.ok()?;
        (size.cx > 0 && size.cy > 0).then_some((size.cx, size.cy))
    }

    /// Shows the live preview filling `slot` (screen pixels), the window's
    /// shape kept and centred.
    pub(crate) fn show(&mut self, slot: RECT, source_size: (i32, i32)) {
        if self.thumb == 0 {
            return;
        }
        let (w, h) = (slot.right - slot.left, slot.bottom - slot.top);
        let dest = fit_rect(w, h, source_size);
        let props = DWM_THUMBNAIL_PROPERTIES {
            dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE | DWM_TNP_OPACITY,
            rcDestination: dest,
            opacity: 255,
            fVisible: true.into(),
            ..Default::default()
        };
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                slot.left,
                slot.top,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = DwmUpdateThumbnailProperties(self.thumb, &raw const props);
        }
    }

    pub(crate) fn hide(&mut self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }

    /// Hides the preview and stops following the window.
    pub(crate) fn release(&mut self) {
        self.hide();
        if self.thumb != 0 {
            unsafe {
                let _ = DwmUnregisterThumbnail(self.thumb);
            }
            self.thumb = 0;
            self.source = 0;
        }
    }
}

impl Drop for LivePreview {
    fn drop(&mut self) {
        self.release();
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// The largest rectangle of `source`'s shape inside `w` x `h`, centred.
fn fit_rect(w: i32, h: i32, (sw, sh): (i32, i32)) -> RECT {
    let (dw, dh) = if i64::from(sw) * i64::from(h) > i64::from(sh) * i64::from(w) {
        (
            w,
            (i64::from(w) * i64::from(sh) / i64::from(sw).max(1)) as i32,
        )
    } else {
        (
            (i64::from(h) * i64::from(sw) / i64::from(sh).max(1)) as i32,
            h,
        )
    };
    let (x, y) = ((w - dw) / 2, (h - dh) / 2);
    RECT {
        left: x,
        top: y,
        right: x + dw,
        bottom: y + dh,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_the_window_shape_centred() {
        // A wide window in a 4:3 slot: full width, bars above and below.
        let r = fit_rect(400, 300, (1600, 900));
        assert_eq!((r.left, r.right), (0, 400));
        assert_eq!(r.bottom - r.top, 225);
        assert_eq!(r.top, 37);
        // A tall window: full height, bars at the sides.
        let r = fit_rect(400, 300, (600, 900));
        assert_eq!((r.top, r.bottom), (0, 300));
        assert_eq!(r.right - r.left, 200);
        assert_eq!(r.left, 100);
    }
}
