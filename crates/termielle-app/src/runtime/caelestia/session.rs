//! Caelestia right-edge Session / Power drawer (`TermielleCaelestiaSession`).
//!
//! Anchored flush on the right edge inside the outer screen frame:
//! Lock · Sleep · Sign out · Restart · Shut down.

use std::cell::RefCell;

use crate::theme::wallpaper::CaelestiaScheme;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Shutdown::{EWX_LOGOFF, ExitWindowsEx, SHUTDOWN_REASON};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, IDC_HAND, LoadCursorW,
    MA_NOACTIVATE, PostThreadMessageW, SetCursor, WM_APP,
    WM_KEYDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_SETCURSOR,
};
use windows::core::{PCWSTR, w};

use super::drawer::Drawer;
use super::ui::{self, icon};

const SESSION_CLASS: PCWSTR = w!("TermielleCaelestiaSession");
const WM_MOUSELEAVE: u32 = 0x02A3;
pub(crate) const MSG_SESSION_INPUT: u32 = WM_APP + 44;

const SESS_W_DP: u32 = 164;
const SESS_H_DP: u32 = 248;
const SESS_SLIDE_DP: f32 = 20.0;

#[derive(Clone, Copy, Debug)]
pub(crate) enum SessionEvent {
    Hover(i32, i32),
    Leave,
    Click(i32, i32),
    Dismiss,
}

thread_local! {
    static SESS_TID: RefCell<u32> = const { RefCell::new(0) };
    static SESS_EVENTS: RefCell<Vec<SessionEvent>> = const { RefCell::new(Vec::new()) };
    static SESS_TRACKING: RefCell<bool> = const { RefCell::new(false) };
}

pub(crate) fn set_session_thread_id(tid: u32) {
    SESS_TID.with(|c| *c.borrow_mut() = tid);
}

pub(crate) fn drain_session_events() -> Vec<SessionEvent> {
    SESS_EVENTS.with(|c| std::mem::take(&mut *c.borrow_mut()))
}

fn push_session_event(ev: SessionEvent) {
    SESS_EVENTS.with(|c| c.borrow_mut().push(ev));
    SESS_TID.with(|c| {
        let tid = *c.borrow();
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, MSG_SESSION_INPUT, WPARAM(0), LPARAM(0));
            }
        }
    });
}

#[inline]
fn signed_lo(v: usize) -> i32 {
    (v as u16) as i16 as i32
}

#[inline]
fn signed_hi(v: usize) -> i32 {
    ((v >> 16) as u16) as i16 as i32
}

