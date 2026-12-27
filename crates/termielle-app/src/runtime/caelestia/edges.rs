//! Invisible strips along the screen edges that open panels on hover, as
//! Caelestia's `showOnHover` does. A strip wakes the shell only while the
//! pointer moves over it, so they cost nothing at idle.

use std::sync::atomic::{AtomicU32, Ordering};

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetWindowLongPtrW, HWND_TOPMOST,
    LWA_ALPHA, MA_NOACTIVATE, PostThreadMessageW, RegisterClassW, SW_HIDE, SWP_NOACTIVATE,
    SWP_SHOWWINDOW, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    WM_APP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

/// Posted to the shell thread with the hovered [`Edge`] index in `wParam`.
pub(crate) const MSG_EDGE_HOVER: u32 = WM_APP + 59;

const STRIP_CLASS: PCWSTR = w!("TermielleCaelestiaEdge");
static NOTIFY_THREAD: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Edge {
    Dashboard,
    Osd,
    Sidebar,
}

impl Edge {
    const ALL: [Self; 3] = [Self::Dashboard, Self::Osd, Self::Sidebar];

    pub(crate) fn from_index(i: usize) -> Option<Self> {
        Self::ALL.get(i).copied()
    }
}

unsafe extern "system" fn strip_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            let edge = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
            unsafe {
                let _ = PostThreadMessageW(
                    NOTIFY_THREAD.load(Ordering::Relaxed),
                    MSG_EDGE_HOVER,
                    WPARAM(edge as usize),
                    LPARAM(0),
                );
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

pub(crate) struct EdgeStrips {
    hwnds: [HWND; 3],
    placed: [Option<RECT>; 3],
}

impl EdgeStrips {
    pub(crate) fn new(notify_thread: u32) -> windows::core::Result<Self> {
        NOTIFY_THREAD.store(notify_thread, Ordering::Relaxed);
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None)?.into() };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(strip_wndproc),
            hInstance: instance,
            lpszClassName: STRIP_CLASS,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }
        let mut hwnds = [HWND::default(); 3];
        for (i, slot) in hwnds.iter_mut().enumerate() {
            // Never focused, not on the taskbar or Alt+Tab.
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                    STRIP_CLASS,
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
            unsafe {
                // Alpha 1 is invisible yet still gets the pointer; 0 would not.
                SetLayeredWindowAttributes(hwnd, COLORREF(0), 1, LWA_ALPHA)?;
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, i as isize);
            }
            *slot = hwnd;
        }
        Ok(Self {
            hwnds,
            placed: [None; 3],
        })
    }

    /// Shows `edge`'s strip at `rect`, or hides it; moves it only on change.
    pub(crate) fn place(&mut self, edge: Edge, rect: Option<RECT>) {
        let i = edge as usize;
        if self.placed[i] == rect {
            return;
        }
        self.placed[i] = rect;
        let hwnd = self.hwnds[i];
        unsafe {
            match rect {
                Some(r) => {
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                }
                None => {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            }
        }
    }

    pub(crate) fn rect(&self, edge: Edge) -> Option<RECT> {
        self.placed[edge as usize]
    }
}

impl Drop for EdgeStrips {
    fn drop(&mut self) {
        for hwnd in self.hwnds {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}
