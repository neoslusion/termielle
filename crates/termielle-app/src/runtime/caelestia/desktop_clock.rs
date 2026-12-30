//! Caelestia's desktop clock: the time and date drawn on the desktop, under
//! every window. Off unless `shell.json` turns on `background.desktopClock`;
//! its window is only made once it is on, and it redraws once a minute.

use termielle_wm::dotfiles::DesktopClock;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, HTTRANSPARENT, HWND_BOTTOM, MA_NOACTIVATE,
    RegisterClassW, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetWindowPos,
    ShowWindow, WINDOWPOS, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_WINDOWPOSCHANGING, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use super::ui;
use crate::animation::notch::Face;
use crate::animation::{FrameBuffer, dwrite};
use crate::runtime::layered::present_layered;
use crate::theme::wallpaper::CaelestiaScheme;

use super::services::Clock;

const CLOCK_CLASS: PCWSTR = w!("TermielleCaelestiaDesktopClock");
const W_DP: f32 = 300.0;
const H_DP: f32 = 120.0;
/// Space between the clock and the bar or frame.
const MARGIN_DP: f32 = 28.0;
const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

pub(super) unsafe extern "system" fn clock_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        // Stay under every window, even when something tries to raise it.
        WM_WINDOWPOSCHANGING => {
            if let Some(pos) = unsafe { (lparam.0 as *mut WINDOWPOS).as_mut() } {
                pos.hwndInsertAfter = HWND_BOTTOM;
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// What the last drawing showed; equal means nothing to redraw.
#[derive(Clone, PartialEq)]
struct Key {
    clock: (u16, u16, u16, u16, u16),
    monitor: (i32, i32, i32, i32),
    scale: f32,
    insets: (i32, i32),
    ink: [u8; 4],
    shadow: [u8; 4],
    cfg: DesktopClock,
    fonts: u32,
}

pub(crate) struct DesktopClockWidget {
    hwnd: HWND,
    frame: FrameBuffer,
    shown: Option<Key>,
}

impl DesktopClockWidget {
    pub(crate) fn new() -> windows::core::Result<Self> {
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None)?.into() };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(clock_wndproc),
            hInstance: instance,
            lpszClassName: CLOCK_CLASS,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }
        // Click-through, never focused, and not on the taskbar or Alt+Tab.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                CLOCK_CLASS,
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
            frame: FrameBuffer::default(),
            shown: None,
        })
    }

    /// Shows the clock as `cfg` asks, or hides it; redraws only on change.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn sync(
        &mut self,
        cfg: &DesktopClock,
        monitor: RECT,
        scale: f32,
        left_inset_dp: i32,
        edge_dp: i32,
        clock: Clock,
        scheme: CaelestiaScheme,
    ) {
        if !cfg.enabled {
            if self.shown.take().is_some() {
                self.frame = FrameBuffer::default();
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
            }
            return;
        }
        let key = Key {
            clock: (
                clock.hour,
                clock.minute,
                clock.weekday,
                clock.month,
                clock.day,
            ),
            monitor: (monitor.left, monitor.top, monitor.right, monitor.bottom),
            scale,
            insets: (left_inset_dp, edge_dp),
            ink: scheme.primary,
            shadow: scheme.bar_tint,
            cfg: cfg.clone(),
            fonts: dwrite::look_id(),
        };
        if self.shown.as_ref() == Some(&key) {
            return;
        }
        let k = cfg.scale.clamp(0.25, 4.0);
        let (w_dp, h_dp) = (W_DP * k, H_DP * k);
        let w_px = (w_dp * scale).round() as u32;
        let h_px = (h_dp * scale).round() as u32;
        self.frame.resize_cleared(w_px, h_px, scale);

        let time = format!(
            "{:02}:{:02}",
            super::services::shown_hour(clock.hour),
            clock.minute
        );
        let date = format!(
            "{}, {} {}",
            WEEKDAYS[usize::from(clock.weekday % 7)],
            MONTHS[usize::from(clock.month.clamp(1, 12) - 1)],
            clock.day
        );
        let mut shadow = scheme.bar_tint;
        shadow[3] = 140;
        let (time_px, date_px) = ((64.0 * k) as i32, (16.0 * k) as i32);
        let (time_h, date_h) = ((80.0 * k) as u32, (26.0 * k) as u32);
        let width = w_dp as u32;
        // A soft offset copy under the text keeps it readable on any wallpaper.
        for (dx, ink) in [(2, shadow), (0, scheme.primary)] {
            ui::centred_in(
                &mut self.frame,
                Face::Clock,
                &time,
                (dx, dx, width, time_h),
                time_px,
                true,
                ink,
            );
            ui::centred_in(
                &mut self.frame,
                Face::Clock,
                &date,
                (dx, time_h as i32 + dx, width, date_h),
                date_px,
                false,
                ink,
            );
        }

        let (x_dp, y_dp) = place(
            &cfg.position,
            monitor,
            scale,
            (w_dp, h_dp),
            left_inset_dp,
            edge_dp,
        );
        let origin = (
            monitor.left + (x_dp * scale).round() as i32,
            monitor.top + (y_dp * scale).round() as i32,
        );
        let _ = present_layered(self.hwnd, &self.frame, origin, 255);
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_BOTTOM),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            crate::live_wallpaper::keep_under(self.hwnd);
        }
        // The image stays in the layered window; only the next minute redraws.
        self.frame = FrameBuffer::default();
        self.shown = Some(key);
    }
}

impl Drop for DesktopClockWidget {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// Top-left of the clock in dp from the monitor's corner, for Caelestia's
/// `"<top|middle|bottom>-<left|center|right>"` positions; unknown parts
/// fall back to bottom and right.
fn place(
    position: &str,
    monitor: RECT,
    scale: f32,
    (w, h): (f32, f32),
    left_inset_dp: i32,
    edge_dp: i32,
) -> (f32, f32) {
    let mon_w = (monitor.right - monitor.left) as f32 / scale;
    let mon_h = (monitor.bottom - monitor.top) as f32 / scale;
    let (vertical, horizontal) = position.split_once('-').unwrap_or(("bottom", "right"));
    let left = left_inset_dp as f32 + MARGIN_DP;
    let edge = edge_dp as f32 + MARGIN_DP;
    let x = match horizontal {
        "left" => left,
        "center" => left + (mon_w - left - edge - w) / 2.0,
        _ => mon_w - edge - w,
    };
    let y = match vertical {
        "top" => edge,
        "middle" => (mon_h - h) / 2.0,
        _ => mon_h - edge - h,
    };
    (x.max(0.0), y.max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_the_clock_in_caelestias_positions() {
        let mon = RECT {
            left: 0,
            top: 0,
            right: 2000,
            bottom: 1000,
        };
        let size = (300.0, 120.0);
        // Bottom-right keeps clear of the frame edge.
        assert_eq!(
            place("bottom-right", mon, 1.0, size, 60, 10),
            (2000.0 - 38.0 - 300.0, 1000.0 - 38.0 - 120.0)
        );
        // Top-left keeps clear of the bar.
        assert_eq!(place("top-left", mon, 1.0, size, 60, 10), (88.0, 38.0));
        let (x, y) = place("middle-center", mon, 2.0, size, 0, 0);
        assert_eq!(y, (500.0 - 120.0) / 2.0);
        assert_eq!(x, 28.0 + (1000.0 - 56.0 - 300.0) / 2.0);
        // Unknown text falls back to bottom-right.
        assert_eq!(
            place("nonsense", mon, 1.0, size, 0, 0),
            place("bottom-right", mon, 1.0, size, 0, 0)
        );
    }
}
