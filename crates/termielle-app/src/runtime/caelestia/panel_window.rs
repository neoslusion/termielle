//! Creates the window a panel is drawn on: composed by DWM when
//! `Windows.UI.Composition` is available on the shell thread, otherwise a
//! `WS_EX_LAYERED` window the panel fills itself.

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, LWA_ALPHA, RegisterClassW, SetLayeredWindowAttributes,
    WINDOW_EX_STYLE, WNDCLASSW, WNDPROC, WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP, WS_POPUP,
};
use windows::core::PCWSTR;

use super::compose::{self, ComposedPanel};

pub(super) struct PanelWindow {
    pub(super) class: PCWSTR,
    pub(super) wndproc: WNDPROC,
    pub(super) title: PCWSTR,
    /// Styles both kinds of window get. With `WS_EX_LAYERED` here, the
    /// composed window is layered too, which click-through needs.
    pub(super) ex_style: WINDOW_EX_STYLE,
    pub(super) shadow: bool,
    /// Whether the layered window is marked as a shell overlay; the composed
    /// one always is.
    pub(super) mark_fallback: bool,
}

impl PanelWindow {
    pub(super) fn create(self) -> windows::core::Result<(HWND, Option<ComposedPanel>)> {
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None)?.into() };
        let wc = WNDCLASSW {
            lpfnWndProc: self.wndproc,
            hInstance: instance,
            lpszClassName: self.class,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }
        let create = |ex_style| unsafe {
            CreateWindowExW(
                ex_style,
                self.class,
                self.title,
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(instance),
                None,
            )
        };
        if compose::is_available() {
            let hwnd = create(self.ex_style | WS_EX_NOREDIRECTIONBITMAP)?;
            if self.ex_style.contains(WS_EX_LAYERED) {
                let _ = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) };
            }
            compose::configure_composed_window(hwnd);
            match ComposedPanel::new(hwnd) {
                Ok(mut panel) => {
                    if self.shadow {
                        panel.set_shadow(true);
                    }
                    return Ok((hwnd, Some(panel)));
                }
                Err(error) => {
                    crate::runtime::log_window_error(
                        crate::log::LogEvent::PanelFallback,
                        error.code().0,
                    );
                    let _ = unsafe { DestroyWindow(hwnd) };
                }
            }
        }
        let hwnd = create(self.ex_style | WS_EX_LAYERED)?;
        if self.mark_fallback {
            crate::win_util::mark_shell_overlay(hwnd);
        }
        Ok((hwnd, None))
    }
}
