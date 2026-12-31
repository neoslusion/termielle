//! What a window is. The tiling, the bar and the notch all follow this one
//! answer, so they can't disagree about a window.
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetPropW, GetWindow, GetWindowLongPtrW,
    GetWindowRect, GetWindowThreadProcessId, WS_CAPTION, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_MAXIMIZE, WS_MINIMIZEBOX, WS_POPUP,
};
use windows::core::w;

use crate::desktop::{covers_monitor, is_capture_overlay, process_file_name};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowKind {
    /// An app's own window.
    App,
    /// Fills its monitor, as games, videos and Remote Desktop do.
    Fullscreen,
    /// Has no title bar and stays on top or can't be minimized: a flyout or a
    /// splash screen. Only a rule makes it part of the layout.
    Popup,
    /// Belongs to another window or to a tray icon; never part of the layout.
    Helper,
    /// The desktop, the taskbar, Windows' flyouts and its screen capture.
    System,
}

/// What Windows tells about a window.
#[derive(Clone, Debug, Default)]
pub struct WindowFacts {
    pub class: String,
    pub style: u32,
    pub ex_style: u32,
    pub owned: bool,
    /// Covers its whole monitor without being maximized.
    pub covers: bool,
    /// Has the property that tells the taskbar it is not a full-screen window.
    pub not_fullscreen: bool,
    /// Drawn by Windows' screen capture. Only looked up when `covers` is set.
    pub capture: bool,
}

/// The desktop and the taskbars.
pub fn is_desktop_class(class: &str) -> bool {
    matches!(
        class,
        "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    )
}

/// The see-through windows Windows draws its flyouts in.
fn is_flyout_host(class: &str) -> bool {
    matches!(
        class,
        // A Store app's own window is an ApplicationFrameWindow.
        "Windows.UI.Core.CoreWindow"
            | "ControlCenterWindow"
            | "XamlExplorerHostIslandWindow"
            | "TopLevelWindowForOverflowXamlIsland"
            | "NotifyIconOverflowWindow"
            | "ForegroundStaging"
            | "MultitaskingViewFrame"
    )
}

impl WindowFacts {
    pub fn read(hwnd: HWND) -> Self {
        let long = |index| unsafe { GetWindowLongPtrW(hwnd, index) } as u32;
        let covers = covers_its_monitor(hwnd);
        Self {
            class: class_name(hwnd),
            style: long(GWL_STYLE),
            ex_style: long(GWL_EXSTYLE),
            owned: unsafe { GetWindow(hwnd, GW_OWNER) }.is_ok_and(|owner| !owner.is_invalid()),
            covers,
            not_fullscreen: !unsafe { GetPropW(hwnd, w!("NonRudeHWND")) }.is_invalid(),
            capture: covers && {
                let mut pid = 0;
                unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
                process_file_name(pid).is_some_and(|name| is_capture_overlay(&name))
            },
        }
    }

    fn has(&self, ex_style: u32) -> bool {
        self.ex_style & ex_style != 0
    }

    fn captioned(&self) -> bool {
        self.style & WS_CAPTION.0 == WS_CAPTION.0
    }

    pub fn topmost(&self) -> bool {
        self.has(WS_EX_TOPMOST.0)
    }

    pub fn kind(&self) -> WindowKind {
        let click_through = WS_EX_TRANSPARENT.0 | WS_EX_LAYERED.0;
        // Explorer marks all its folder windows, also those made full screen with F11.
        let not_fullscreen = self.not_fullscreen && self.class != "CabinetWClass";
        if is_desktop_class(&self.class) || is_flyout_host(&self.class) || self.capture {
            WindowKind::System
        } else if self.has(WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0)
            || self.ex_style & click_through == click_through
        {
            WindowKind::Helper
        } else if self.covers && !not_fullscreen {
            WindowKind::Fullscreen
        } else if self.owned && !self.captioned() {
            WindowKind::Helper
        } else if !self.captioned() && (self.topmost() || self.style & WS_MINIMIZEBOX.0 == 0) {
            WindowKind::Popup
        } else {
            WindowKind::App
        }
    }

    /// Whether the tiling may manage it. A full-screen window that belongs to
    /// another one, such as a slideshow, keeps the place its app gave it.
    pub fn may_join_layout(&self) -> bool {
        !matches!(self.kind(), WindowKind::Helper | WindowKind::System)
            && (!self.owned || self.captioned())
    }

    /// Whether it is a flyout that picked its own place and that the bar can
    /// cover, such as OneDrive's. One on top of all windows covers the bar.
    pub fn may_be_under_the_bar(&self) -> bool {
        matches!(self.kind(), WindowKind::Popup | WindowKind::Helper)
            && self.style & WS_POPUP.0 != 0
            && !self.captioned()
            && !self.owned
            && !self.covers
            && !self.has(WS_EX_TOPMOST.0 | WS_EX_NOACTIVATE.0)
    }
}

pub fn class_name(hwnd: HWND) -> String {
    let mut buffer = [0u16; 256];
    let length = unsafe { GetClassNameW(hwnd, &mut buffer) }.max(0) as usize;
    String::from_utf16_lossy(&buffer[..length])
}

pub fn is_fullscreen(hwnd: HWND) -> bool {
    covers_its_monitor(hwnd) && WindowFacts::read(hwnd).kind() == WindowKind::Fullscreen
}

/// Hidden by Windows or by its app while still counting as visible.
pub fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    let read = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
    };
    read.is_ok() && cloaked != 0
}

