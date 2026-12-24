//! Mouse and keyboard input on its way from a panel's window procedure to the
//! shell loop. Both run on the shell thread: the procedure only records the
//! event, and the posted message makes the loop handle it.

use std::cell::{Cell, RefCell};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW;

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
