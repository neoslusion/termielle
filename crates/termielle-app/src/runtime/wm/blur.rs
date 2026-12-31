//! The blur behind see-through app windows, as `decoration:blur` asks.
//!
//! Windows can't blur what is behind another program's window, so a layer
//! right under each one shows the blurred wallpaper. Tiles have nothing else
//! behind them; a floating window hides the windows it lies over.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;

use termielle_compose::{ComposeThreadGuard, FrameBuffer, WindowBackdrop};
use termielle_wm::rules::WindowBlur;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible, IsZoomed};

use super::WmCommand;
use crate::runtime::caelestia::backdrop;

/// How Windows rounds app windows, in logical pixels.
const CORNER: f32 = 8.0;

/// Each monitor's blurred wallpaper.
pub(crate) type Pictures = Vec<(RECT, FrameBuffer)>;

#[derive(Default)]
pub(super) struct Blur {
    /// By app window.
    layers: HashMap<isize, WindowBackdrop>,
    /// The strength the newest pictures were asked for with.
    asked: Option<WindowBlur>,
    request: u64,
    ready: bool,
    hidden: bool,
    failed: bool,
    /// Last, since the layers must go before it.
    compose: Option<ComposeThreadGuard>,
}

impl Blur {
    /// Puts a layer behind exactly `windows`. `monitors` is only called when
    /// the pictures have to be made; the layers appear once they are.
    pub(super) fn sync(
        &mut self,
        windows: &HashSet<isize>,
        blur: WindowBlur,
        monitors: impl FnOnce() -> Vec<RECT>,
        above: impl Fn(HWND) -> HWND,
    ) {
        self.hidden = false;
        self.layers.retain(|raw, _| windows.contains(raw));
        if blur.reach().is_none() {
            *self = Self {
                request: self.request,
                failed: self.failed,
                ..Self::default()
            };
            return;
        }
        if windows.is_empty() || !self.start() {
            return;
        }
        if self.asked != Some(blur) {
            self.asked = Some(blur);
            self.request += 1;
            make_pictures(self.request, monitors(), blur);
        }
        if !self.ready {
            return;
        }
        for &raw in windows {
            if let Entry::Vacant(place) = self.layers.entry(raw) {
                match WindowBackdrop::new() {
                    Ok(layer) => place.insert(layer),
                    Err(error) => return self.fail(&error),
                };
            }
            self.place(raw, &above);
        }
    }

    /// Keeps the layer behind a window that moved.
    pub(super) fn follow(&mut self, window: isize, above: impl Fn(HWND) -> HWND) {
        if !self.hidden && self.layers.contains_key(&window) {
            self.place(window, &above);
        }
    }

    /// Hides the layers until the next sync.
    pub(super) fn hide(&mut self) {
        self.hidden = true;
        for layer in self.layers.values_mut() {
            layer.hide();
        }
    }

    /// The wallpaper or the monitors changed. The old pictures stay until the
    /// next sync has new ones.
    pub(super) fn outdated(&mut self) {
        self.asked = None;
    }

    /// Takes the pictures of the newest request; none means Windows doesn't
    /// show the wallpaper in a way that can be matched.
    pub(super) fn set_pictures(&mut self, request: u64, pictures: &Pictures) {
        if request != self.request || self.compose.is_none() {
            return;
        }
        termielle_compose::clear_wallpaper_backdrops();
        for (monitor, picture) in pictures {
            termielle_compose::set_wallpaper_backdrop(*monitor, picture);
        }
        self.ready = !pictures.is_empty();
        if !self.ready {
            self.layers.clear();
        }
    }