/// The part of a window that is drawn, without its invisible resize borders.
pub fn drawn_rect(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    let read = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            size_of::<RECT>() as u32,
        )
    };
    read.or_else(|_| unsafe { GetWindowRect(hwnd, &raw mut rect) })
        .ok()
        .map(|()| rect)
}

pub fn covers(hwnd: HWND, monitor: RECT) -> bool {
    let sides = |r: RECT| (r.left, r.top, r.right, r.bottom);
    drawn_rect(hwnd).is_some_and(|rect| covers_monitor(sides(rect), sides(monitor)))
}

/// A maximized window doesn't count: it can cover the monitor before the bar's
/// space is reserved, and hid the bar at logon when it did count.
fn covers_its_monitor(hwnd: HWND) -> bool {
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    style & WS_MAXIMIZE.0 == 0
        && unsafe {
            GetMonitorInfoW(
                MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
                &raw mut info,
            )
        }
        .as_bool()
        && covers(hwnd, info.rcMonitor)
}

#[cfg(test)]
mod tests {
    use super::{WindowFacts, WindowKind};

    fn window(class: &str, style: u32, ex_style: u32) -> WindowFacts {
        WindowFacts {
            class: class.into(),
            style,
            ex_style,
            ..Default::default()
        }
    }

    /// Styles read from real windows on Windows 11.
    #[test]
    fn real_windows_are_what_they_look_like() {
        let chrome = window("Chrome_WidgetWin_1", 0x16CF_0000, 0x0028_0100);
        assert_eq!(chrome.kind(), WindowKind::App);
        let folder = WindowFacts {
            not_fullscreen: true,
            ..window("CabinetWClass", 0x14CF_0000, 0x0008_0100)
        };
        assert_eq!(folder.kind(), WindowKind::App);
        let onedrive = window("OneDriveReactNativeWin32WindowClass", 0x8600_0000, 0x80);
        assert_eq!(onedrive.kind(), WindowKind::Helper);
        assert!(onedrive.may_be_under_the_bar());
        let teams = window("Chrome_WidgetWin_1", 0x9600_0000, 0x0020_0088);
        assert_eq!(teams.kind(), WindowKind::Helper);
        assert!(!teams.may_be_under_the_bar(), "it covers the bar");
        let input = window("Windows.UI.Core.CoreWindow", 0x9400_0000, 0x0020_0000);
        assert_eq!(input.kind(), WindowKind::System);
    }

    #[test]
    fn only_an_apps_own_window_is_fullscreen() {
        let covering = |class, ex_style| WindowFacts {
            covers: true,
            ..window(class, 0x9600_0000, ex_style)
        };
        assert_eq!(
            covering("TscShellContainerClass", 0).kind(),
            WindowKind::Fullscreen
        );
        assert_eq!(covering("AnyGame", 0x8).kind(), WindowKind::Fullscreen);
        assert_eq!(covering("AnyApp", 0x80).kind(), WindowKind::Helper);
        assert_eq!(
            covering("Windows.UI.Core.CoreWindow", 0).kind(),
            WindowKind::System
        );
        let slideshow = WindowFacts {
            owned: true,
            ..covering("AnyApp", 0)
        };
        assert_eq!(slideshow.kind(), WindowKind::Fullscreen);
        assert!(!slideshow.may_join_layout());
        assert!(covering("AnyGame", 0).may_join_layout());
        let marked = |class| WindowFacts {
            not_fullscreen: true,
            ..covering(class, 0)
        };
        assert_ne!(marked("AnyApp").kind(), WindowKind::Fullscreen);
        assert_eq!(marked("CabinetWClass").kind(), WindowKind::Fullscreen);
        let capture = WindowFacts {
            capture: true,
            ..covering("AnyApp", 0)
        };
        assert_eq!(capture.kind(), WindowKind::System);
    }
}
