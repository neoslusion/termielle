//! See-through app windows, as `opacity` in the dotfiles asks.
//!
//! A window we change carries a property saying so. It outlives this process,
//! so whoever finds it after a crash knows which windows to give back.

use std::collections::HashMap;
use std::ffi::c_void;

use windows::Win32::Foundation::{COLORREF, HANDLE, HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetPropW, GetWindowLongPtrW, IsHungAppWindow, IsWindow, LWA_ALPHA,
    RemovePropW, SetLayeredWindowAttributes, SetPropW, SetWindowLongPtrW, WS_EX_LAYERED,
};
use windows::core::{BOOL, PCWSTR, w};

const MARK: PCWSTR = w!("TermielleOpacity");
const LAYERED: isize = WS_EX_LAYERED.0 as isize;

/// The windows made see-through, with their alpha.
#[derive(Default)]
pub(super) struct Opacity(HashMap<isize, u8>);

impl Opacity {
    /// Gives each window its alpha, and those no longer listed their own back.
    pub(super) fn sync(&mut self, windows: impl Iterator<Item = (isize, u8)>) {
        let mut before = std::mem::take(&mut self.0);
        for (raw, alpha) in windows {
            let old = before.get(&raw).copied().unwrap_or(255);
            // A window left out here is given back below.
            if alpha < 255 && (old == alpha || set_alpha(HWND(raw as *mut c_void), alpha)) {
                before.remove(&raw);
                self.0.insert(raw, alpha);
            }
        }
        for raw in before.into_keys() {
            restore(HWND(raw as *mut c_void));
        }
    }
}

/// Whether we made this window see-through. [`Opacity::sync`] leaves some alone.
pub(super) fn is_ours(hwnd: HWND) -> bool {
    !unsafe { GetPropW(hwnd, MARK) }.is_invalid()
}

impl Drop for Opacity {
    fn drop(&mut self) {
        self.sync(std::iter::empty());
    }
}

/// `false` when the window can't take it now. Changing the style waits for the
/// window's own thread, so a hung app is left for a later try.
fn set_alpha(hwnd: HWND, alpha: u8) -> bool {
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || IsHungAppWindow(hwnd).as_bool() {
            return false;
        }
        if GetPropW(hwnd, MARK).is_invalid() {
            let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            // An app that layers its own window draws its own transparency, and
            // Windows refuses the mark on the windows of administrators' apps.
            // Neither changes later, so count them as done.
            if style & LAYERED != 0
                || SetPropW(hwnd, MARK, Some(HANDLE(std::ptr::dangling_mut()))).is_err()
            {
                return true;
            }
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style | LAYERED);
        }
        if SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA).is_err() {
            restore(hwnd);
        }
        true
    }
}

/// Undoes [`set_alpha`]; does nothing to a window without our mark.
fn restore(hwnd: HWND) {
    unsafe {
        if GetPropW(hwnd, MARK).is_invalid() {
            return;
        }
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        // Opaque now; a hung app keeps the mark, for the next start to finish.
        if IsHungAppWindow(hwnd).as_bool() {
            return;
        }
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style & !LAYERED);
        let _ = RemovePropW(hwnd, MARK);
    }
}

/// Gives back every window a crashed run left see-through.
pub(super) fn recover() {
    unsafe extern "system" fn each(hwnd: HWND, _: LPARAM) -> BOOL {
        restore(hwnd);
        BOOL(1)
    }
    let _ = unsafe { EnumWindows(Some(each), LPARAM(0)) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, GetLayeredWindowAttributes, WINDOW_EX_STYLE, WS_POPUP,
    };

    /// A window that is never shown.
    fn window(ex: WINDOW_EX_STYLE) -> HWND {
        unsafe {
            CreateWindowExW(
                ex,
                w!("STATIC"),
                w!("opacity test"),
                WS_POPUP,
                0,
                0,
                10,
                10,
                None,
                None,
                None,
                None,
            )
        }
        .unwrap()
    }

    fn alpha(hwnd: HWND) -> Option<u8> {
        let mut alpha = 0;
        unsafe { GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), None) }
            .ok()
            .map(|()| alpha)
    }

    #[test]
    fn windows_get_their_alpha_and_their_own_look_back() {
        let plain = window(WINDOW_EX_STYLE(0));
        let own = window(WS_EX_LAYERED);
        unsafe { SetLayeredWindowAttributes(own, COLORREF(0), 77, LWA_ALPHA) }.unwrap();
        let (p, o) = (plain.0 as isize, own.0 as isize);
        let layered = |h| unsafe { GetWindowLongPtrW(h, GWL_EXSTYLE) } & LAYERED != 0;

        let mut opacity = Opacity::default();
        opacity.sync([(p, 242), (o, 242)].into_iter());
        assert_eq!((alpha(plain), alpha(own)), (Some(242), Some(77)));
        assert!(is_ours(plain) && !is_ours(own));
        opacity.sync([(p, 200), (o, 242)].into_iter());
        assert_eq!(alpha(plain), Some(200));
        opacity.sync([(p, 255)].into_iter());
        assert!(
            !layered(plain),
            "opaque again, so Windows can skip blending"
        );
        assert!(layered(own));

        // A crash forgets the list, but the mark stays on the window.
        opacity.sync([(p, 242)].into_iter());
        std::mem::forget(opacity);
        restore(plain);
        restore(own);
        assert!(!layered(plain));
        assert_eq!(alpha(own), Some(77), "not ours to change");
        unsafe {
            DestroyWindow(plain).unwrap();
            DestroyWindow(own).unwrap();
        }
    }
}