    fn place(&mut self, raw: isize, above: impl Fn(HWND) -> HWND) {
        let Some(layer) = self.layers.get_mut(&raw) else {
            return;
        };
        let hwnd = HWND(raw as *mut c_void);
        let shown = unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() };
        let Some((_, rect)) = crate::runtime::layered::visible_rect(hwnd).filter(|_| shown) else {
            layer.hide();
            return;
        };
        let radius = if unsafe { IsZoomed(hwnd).as_bool() }
            || termielle_platform::window::is_fullscreen(hwnd)
        {
            0.0
        } else {
            CORNER * unsafe { GetDpiForWindow(hwnd) } as f32 / 96.0
        };
        // A window that closes meanwhile can't be stacked under.
        if layer.show(rect, radius, above(hwnd)).is_err() {
            layer.hide();
        }
    }

    fn start(&mut self) -> bool {
        if self.compose.is_none() && !self.failed {
            let guard = ComposeThreadGuard::new();
            let error = guard.init_error().cloned();
            self.compose = Some(guard);
            if let Some(error) = error {
                self.fail(&error);
            }
        }
        !self.failed
    }

    /// Goes on without blur; trying again on every sync would be slow.
    fn fail(&mut self, error: &windows::core::Error) {
        crate::runtime::log_window_error(
            crate::log::LogEvent::CompositionUnavailable,
            error.code().0,
        );
        self.failed = true;
        self.layers.clear();
        self.compose = None;
    }
}

/// Decoding takes a while, and windows must keep answering.
fn make_pictures(request: u64, monitors: Vec<RECT>, blur: WindowBlur) {
    std::thread::spawn(move || {
        let pictures = backdrop::behind_windows(&monitors, blur);
        let _ = super::dispatch(WmCommand::BlurPictures(request, pictures));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, GW_HWNDNEXT, GetWindow, GetWindowRect, IsWindow, SW_SHOWNA,
        SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, ShowWindow, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_POPUP,
    };
    use windows::core::w;

    /// Far off every screen, so nobody sees the test.
    const AWAY: i32 = -30_000;

    fn window() -> HWND {
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("blur test"),
                WS_POPUP,
                AWAY,
                AWAY,
                300,
                200,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let _ = ShowWindow(hwnd, SW_SHOWNA);
            hwnd
        }
    }

    fn rect(hwnd: HWND) -> RECT {
        let mut rect = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut rect) }.unwrap();
        rect
    }

    #[test]
    fn a_layer_stays_right_behind_its_window() {
        // As the shell runs; Windows would scale the places otherwise.
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let app = window();
        let raw = app.0 as isize;
        let on = WindowBlur::default();
        let windows = HashSet::from([raw]);
        let mut blur = Blur::default();
        let sync = |blur: &mut Blur, windows: &HashSet<isize>, look| {
            blur.sync(windows, look, Vec::new, |hwnd| hwnd);
        };

        sync(&mut blur, &windows, on);
        assert!(blur.layers.is_empty(), "nothing to show yet");
        let mut picture = FrameBuffer::default();
        picture.resize_cleared(4, 4, 1.0);
        let old = blur.request - 1;
        blur.set_pictures(old, &vec![(rect(app), picture.clone())]);
        assert!(!blur.ready, "an outdated picture");
        blur.set_pictures(blur.request, &vec![(rect(app), picture)]);
        sync(&mut blur, &windows, on);
        let layer = blur.layers[&raw].hwnd();
        let behind = || unsafe { GetWindow(app, GW_HWNDNEXT) }.ok() == Some(layer);
        let shown = || unsafe { IsWindowVisible(layer).as_bool() };
        assert!(shown() && behind());
        assert_eq!(rect(layer), rect(app));

        let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
        unsafe { SetWindowPos(app, None, AWAY + 50, AWAY + 70, 0, 0, flags) }.unwrap();
        blur.follow(raw, |hwnd| hwnd);
        assert_eq!(rect(layer), rect(app));

        blur.hide();
        blur.follow(raw, |hwnd| hwnd);
        assert!(!shown(), "a move during an animation doesn't bring it back");
        sync(&mut blur, &windows, on);
        assert!(shown() && behind());

        let off = WindowBlur {
            enabled: false,
            ..on
        };
        sync(&mut blur, &windows, off);
        assert!(blur.compose.is_none() && !unsafe { IsWindow(Some(layer)) }.as_bool());
        unsafe { DestroyWindow(app) }.unwrap();
    }
}
