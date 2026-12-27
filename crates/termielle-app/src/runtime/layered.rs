//! Showing drawn frames in layered windows, and other window helpers.

use crate::animation::FrameBuffer;
use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, HMONITOR,
    SelectObject,
};
use windows::Win32::System::Threading::AttachThreadInput;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
    SetFocus, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId,
    SW_SHOWNOACTIVATE, SetForegroundWindow, ShowWindow, SwitchToThisWindow, ULW_ALPHA,
    UpdateLayeredWindow,
};

/// Unassigned virtual key tapped after swallowing a Win/Alt shortcut or when
/// Windows requires recent input before allowing `SetForegroundWindow`.
const VK_DUMMY: u16 = 0xE8;
/// Tag placed in `KEYBDINPUT::dwExtraInfo` on our synthetic dummy keystrokes so
/// the low-level keyboard hook can ignore them deterministically.
pub(crate) const DUMMY_KEY_EXTRA_INFO: usize = 0x5445_524D;

pub(super) fn dpi_scale_for_monitor(monitor: HMONITOR) -> f32 {
    let (mut dpi, mut unused) = (96, 96);
    if unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut unused) }.is_ok() {
        dpi as f32 / 96.0
    } else {
        1.0
    }
}

/// Returns `(window_rect, visible_frame_rect)` for `hwnd`.
pub(super) fn visible_rect(hwnd: HWND) -> Option<(RECT, RECT)> {
    let mut window = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut window) }.ok()?;
    let mut visible = window;
    let measured = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut visible).cast(),
            size_of::<RECT>() as u32,
        )
    };
    if measured.is_err() || visible.right <= visible.left || visible.bottom <= visible.top {
        visible = window;
    }
    Some((window, visible))
}

/// Injects the unassigned dummy key (down + up). Returns `false` if Windows
/// refused the synthetic input (for example, while a game blocks `SendInput`).
pub(super) fn tap_dummy_key() -> bool {
    let key = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(VK_DUMMY),
                dwFlags: flags,
                dwExtraInfo: DUMMY_KEY_EXTRA_INFO,
                ..Default::default()
            },
        },
    };
    let inputs = [key(Default::default()), key(KEYEVENTF_KEYUP)];
    unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) == 2 }
}

pub(super) fn force_foreground(hwnd: HWND) -> bool {
    let has_foreground = || unsafe { GetForegroundWindow() == hwnd };
    let finish = || unsafe {
        let _ = BringWindowToTop(hwnd);
        if GetFocus() != hwnd {
            let _ = SetFocus(Some(hwnd));
        }
    };
    let _ = unsafe { SetForegroundWindow(hwnd) };
    if has_foreground() {
        finish();
        return true;
    }
    // Zero-delta mouse input grants foreground permission to our process
    // without touching keyboard or IME state (technique from Smooth).
    let nothing = [INPUT {
        r#type: INPUT_MOUSE,
        ..Default::default()
    }];
    if unsafe { SendInput(&nothing, size_of::<INPUT>() as i32) } == 1 {
        let _ = unsafe { SetForegroundWindow(hwnd) };
        if has_foreground() {
            finish();
            return true;
        }
    }
    let foreground = unsafe { GetForegroundWindow() };
    let from = unsafe { GetWindowThreadProcessId(foreground, None) };
    let to = unsafe { GetWindowThreadProcessId(hwnd, None) };
    if from != 0 && to != 0 && from != to {
        let attached = unsafe { AttachThreadInput(from, to, true) }.as_bool();
        let _ = unsafe { SetForegroundWindow(hwnd) };
        if attached {
            let _ = unsafe { AttachThreadInput(from, to, false) };
        }
        if has_foreground() {
            finish();
            return true;
        }
    }
    // Alt+Tab switch path succeeds even when an elevated window holds focus
    // or when `SendInput` is blocked.
    unsafe {
        SwitchToThisWindow(hwnd, true);
    }
    if has_foreground() {
        finish();
        return true;
    }
    false
}

/// Puts premultiplied BGRA `pixels` of `size` on the layered window `hwnd`
/// at `origin` (screen pixels), at opacity `alpha`.
pub(super) fn upload_layered(
    hwnd: HWND,
    pixels: &[u8],
    size: (i32, i32),
    origin: (i32, i32),
    alpha: u8,
) -> windows::core::Result<()> {
    let (width, height) = size;
    let expected = (width > 0 && height > 0)
        .then(|| {
            (width as usize)
                .checked_mul(height as usize)
                .and_then(|px| px.checked_mul(4))
        })
        .flatten();
    if expected != Some(pixels.len()) {
        return Err(windows::core::Error::new(
            windows::Win32::Foundation::E_INVALIDARG,
            "layered window image has the wrong size",
        ));
    }
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let dc = unsafe { CreateCompatibleDC(None) };
    if dc.is_invalid() {
        return Err(windows::core::Error::from_thread());
    }
    let mut bits = std::ptr::null_mut();
    let bitmap =
        match unsafe { CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) } {
            Ok(bitmap) => bitmap,
            Err(error) => {
                let _ = unsafe { DeleteDC(dc) };
                return Err(error);
            }
        };
    if bits.is_null() {
        unsafe {
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(dc);
        }
        return Err(windows::core::Error::from_thread());
    }
    unsafe { std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast::<u8>(), pixels.len()) };
    let previous = unsafe { SelectObject(dc, bitmap.into()) };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: alpha,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    let result = unsafe {
        UpdateLayeredWindow(
            hwnd,
            None,
            Some(&POINT {
                x: origin.0,
                y: origin.1,
            }),
            Some(&SIZE {
                cx: width,
                cy: height,
            }),
            Some(dc),
            Some(&POINT::default()),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        )
    };
    unsafe {
        SelectObject(dc, previous);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
    }
    result
}

/// Shows `frame` on the layered, never-activated popup `hwnd` at `origin`.
pub(super) fn present_layered(
    hwnd: HWND,
    frame: &FrameBuffer,
    origin: (i32, i32),
    alpha: u8,
) -> windows::core::Result<()> {
    upload_layered(
        hwnd,
        &frame.pixels_pbgra,
        (frame.width as i32, frame.height as i32),
        origin,
        alpha,
    )?;
    let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
    Ok(())
}
