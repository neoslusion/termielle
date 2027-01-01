//! Hyprland `bindm` mouse gestures: `Alt` + Left-drag to move/swap windows
//! and `Alt` + Right-drag to resize floating windows or BSP splits.
//!
//! Uses a single `WH_MOUSE_LL` hook that fast-paths immediately when `Alt` is
//! not pressed (zero overhead during normal desktop use).

use std::cell::{Cell, RefCell};

use termielle_wm::dotfiles::Keybind;
use termielle_wm::snapshot::WindowId;
use termielle_wm::tree::Corner;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_LBUTTON, VK_LWIN, VK_MBUTTON, VK_MENU, VK_RBUTTON, VK_RWIN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GA_ROOT, GUI_INMENUMODE, GUI_INMOVESIZE, GUI_POPUPMENUMODE, GUI_SYSTEMMENUMODE,
    GUITHREADINFO, GetAncestor, GetCursorPos, GetGUIThreadInfo, GetWindowRect, HC_ACTION, HHOOK,
    MSLLHOOKSTRUCT, PostThreadMessageW, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOSIZE,
    SWP_NOZORDER, SetWindowPos, SetWindowsHookExW, UnhookWindowsHookEx, WH_MOUSE_LL,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WindowFromPoint,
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
    corner: Corner,
    keep_shape: bool,
    /// Held by a key (`bindm = Super, Z, movewindow`), not a mouse button.
    by_key: bool,
}

impl ActiveDrag {
    /// Grabs the managed window under the cursor, by its nearest corner.
    fn begin(kind: DragKind, pt: POINT, by_key: bool) -> Option<Self> {
        let (hwnd, rect) = target_root_window(pt)?;
        Some(Self {
            kind,
            hwnd,
            start_cursor: pt,
            start_rect: rect,
            corner: Corner {
                left: pt.x < (rect.left + rect.right) / 2,
                top: pt.y < (rect.top + rect.bottom) / 2,
            },
            keep_shape: KEEP_SHAPE.with_borrow(|w| w.contains(&WindowId(hwnd.0 as isize))),
            by_key,
        })
    }

    /// Where the window goes with the cursor at `pt`: x, y, width and height.
    fn resized(&self, pt: POINT) -> (i32, i32, i32, i32) {
        let r = self.start_rect;
        let dx = pt.x - self.start_cursor.x;
        let dy = pt.y - self.start_cursor.y;
        let (old_w, old_h) = (r.right - r.left, r.bottom - r.top);
        let mut w = (old_w + if self.corner.left { -dx } else { dx }).max(240);
        let mut h = (old_h + if self.corner.top { -dy } else { dy }).max(160);
        if self.keep_shape && old_w > 0 && old_h > 0 {
            // As Hyprland does, the side pulled further decides.
            let ratio = f64::from(old_h) / f64::from(old_w);
            if f64::from(w) * ratio > f64::from(h) {
                h = (f64::from(w) * ratio).round() as i32;
            } else {
                w = (f64::from(h) / ratio).round() as i32;
            }
        }
        let x = if self.corner.left {
            r.right - w
        } else {
            r.left
        };
        let y = if self.corner.top { r.bottom - h } else { r.top };
        (x, y, w, h)
    }

    fn drop_at(self, pt: POINT) {
        let window = WindowId(self.hwnd.0 as isize);
        let _ = dispatch(match self.kind {
            DragKind::Move => WmCommand::MouseDropMove {
                window,
                x: pt.x,
                y: pt.y,
            },
            DragKind::Resize => WmCommand::MouseDropResize {
                window,
                by: (pt.x - self.start_cursor.x, pt.y - self.start_cursor.y),
                corner: self.corner,
            },
        });
    }
}

/// Ends the running drag if it is one of these, and drops the window at `pt`.
fn finish_drag(pt: POINT, wanted: impl Fn(&ActiveDrag) -> bool) -> bool {
    let drag = DRAG_STATE.with(|c| c.borrow_mut().take_if(|d| wanted(d)));
    let finished = drag.is_some();
    if let Some(drag) = drag {
        drag.drop_at(pt);
    }
    finished
}

/// Starts moving or resizing the window under the cursor until
/// [`release_held_drag`]. Runs on the thread of the mouse hook.
pub(super) fn hold_drag(resize: bool) {
    let mut pt = POINT::default();
    if !MOUSE_ENABLED.with(|c| *c.borrow()) || unsafe { GetCursorPos(&raw mut pt) }.is_err() {
        return;
    }
    let kind = if resize {
        DragKind::Resize
    } else {
        DragKind::Move
    };
    // A drag whose key-up got lost ends here.
    finish_drag(pt, |_| true);
    DRAG_STATE.with(|c| *c.borrow_mut() = ActiveDrag::begin(kind, pt, true));
}

pub(super) fn release_held_drag() {
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&raw mut pt) }.is_ok() {
        finish_drag(pt, |d| d.by_key);
    }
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
    /// Floating windows that keep their shape when resized.
    static KEEP_SHAPE: RefCell<Vec<WindowId>> = const { RefCell::new(Vec::new()) };
    static DRAG_STATE: RefCell<Option<ActiveDrag>> = const { RefCell::new(None) };
    /// Whether pointing at a window focuses it, and the window last pointed at.
    static FOLLOW: Cell<bool> = const { Cell::new(false) };
    static HOVERED: Cell<isize> = const { Cell::new(0) };
    static MOUSE_ENABLED: RefCell<bool> = const { RefCell::new(false) };
    static MOUSE_MOD: RefCell<ModSpec> = const { RefCell::new(ModSpec { ctrl: false, alt: false, win: true }) };
}

