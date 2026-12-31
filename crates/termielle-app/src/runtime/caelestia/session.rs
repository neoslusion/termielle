//! Caelestia right-edge Session / Power drawer (`TermielleCaelestiaSession`).
//!
//! Anchored flush on the right edge inside the outer screen frame:
//! Lock · Sleep · Sign out · Restart · Shut down.

use crate::theme::wallpaper::CaelestiaScheme;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Shutdown::{EWX_LOGOFF, ExitWindowsEx, SHUTDOWN_REASON};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, IDC_HAND, LoadCursorW, MA_NOACTIVATE, SetCursor, WM_APP, WM_KEYDOWN,
    WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCHITTEST, WM_SETCURSOR,
};
use windows::core::{PCWSTR, w};

use super::drawer::Drawer;
use super::input::InputQueue;
use super::space;
use super::ui::{self, icon};

const SESSION_CLASS: PCWSTR = w!("TermielleCaelestiaSession");
const WM_MOUSELEAVE: u32 = 0x02A3;
pub(crate) const MSG_SESSION_INPUT: u32 = WM_APP + 44;

const ITEM_W_DP: u32 = 132;
const ITEM_H_DP: u32 = 40;
const SESS_SLIDE_DP: f32 = 20.0;

#[derive(Clone, Copy, Debug)]
pub(crate) enum SessionEvent {
    Hover(i32, i32),
    Leave,
    Click(i32, i32),
    Dismiss,
}

thread_local! {
    static INPUT: InputQueue<SessionEvent> = const { InputQueue::new(MSG_SESSION_INPUT) };
}

pub(crate) fn drain_session_events() -> Vec<SessionEvent> {
    INPUT.with(InputQueue::drain)
}

fn push_session_event(ev: SessionEvent) {
    INPUT.with(|q| q.push(ev));
}

unsafe extern "system" fn session_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => {
            if let Some(hit) = super::compose::hit_test_shadow(hwnd, lparam) {
                return hit;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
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
            INPUT.with(|q| q.track_leave(hwnd));
            let (x, y) = super::compose::content_xy(hwnd, lparam);
            push_session_event(SessionEvent::Hover(x, y));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            INPUT.with(|q| q.left(SessionEvent::Leave));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = super::compose::content_xy(hwnd, lparam);
            push_session_event(SessionEvent::Click(x, y));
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
            win: Drawer::new(SESSION_CLASS, Some(session_wndproc), (SESS_SLIDE_DP, 0.0))?
                .slide_from_frame(),
            hovered: None,
        })
    }

    pub(crate) fn is_open(&self) -> bool {
        self.win.anim.is_open_intent()
    }

    pub(crate) fn is_animating(&self) -> bool {
        self.win.is_animating()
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
                self.win.anim.close();
                self.hovered = None;
                true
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
        let (pad, step) = (space::panel(), item_step());
        let w_dp = ITEM_W_DP + 2 * pad as u32;
        let h_dp = (2 * pad + (ITEMS.len() as i32 - 1) * step) as u32 + ITEM_H_DP;
        let w_px = (w_dp as f32 * scale).round() as u32;
        let h_px = (h_dp as f32 * scale).round() as u32;
        self.win.begin(w_dp, h_dp, scale);

        let f = &mut self.win.frame;
        ui::panel(f, w_dp, h_dp, scheme);
        for (i, (glyph, label, _, destructive)) in ITEMS.iter().enumerate() {
            let y = pad + i as i32 * step;
            let hovered = self.hovered == Some(i);
            let (bg, ink) = match (hovered, *destructive) {
                (true, true) => (ui::DANGER_FILL, scheme.on_accent),
                (false, true) => (scheme.surface, ui::danger(scheme)),
                (hovered, false) => ui::state(hovered, false, scheme),
            };
            ui::fill(f, (pad, y, ITEM_W_DP, ITEM_H_DP), 14, bg);
            ui::centred(
                f,
                glyph,
                (pad + 10, y, 24, ITEM_H_DP),
                ui::ICON_ROW,
                false,
                ink,
            );
            ui::text(
                f,
                label,
                (pad + 44, y, ITEM_W_DP - 48, ITEM_H_DP),
                ui::BODY,
                true,
                ink,
            );
        }

        let mon_h = monitor.bottom - monitor.top;
        let origin_x = monitor.right
            - w_px as i32
            - ((right_offset_dp as f32 + space::frame()) * scale).round() as i32;
        let origin_y = monitor.top + (mon_h - h_px as i32) / 2;
        self.win.present((origin_x, origin_y));
    }
}

/// From the top of one item to the next, in dp.
fn item_step() -> i32 {
    ITEM_H_DP as i32 + space::gap(space::S)
}

fn item_index_at_y(ly: i32) -> Option<usize> {
    let from_first = ly - space::panel();
    if from_first < 0 {
        return None;
    }
    let idx = (from_first / item_step()) as usize;
    let rem = from_first % item_step();
    (idx < ITEMS.len() && rem < ITEM_H_DP as i32).then_some(idx)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_item_takes_clicks_exactly_where_it_is_drawn() {
        for i in 0..ITEMS.len() {
            let top = space::panel() + i as i32 * item_step();
            assert_eq!(item_index_at_y(top - 1), None);
            assert_eq!(item_index_at_y(top), Some(i));
            assert_eq!(item_index_at_y(top + ITEM_H_DP as i32 - 1), Some(i));
            assert_eq!(item_index_at_y(top + ITEM_H_DP as i32), None);
        }
    }
}
