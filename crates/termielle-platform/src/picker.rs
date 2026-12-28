//! Non-blocking screen color picker adapted from Smooth's `pick.rs`.

use std::sync::atomic::{AtomicI64, AtomicU8, Ordering::SeqCst};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetDC, GetPixel, ReleaseDC};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetCursorPos, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT,
    PostQuitMessage, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_RBUTTONDOWN, WM_RBUTTONUP,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerEvent {
    Move { x: i32, y: i32, bgra: [u8; 4] },
    Picked { x: i32, y: i32, bgra: [u8; 4] },
    Cancelled,
}

/// Formats `[B, G, R, A]` as uppercase `#RRGGBB`.
pub fn format_hex([b, g, r, _]: [u8; 4]) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

const IDLE: u8 = 0;
const LOOKING: u8 = 1;
const TAKEN: u8 = 2;
const DROPPED: u8 = 3;

static AT: AtomicI64 = AtomicI64::new(0);
static STATE: AtomicU8 = AtomicU8::new(IDLE);

fn pixel_at(x: i32, y: i32) -> [u8; 4] {
    unsafe {
        let dc = GetDC(None);
        let raw = GetPixel(dc, x, y).0;
        ReleaseDC(None, dc);
        let r = (raw & 0xFF) as u8;
        let g = ((raw >> 8) & 0xFF) as u8;
        let b = ((raw >> 16) & 0xFF) as u8;
        [b, g, r, 255]
    }
}

fn finish(state: u8) -> LRESULT {
    STATE.store(state, SeqCst);
    unsafe {
        PostQuitMessage(0);
    }
    LRESULT(1)
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && STATE.load(SeqCst) == LOOKING {
        let pt = unsafe { (*(lparam.0 as *const MSLLHOOKSTRUCT)).pt };
        AT.store(((pt.x as i64) << 32) | (pt.y as u32 as i64), SeqCst);
        match wparam.0 as u32 {
            WM_LBUTTONDOWN | WM_RBUTTONDOWN => return LRESULT(1),
            WM_LBUTTONUP => return finish(TAKEN),
            WM_RBUTTONUP => return finish(DROPPED),
            _ => {}
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn key_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32
        && STATE.load(SeqCst) == LOOKING
        && unsafe { (*(lparam.0 as *const KBDLLHOOKSTRUCT)).vkCode } == u32::from(VK_ESCAPE.0)
    {
        return finish(DROPPED);
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

pub struct ColorPicker {
    _hook_thread: Option<JoinHandle<()>>,
    _poll_thread: Option<JoinHandle<()>>,
}

impl ColorPicker {
    /// Starts picking a color under the pointer. Returns `None` if a pick is already active.
    pub fn start(on_event: impl Fn(PickerEvent) + Send + 'static) -> Option<Self> {
        STATE.compare_exchange(IDLE, LOOKING, SeqCst, SeqCst).ok()?;
        let mut pt = windows::Win32::Foundation::POINT::default();
        let _ = unsafe { GetCursorPos(&raw mut pt) };
        AT.store(((pt.x as i64) << 32) | (pt.y as u32 as i64), SeqCst);

        let hook_thread = std::thread::Builder::new()
            .name("termielle-picker-hook".into())
            .spawn(|| unsafe {
                let hooks = [
                    SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0),
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_proc), None, 0),
                ];
                if hooks.iter().all(Result::is_ok) {
                    let mut msg = MSG::default();
                    while GetMessageW(&raw mut msg, None, 0, 0).as_bool() {}
                } else {
                    STATE.store(DROPPED, SeqCst);
                }
                for h in hooks.into_iter().flatten() {
                    let _ = UnhookWindowsHookEx(h);
                }
            })
            .ok();

        let poll_thread = std::thread::Builder::new()
            .name("termielle-picker".into())
            .spawn(move || {
                let mut last: Option<([u8; 4], i32, i32)> = None;
                loop {
                    let st = STATE.load(SeqCst);
                    let at = AT.load(SeqCst);
                    let (x, y) = ((at >> 32) as i32, at as i32);
                    if st == DROPPED {
                        on_event(PickerEvent::Cancelled);
                        break;
                    }
                    let bgra = pixel_at(x, y);
                    if st == TAKEN {
                        on_event(PickerEvent::Picked { x, y, bgra });
                        break;
                    }
                    if last != Some((bgra, x, y)) {
                        last = Some((bgra, x, y));
                        on_event(PickerEvent::Move { x, y, bgra });
                    }
                    std::thread::sleep(Duration::from_millis(16));
                }
                STATE.store(IDLE, SeqCst);
            })
            .ok();

        Some(Self {
            _hook_thread: hook_thread,
            _poll_thread: poll_thread,
        })
    }

    pub fn is_active() -> bool {
        STATE.load(SeqCst) != IDLE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_hex_outputs_uppercase_rrggbb() {
        assert_eq!(format_hex([0xCC, 0xBB, 0xAA, 0xFF]), "#AABBCC");
        assert_eq!(format_hex([0x05, 0x0A, 0xFF, 0x80]), "#FF0A05");
    }
}