pub(super) fn set_keep_shape(windows: Vec<WindowId>) {
    KEEP_SHAPE.set(windows);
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

pub(super) fn window_rect(window: WindowId) -> Option<RECT> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(HWND(window.0 as *mut _), &raw mut rect) }.ok()?;
    Some(rect)
}

pub(super) fn overlap(a: &RECT, b: &RECT) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

/// Whether the focused app has a menu open or is being moved by its title bar.
pub(super) fn menu_or_drag_active() -> bool {
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    let busy = GUI_INMENUMODE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE | GUI_INMOVESIZE;
    unsafe { GetGUIThreadInfo(0, &raw mut info) }.is_ok() && info.flags.0 & busy.0 != 0
}

/// Reports the window at `pt` once each time the pointer enters one.
fn follow_mouse(pt: POINT) {
    let raw = unsafe { WindowFromPoint(pt) };
    let root = unsafe { GetAncestor(raw, GA_ROOT) }.0 as isize;
    if root == HOVERED.get() {
        return;
    }
    // Mid-drag the pointer crosses windows it isn't going to.
    let held = [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON]
        .iter()
        .any(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0);
    if held || DRAG_STATE.with(|c| c.borrow().is_some()) {
        return;
    }
    HOVERED.set(root);
    if super::is_window_managed(WindowId(root)) {
        let _ = dispatch(WmCommand::HoverWindow(WindowId(root)));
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
    let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
    let msg = wparam.0 as u32;
    let pt = info.pt;
    if msg == WM_MOUSEMOVE && FOLLOW.get() {
        follow_mouse(pt);
    }
    if msg == WM_LBUTTONDOWN && !drag_modifier_held() {
        // Asking a window what is under the pointer is too slow for a hook.
        let at = i64::from(pt.x as u32) | i64::from(pt.y) << 32;
        unsafe {
            let _ = PostThreadMessageW(
                GetCurrentThreadId(),
                super::MSG_PRESS,
                WPARAM(0),
                LPARAM(at as isize),
            );
        }
    }
    let enabled = MOUSE_ENABLED.with(|c| *c.borrow());
    if !enabled {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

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
            let kind = if msg == WM_LBUTTONDOWN {
                DragKind::Move
            } else {
                DragKind::Resize
            };
            if let Some(drag) = ActiveDrag::begin(kind, pt, false) {
                finish_drag(pt, |_| true);
                DRAG_STATE.with(|cell| *cell.borrow_mut() = Some(drag));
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
                        let (x, y, w, h) = drag.resized(pt);
                        unsafe {
                            let _ = SetWindowPos(
                                drag.hwnd,
                                None,
                                x,
                                y,
                                w,
                                h,
                                SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                            );
                        }
                    }
                }
            }
        }
        WM_LBUTTONUP if finish_drag(pt, |d| !d.by_key && d.kind == DragKind::Move) => {
            return LRESULT(1);
        }
        WM_RBUTTONUP if finish_drag(pt, |d| !d.by_key && d.kind == DragKind::Resize) => {
            return LRESULT(1);
        }
        _ => {}
    }

    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// RAII wrapper for the low-level mouse hook, for `Alt`+drag and focus that follows the mouse.
pub(crate) struct AltMouseHook {
    hook: Option<HHOOK>,
}

impl AltMouseHook {
    pub(crate) fn new(enabled: bool, modifier: &str, keybinds: &[Keybind], follow: bool) -> Self {
        let mut s = Self { hook: None };
        s.configure(enabled, modifier, keybinds, follow);
        s
    }

    pub(crate) fn configure(
        &mut self,
        enabled: bool,
        modifier: &str,
        keybinds: &[Keybind],
        follow: bool,
    ) {
        FOLLOW.set(follow);
        WHEEL_BINDS.with(|c| *c.borrow_mut() = wheel_binds(modifier, keybinds));
        MOUSE_MOD.with(|c| *c.borrow_mut() = ModSpec::from_str(modifier));
        MOUSE_ENABLED.with(|c| *c.borrow_mut() = enabled);
        let wanted = enabled || follow;
        if wanted && self.hook.is_none() {
            if let Ok(h) = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), None, 0) }
            {
                self.hook = Some(h);
            }
        } else if !wanted {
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
        FOLLOW.set(false);
        self.uninstall();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termielle_wm::dotfiles::BindAction;

    #[test]
    fn resizing_keeps_the_shape_when_a_rule_asks() {
        let mut drag = ActiveDrag {
            kind: DragKind::Resize,
            hwnd: HWND::default(),
            start_cursor: POINT { x: 0, y: 0 },
            start_rect: RECT {
                left: 1000,
                top: 1000,
                right: 1800,
                bottom: 1400,
            },
            corner: Corner {
                left: true,
                top: true,
            },
            keep_shape: true,
            by_key: false,
        };
        let to = POINT { x: -200, y: 0 };
        assert_eq!(drag.resized(to), (800, 900, 1000, 500));
        drag.keep_shape = false;
        assert_eq!(drag.resized(to), (800, 1000, 1000, 400));
    }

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
