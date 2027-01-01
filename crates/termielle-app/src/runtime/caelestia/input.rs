//! Mouse and keyboard input on its way from a panel's window procedure to the
//! shell loop. Both run on the shell thread: the procedure only records the
//! event, and the posted message makes the loop handle it.

use std::cell::{Cell, RefCell};

use std::thread::LocalKey;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, IDC_HAND, LoadCursorW, MA_NOACTIVATE, PostThreadMessageW, SetCursor,
    WM_KEYDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST,
    WM_SETCURSOR,
};

const WM_MOUSELEAVE: u32 = 0x02A3;

pub(super) struct InputQueue<T> {
    events: RefCell<Vec<T>>,
    message: u32,
    tracking: Cell<bool>,
}

impl<T> InputQueue<T> {
    /// `message` is posted to the thread for every event.
    pub(super) const fn new(message: u32) -> Self {
        Self {
            events: RefCell::new(Vec::new()),
            message,
            tracking: Cell::new(false),
        }
    }

    pub(super) fn push(&self, event: T) {
        self.events.borrow_mut().push(event);
        unsafe {
            let _ = PostThreadMessageW(GetCurrentThreadId(), self.message, WPARAM(0), LPARAM(0));
        }
    }

    pub(super) fn drain(&self) -> Vec<T> {
        self.events.take()
    }

    /// Call on every mouse move, so Windows reports when the mouse leaves.
    pub(super) fn track_leave(&self, hwnd: HWND) {
        if self.tracking.get() {
            return;
        }
        let mut track = TRACKMOUSEEVENT {
            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: hwnd,
            dwHoverTime: 0,
        };
        self.tracking
            .set(unsafe { TrackMouseEvent(&raw mut track) }.is_ok());
    }

    /// Records the event for the mouse having left.
    pub(super) fn left(&self, event: T) {
        self.tracking.set(false);
        self.push(event);
    }
}

/// What the mouse and keyboard do to a slide-in panel. Places are in the
/// panel's own pixels, except the wheel's, which are on the screen.
pub(super) enum PanelInput {
    Hover(i32, i32),
    Leave,
    Click(i32, i32),
    Escape,
    Wheel(i32, i32, i16),
}

/// The events of one slide-in panel.
pub(super) trait PanelEvent: Sized + 'static {
    fn queue() -> &'static LocalKey<InputQueue<Self>>;

    /// `None` leaves the input to Windows.
    fn from_input(input: PanelInput) -> Option<Self>;
}

/// The window procedure of every slide-in panel.
pub(super) unsafe extern "system" fn panel_wndproc<E: PanelEvent>(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let input = match msg {
        WM_NCHITTEST => {
            if let Some(hit) = super::compose::hit_test_shadow(hwnd, lparam) {
                return hit;
            }
            None
        }
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR => {
            if let Ok(cursor) = unsafe { LoadCursorW(None, IDC_HAND) } {
                unsafe {
                    SetCursor(Some(cursor));
                }
            }
            return LRESULT(1);
        }
        WM_KEYDOWN if wparam.0 as u16 == VK_ESCAPE.0 => Some(PanelInput::Escape),
        WM_MOUSEMOVE => {
            E::queue().with(|q| q.track_leave(hwnd));
            let (x, y) = super::compose::content_xy(hwnd, lparam);
            Some(PanelInput::Hover(x, y))
        }
        WM_MOUSELEAVE => Some(PanelInput::Leave),
        WM_LBUTTONUP => {
            let (x, y) = super::compose::content_xy(hwnd, lparam);
            Some(PanelInput::Click(x, y))
        }
        WM_MOUSEWHEEL => Some(PanelInput::Wheel(
            i32::from(lparam.0 as u16 as i16),
            i32::from((lparam.0 >> 16) as u16 as i16),
            (wparam.0 >> 16) as u16 as i16,
        )),
        _ => None,
    };
    let Some(event) = input.and_then(E::from_input) else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    E::queue().with(|q| {
        if msg == WM_MOUSELEAVE {
            q.left(event);
        } else {
            q.push(event);
        }
    });
    LRESULT(0)
}