unsafe extern "system" fn session_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR => {
            if let Ok(cursor) = unsafe { LoadCursorW(None, IDC_HAND) } {
                unsafe {
                    SetCursor(Some(cursor));
                }
            }
            LRESULT(1)
        }
        WM_KEYDOWN if wparam.0 as u16 == VK_ESCAPE.0 => {
            push_session_event(SessionEvent::Dismiss);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            SESS_TRACKING.with(|cell| {
                if !*cell.borrow() {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    if unsafe { TrackMouseEvent(&raw mut tme) }.is_ok() {
                        *cell.borrow_mut() = true;
                    }
                }
            });
            push_session_event(SessionEvent::Hover(
                signed_lo(lparam.0 as usize),
                signed_hi(lparam.0 as usize),
            ));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            SESS_TRACKING.with(|cell| *cell.borrow_mut() = false);
            push_session_event(SessionEvent::Leave);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            push_session_event(SessionEvent::Click(
                signed_lo(lparam.0 as usize),
                signed_hi(lparam.0 as usize),
            ));
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SessionAction {
    Lock,
    Sleep,
    SignOut,
    Reboot,
    Shutdown,
}

/// Icon, label, action, and whether it closes every open app.
const ITEMS: [(&str, &str, SessionAction, bool); 5] = [
    (icon::LOCK, "Lock", SessionAction::Lock, false),
    (icon::MOON, "Sleep", SessionAction::Sleep, false),
    (icon::SIGN_OUT, "Sign out", SessionAction::SignOut, false),
    (icon::RESTART, "Restart", SessionAction::Reboot, true),
    (icon::POWER, "Shut down", SessionAction::Shutdown, true),
];

pub(crate) struct SessionDrawer {
    pub(super) win: Drawer,
    hovered: Option<usize>,
}

impl SessionDrawer {
    pub(crate) fn new() -> windows::core::Result<Self> {
        Ok(Self {
            win: Drawer::new(SESSION_CLASS, Some(session_wndproc), (SESS_SLIDE_DP, 0.0))?,
            hovered: None,
        })
    }

    pub(crate) fn is_open(&self) -> bool {
        self.win.anim.is_open_intent()
    }

    pub(crate) fn is_animating(&self) -> bool {
        self.win.anim.is_animating()
    }

    pub(crate) fn toggle(&mut self) -> bool {
        if self.win.anim.is_open_intent() {
            self.win.anim.close();
            self.hovered = None;
            false
        } else {
            self.win.anim.open();
            true
        }
    }

    pub(crate) fn hide(&mut self) {
        self.win.hide();
        self.hovered = None;
    }

    pub(crate) fn step_anim(&mut self) -> bool {
        self.win.step()
    }

    pub(crate) fn handle_event(&mut self, ev: SessionEvent) -> bool {
        let scale = self.win.scale.max(0.5);
        match ev {
            SessionEvent::Dismiss => {
                self.hide();
                false
            }
            SessionEvent::Leave => self.hovered.take().is_some(),
            SessionEvent::Hover(_dx, dy) => {
                let ly = (dy as f32 / scale).round() as i32;
                let idx = item_index_at_y(ly);
                if idx != self.hovered {
                    self.hovered = idx;
                    return true;
                }
                false
            }
            SessionEvent::Click(_dx, dy) => {
                let ly = (dy as f32 / scale).round() as i32;
                if let Some(idx) = item_index_at_y(ly) {
                    let action = ITEMS[idx].2;
                    self.hide();
                    execute_session_action(action);
                }
                false
            }
        }
    }

    pub(crate) fn render(
        &mut self,
        monitor: RECT,
        scale: f32,
        right_offset_dp: u32,
        scheme: CaelestiaScheme,
    ) {
        if !self.win.anim.is_active() {
            return;
        }
        let w_px = (SESS_W_DP as f32 * scale).round() as u32;
        let h_px = (SESS_H_DP as f32 * scale).round() as u32;
        self.win.begin(SESS_W_DP, SESS_H_DP, scale);

        let f = &mut self.win.frame;
        ui::panel(f, SESS_W_DP, SESS_H_DP, scheme);
        for (i, (glyph, label, _, destructive)) in ITEMS.iter().enumerate() {
            let y = 14 + i as i32 * 45;
            let hovered = self.hovered == Some(i);
            let (bg, ink) = match (hovered, *destructive) {
                (true, true) => (ui::DANGER_FILL, scheme.on_accent),
                (false, true) => (scheme.surface, ui::danger(scheme)),
                (hovered, false) => ui::state(hovered, false, scheme),
            };
            ui::fill(f, (14, y, SESS_W_DP - 28, 40), 14, bg);
            ui::centred(f, glyph, (24, y, 24, 40), ui::ICON_ROW, false, ink);
            ui::text(f, label, (58, y, SESS_W_DP - 80, 40), ui::BODY, true, ink);
        }

        let mon_h = monitor.bottom - monitor.top;
        let origin_x =
            monitor.right - w_px as i32 - (right_offset_dp as f32 * scale).round() as i32 - 8;
        let origin_y = monitor.top + (mon_h - h_px as i32) / 2;
        self.win.present((origin_x, origin_y));
    }
}

fn item_index_at_y(ly: i32) -> Option<usize> {
    if ly < 14 {
        return None;
    }
    let idx = ((ly - 14) / 45) as usize;
    let rem = (ly - 14) % 45;
    (idx < ITEMS.len() && rem <= 40).then_some(idx)
}

fn execute_session_action(action: SessionAction) {
    use crate::bar::shell::{ShellAction, activate};
    match action {
        SessionAction::Lock => super::lock_screen(),
        SessionAction::Sleep => activate(ShellAction::Sleep),
        SessionAction::SignOut => unsafe {
            let _ = ExitWindowsEx(EWX_LOGOFF, SHUTDOWN_REASON(0));
        },
        SessionAction::Reboot => activate(ShellAction::Restart),
        SessionAction::Shutdown => activate(ShellAction::Shutdown),
    }
}
