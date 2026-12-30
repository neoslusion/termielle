//! Hyprland `bindm` mouse gestures: `Alt` + Left-drag to move/swap windows
//! and `Alt` + Right-drag to resize floating windows or BSP splits.
//!
//! Uses a single `WH_MOUSE_LL` hook that fast-paths immediately when `Alt` is
//! not pressed (zero overhead during normal desktop use).

use std::cell::{Cell, RefCell};

use termielle_wm::dotfiles::Keybind;
use termielle_wm::snapshot::WindowId;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GA_ROOT, GetAncestor, GetWindowRect, HC_ACTION, HHOOK, MSLLHOOKSTRUCT,
    SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
    SetWindowsHookExW, UnhookWindowsHookEx, WH_MOUSE_LL, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WindowFromPoint,
};

use super::hotkeys::{ModMask, live_modifier_mask};
use super::{WmCommand, bind_action_to_cmd, dispatch};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DragKind {
    Move,
    Resize,
}

#[derive(Clone, Copy, Debug)]
struct ActiveDrag {
    kind: DragKind,
    hwnd: HWND,
    start_cursor: POINT,
    start_rect: RECT,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ModSpec {
    ctrl: bool,
    alt: bool,
    win: bool,
}

impl ModSpec {
    fn from_str(raw: &str) -> Self {
        let lower = raw.to_ascii_lowercase();
        let ctrl = lower.contains("ctrl");
        let alt = lower.contains("alt");
        let win = lower.contains("win") || lower.contains("super");
        if !ctrl && !alt && !win {
            Self {
                ctrl: false,
                alt: false,
                win: true,
            }
        } else {
            Self { ctrl, alt, win }
        }
    }
}

/// One notch of a mouse wheel. Touchpads and smooth wheels send smaller steps.
const NOTCH: i32 = 120;

thread_local! {
    /// The dotfiles' wheel binds: modifiers, whether it scrolls down, action.
    static WHEEL_BINDS: RefCell<Vec<(ModMask, bool, WmCommand)>> = const { RefCell::new(Vec::new()) };
    /// Scrolling not yet worth a full notch.
    static WHEEL_REST: Cell<i32> = const { Cell::new(0) };
    static DRAG_STATE: RefCell<Option<ActiveDrag>> = const { RefCell::new(None) };
    static MOUSE_ENABLED: RefCell<bool> = const { RefCell::new(false) };
    static MOUSE_MOD: RefCell<ModSpec> = const { RefCell::new(ModSpec { ctrl: false, alt: false, win: true }) };
}

fn wheel_command(held: ModMask, down: bool) -> Option<WmCommand> {
    if held == ModMask::NONE {
        return None;
    }
    WHEEL_BINDS.with(|c| {
        c.borrow()
            .iter()
            .find(|(mods, d, _)| *mods == held && *d == down)
            .map(|(_, _, cmd)| cmd.clone())
    })
}

/// The wheel binds in `keybinds`, and workspace stepping on the main modifier
/// when the dotfiles don't use the wheel there.
fn wheel_binds(modifier: &str, keybinds: &[Keybind]) -> Vec<(ModMask, bool, WmCommand)> {
    let mut binds: Vec<(ModMask, bool, WmCommand)> = Vec::new();
    for kb in keybinds {
        let down = match kb.key.to_ascii_lowercase().as_str() {
            "mouse_down" => true,
            "mouse_up" => false,
            _ => continue,
        };
        let mods = ModMask::of_bind(kb);
        let cmd = bind_action_to_cmd(&kb.action);
        match binds.iter_mut().find(|b| b.0 == mods && b.1 == down) {
            Some(bind) => bind.2 = WmCommand::Sequence(vec![bind.2.clone(), cmd]),
            None => binds.push((mods, down, cmd)),
        }
    }
    let base = ModMask::parse(modifier);
    if !binds.iter().any(|b| b.0 == base) {
        binds.push((base, true, WmCommand::SwitchWorkspaceRelative(1)));
        binds.push((base, false, WmCommand::SwitchWorkspaceRelative(-1)));
    }
    binds
}

fn drag_modifier_held() -> bool {
    let spec = MOUSE_MOD.with(|c| *c.borrow());
    unsafe {
        let alt = (GetAsyncKeyState(i32::from(VK_MENU.0)) as u16 & 0x8000) != 0;
        let ctrl = (GetAsyncKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0;
        let win = (GetAsyncKeyState(i32::from(VK_LWIN.0)) as u16 & 0x8000) != 0
            || (GetAsyncKeyState(i32::from(VK_RWIN.0)) as u16 & 0x8000) != 0;
        alt == spec.alt && ctrl == spec.ctrl && win == spec.win
    }
}

pub(super) fn target_root_window(pt: POINT) -> Option<(HWND, RECT)> {
    let raw = unsafe { WindowFromPoint(pt) };
    if raw.0.is_null() {
        return None;
    }
    let root = unsafe { GetAncestor(raw, GA_ROOT) };
    if root.0.is_null() {
        return None;
    }
    // Only drag/resize windows actually tracked by our WM.
    if !super::is_window_managed(WindowId(root.0 as isize)) {
        return None;
    }
    let mut rect = RECT::default();
    unsafe { GetWindowRect(root, &raw mut rect) }.ok()?;
    Some((root, rect))
}

unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code != HC_ACTION as i32 {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    let enabled = MOUSE_ENABLED.with(|c| *c.borrow());
    if !enabled {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
    let msg = wparam.0 as u32;
    let pt = info.pt;

    match msg {
        WM_MOUSEWHEEL => {
            let delta = i32::from((info.mouseData >> 16) as i16);
            // Hyprland's `mouse_down` is scrolling down, a negative step here.
            if let Some(cmd) = wheel_command(live_modifier_mask(), delta < 0) {
                super::hotkeys::notify_super_interrupted();
                let rest = WHEEL_REST.get();
                let total = if rest.signum() == -delta.signum() {
                    delta
                } else {
                    rest + delta
                };
                WHEEL_REST.set(total % NOTCH);
                if total.abs() >= NOTCH {
                    super::hotkeys::inject_menu_mask_key();
                    let _ = dispatch(cmd);
                }
                return LRESULT(1);
            }
        }
        WM_MBUTTONDOWN if drag_modifier_held() => {
            super::hotkeys::notify_super_interrupted();
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN if drag_modifier_held() => {
            super::hotkeys::notify_super_interrupted();
            if let Some((hwnd, start_rect)) = target_root_window(pt) {
                let kind = if msg == WM_LBUTTONDOWN {
                    DragKind::Move
                } else {
                    DragKind::Resize
                };
                DRAG_STATE.with(|cell| {
                    *cell.borrow_mut() = Some(ActiveDrag {
                        kind,
                        hwnd,
                        start_cursor: pt,
                        start_rect,
                    });
                });
                // Prevent Start Menu / app menu activation when `Win+Alt` is released after dragging.
                super::hotkeys::inject_menu_mask_key();
                return LRESULT(1);
            }
        }
        WM_MOUSEMOVE => {
            let active = DRAG_STATE.with(|c| *c.borrow());
            if let Some(drag) = active {
                let dx = pt.x - drag.start_cursor.x;
                let dy = pt.y - drag.start_cursor.y;
                match drag.kind {
                    DragKind::Move => {
                        let nx = drag.start_rect.left + dx;
                        let ny = drag.start_rect.top + dy;
                        unsafe {
                            let _ = SetWindowPos(
                                drag.hwnd,
                                None,
                                nx,
                                ny,
                                0,
                                0,
                                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                            );
                        }
                    }
                    DragKind::Resize => {
                        let nw = (drag.start_rect.right - drag.start_rect.left + dx).max(240);
                        let nh = (drag.start_rect.bottom - drag.start_rect.top + dy).max(160);
                        unsafe {
                            let _ = SetWindowPos(
                                drag.hwnd,
                                None,
                                0,
                                0,
                                nw,
                                nh,
                                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                            );
                        }
                    }
                }
            }
        }
        WM_LBUTTONUP => {
            let finished = DRAG_STATE.with(|c| {
                if c.borrow().is_some_and(|d| d.kind == DragKind::Move) {
                    c.borrow_mut().take()
                } else {
                    None
                }
            });
            if let Some(drag) = finished {
                let _ = dispatch(WmCommand::MouseDropMove {
                    window: WindowId(drag.hwnd.0 as isize),
                    x: pt.x,
                    y: pt.y,
                });
                return LRESULT(1);
            }
        }
        WM_RBUTTONUP => {
            let finished = DRAG_STATE.with(|c| {
                if c.borrow().is_some_and(|d| d.kind == DragKind::Resize) {
                    c.borrow_mut().take()
                } else {
                    None
                }
            });
            if let Some(drag) = finished {
                let dx = pt.x - drag.start_cursor.x;
                let _ = dispatch(WmCommand::MouseDropResize {
                    window: WindowId(drag.hwnd.0 as isize),
                    dx,
                });
                return LRESULT(1);
            }
        }
        _ => {}
    }

    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// RAII wrapper for the optional `Alt`+drag low-level mouse hook.
pub(crate) struct AltMouseHook {
    hook: Option<HHOOK>,
}

impl AltMouseHook {
    pub(crate) fn new(enabled: bool, modifier: &str, keybinds: &[Keybind]) -> Self {
        let mut s = Self { hook: None };
        s.configure(enabled, modifier, keybinds);
        s
    }

    pub(crate) fn configure(&mut self, enabled: bool, modifier: &str, keybinds: &[Keybind]) {
        WHEEL_BINDS.with(|c| *c.borrow_mut() = wheel_binds(modifier, keybinds));
        MOUSE_MOD.with(|c| *c.borrow_mut() = ModSpec::from_str(modifier));
        MOUSE_ENABLED.with(|c| *c.borrow_mut() = enabled);
        if enabled && self.hook.is_none() {
            if let Ok(h) = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), None, 0) }
            {
                self.hook = Some(h);
            }
        } else if !enabled {
            self.uninstall();
        }
    }

    fn uninstall(&mut self) {
        DRAG_STATE.with(|c| *c.borrow_mut() = None);
        if let Some(h) = self.hook.take() {
            unsafe {
                let _ = UnhookWindowsHookEx(h);
            }
        }
    }
}

impl Drop for AltMouseHook {
    fn drop(&mut self) {
        MOUSE_ENABLED.with(|c| *c.borrow_mut() = false);
        self.uninstall();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termielle_wm::dotfiles::BindAction;

    #[test]
    fn dotfile_wheel_binds_replace_the_default_steps() {
        let bind = |modifiers: &str, key: &str, action| Keybind {
            modifiers: modifiers.into(),
            key: key.into(),
            action,
            repeat: false,
        };
        let keybinds = [
            bind("Win", "mouse_down", BindAction::WorkspaceRelative(-1)),
            bind("Win+Ctrl", "mouse_up", BindAction::WorkspaceRelative(10)),
            bind("Win", "Q", BindAction::CloseActive),
        ];
        WHEEL_BINDS.with(|c| *c.borrow_mut() = wheel_binds("Win", &keybinds));
        let step = |mods, down| match wheel_command(mods, down) {
            Some(WmCommand::SwitchWorkspaceRelative(n)) => Some(n),
            _ => None,
        };
        assert_eq!(step(ModMask::WIN, true), Some(-1), "from the dotfiles");
        assert_eq!(step(ModMask::WIN, false), None, "not bound there");
        let ctrl_win = ModMask::WIN.union(ModMask::CTRL);
        assert_eq!(step(ctrl_win, false), Some(10));
        assert_eq!(step(ctrl_win, true), None);
        assert_eq!(step(ModMask::NONE, true), None);

        WHEEL_BINDS.with(|c| *c.borrow_mut() = wheel_binds("Win", &[]));
        assert_eq!(step(ModMask::WIN, true), Some(1), "the default");
        assert_eq!(step(ModMask::WIN, false), Some(-1), "the default");
    }
}
