//! Suppresses Windows' duplicate volume flyout (`XamlExplorerHostIslandWindow`)
//! when touchpad gestures or headset buttons bypass the keyboard hook.
//!
//! Explorer reuses the same window class for brightness and other small
//! overlays, so the flyout is only hidden when a volume change arrives within
//! [`TOGETHER`] of the window appearing (or while a gesture continues).

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetWindowRect, IsWindowVisible, SW_HIDE, ShowWindowAsync,
};

const EXPLORER_ISLAND_CLASS: &str = "XamlExplorerHostIslandWindow";
/// How close a volume change and the Explorer flyout must be to match.
const TOGETHER: Duration = Duration::from_millis(400);
/// Keep swallowing during a continuous gesture even after hitting 0% or 100%.
const GOES_ON: Duration = Duration::from_millis(1500);

#[derive(Debug, Default)]
pub(super) struct VolumeBubble {
    volume: Option<Instant>,
    window: Option<Instant>,
    taken: Option<Instant>,
}

impl VolumeBubble {
    /// Records a volume change; returns `true` when it matches the Explorer bubble.
    pub(super) fn on_volume(&mut self, now: Instant) -> bool {
        self.volume = Some(now);
        self.take(now)
    }

    /// Records the Explorer flyout appearing; returns `true` when it is for volume.
    pub(super) fn on_window(&mut self, now: Instant) -> bool {
        self.window = Some(now);
        self.take(now)
    }

    fn take(&mut self, now: Instant) -> bool {
        let within = |at: Option<Instant>, limit| {
            at.is_some_and(|t| now.saturating_duration_since(t) <= limit)
        };
        let ours = (within(self.volume, TOGETHER) && within(self.window, TOGETHER))
            || within(self.taken, GOES_ON);
        if ours {
            self.taken = Some(now);
        }
        ours
    }
}

/// True when `r` is small enough to be a volume/brightness flyout rather than
/// Alt+Tab, Task View, or another full-screen Explorer overlay.
fn bubble_size(r: RECT, screen: RECT) -> bool {
    let w = r.right - r.left;
    let h = r.bottom - r.top;
    let sw = screen.right - screen.left;
    let sh = screen.bottom - screen.top;
    w > 0 && h > 0 && w * 3 < sw && h * 6 < sh
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..len])
}

/// True when `hwnd` is a small `XamlExplorerHostIslandWindow` flyout.
pub(super) fn is_explorer_bubble(hwnd: HWND) -> bool {
    if hwnd.is_invalid() || class_name(hwnd) != EXPLORER_ISLAND_CLASS {
        return false;
    }
    let mut r = RECT::default();
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        GetWindowRect(hwnd, &raw mut r).is_ok()
            && GetMonitorInfoW(
                MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
                &raw mut info,
            )
            .as_bool()
            && bubble_size(r, info.rcMonitor)
    }
}

/// Asynchronously hides Explorer's flyout so a hung shell never stalls ours.
pub(super) fn hide_bubble(hwnd: HWND) {
    if hwnd.is_invalid() {
        return;
    }
    unsafe {
        if IsWindowVisible(hwnd).as_bool() && is_explorer_bubble(hwnd) {
            let _ = ShowWindowAsync(hwnd, SW_HIDE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn whichever_comes_first() {
        let t = Instant::now();
        let mut b = VolumeBubble::default();
        assert!(!b.on_volume(t));
        assert!(b.on_window(at(t, 40)));

        let mut b = VolumeBubble::default();
        assert!(!b.on_window(t));
        assert!(b.on_volume(at(t, 40)));
    }

    #[test]
    fn one_without_the_other() {
        let t = Instant::now();
        let mut b = VolumeBubble::default();
        assert!(!b.on_volume(t));
        assert!(!b.on_volume(at(t, 100)));
        assert!(!b.on_window(at(t, 2000)));
        assert!(!b.on_window(at(t, 2100)));
    }

    #[test]
    fn a_gesture_that_goes_on_then_expires() {
        let t = Instant::now();
        let mut b = VolumeBubble::default();
        assert!(!b.on_window(t));
        assert!((0..20).all(|i| b.on_volume(at(t, 20 + i * 300))));
        assert!(b.on_window(at(t, 6500)));
        assert!(!b.on_window(at(t, 8500)));
    }

    #[test]
    fn bubble_size_accepts_flyout_and_rejects_full_overlays() {
        let screen = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let flyout = RECT {
            left: 860,
            top: 940,
            right: 1060,
            bottom: 1000,
        };
        let task_view = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let wide = RECT {
            left: 500,
            top: 940,
            right: 1300,
            bottom: 1000,
        };
        assert!(bubble_size(flyout, screen));
        assert!(!bubble_size(task_view, screen));
        assert!(!bubble_size(wide, screen));
        assert!(!bubble_size(RECT::default(), screen));
    }
}
