//! Dedicated `WH_KEYBOARD_LL` hotkey engine (GlazeWM / Komorebi `whkd` architecture).
//!
//! Why this replaces `RegisterHotKey`:
//! - `RegisterHotKey` is first-come, first-served in `win32k`, so Windows Explorer
//!   (`Win+1..9`, `Win+E`, `Win+D`, `Win+R`, `Win+K`, `Win+Space`) and Xbox Game Bar
//!   (`Win+Alt+G/R/B/K`) reject or intercept WM chords.
//! - `WH_KEYBOARD_LL` runs *before* Explorer, Game Bar, DWM shell hotkeys, or the
//!   foreground app ever see the keystroke. Returning `LRESULT(1)` swallows the
//!   matched chord completely.
//! - Runs on its own dedicated, zero-blocking message thread so layout/DWM work on
//!   the WM thread can never trip Windows' `LowLevelHooksTimeout` (~300ms).
//! - Injects the standard unassigned dummy mask key (`VK = 0xE8`, identical to
//!   AutoHotkey `#MenuMaskKey` / PowerToys / GlazeWM) whenever a `Win` or `Alt`
//!   chord is swallowed, preventing Explorer from opening Start Menu on `Win`
//!   release or apps from focusing their menu bar on `Alt` release.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use termielle_core::WmConfig;
use termielle_wm::dotfiles::Keybind;
use termielle_wm::geometry::Direction;
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VIRTUAL_KEY, VK_BACK, VK_CAPITAL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE,
    VK_F1, VK_HOME, VK_INSERT, VK_LCONTROL, VK_LEFT, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_NEXT,
    VK_NUMLOCK, VK_NUMPAD0, VK_OEM_1, VK_OEM_2, VK_OEM_3, VK_OEM_4, VK_OEM_5, VK_OEM_6, VK_OEM_7,
    VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PERIOD, VK_OEM_PLUS, VK_PRIOR, VK_RCONTROL, VK_RETURN,
    VK_RIGHT, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SNAPSHOT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, KillTimer,
    LLKHF_INJECTED, MSG, PostThreadMessageW, SetTimer, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
    WM_TIMER,
};

use super::super::worker::MessageThread;
use super::{WmCommand, bind_action_to_cmd, dispatch};

const MSG_RELOAD_TABLE: u32 = WM_APP + 81;
const MSG_GO_FIRST: u32 = WM_APP + 82;
/// Remote Desktop installs its own keyboard hook as it goes full screen; ours
/// must be installed after it.
const GO_FIRST_DELAY_MS: u32 = 500;

/// Set by the mouse hook (`mouse.rs`) when a mouse button or scroll happens while
/// `Win` is held, matching Hyprland's `bindin = Super, mouse:*, launcherInterrupt`.
static SUPER_INTERRUPTED_EXTERNALLY: AtomicBool = AtomicBool::new(false);

pub(crate) fn notify_super_interrupted() {
    SUPER_INTERRUPTED_EXTERNALLY.store(true, Ordering::Release);
}
/// Bitmask of held keyboard modifiers.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub(crate) struct ModMask(u8);

impl ModMask {
    pub(crate) const NONE: Self = Self(0);
    pub(crate) const CTRL: Self = Self(1 << 0);
    pub(crate) const ALT: Self = Self(1 << 1);
    pub(crate) const SHIFT: Self = Self(1 << 2);
    pub(crate) const WIN: Self = Self(1 << 3);

    pub(crate) const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub(crate) const fn without_win(self) -> Self {
        Self(self.0 & !Self::WIN.0)
    }

    pub(crate) const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub(crate) const fn needs_menu_mask(self) -> bool {
        self.contains(Self::WIN) || self.contains(Self::ALT)
    }

    pub(crate) fn parse(raw: &str) -> Self {
        let mut mask = Self::NONE;
        for token in raw.split('+') {
            match token.trim().to_ascii_lowercase().as_str() {
                "alt" => mask = mask.union(Self::ALT),
                "win" | "super" | "meta" => mask = mask.union(Self::WIN),
                "ctrl" | "control" => mask = mask.union(Self::CTRL),
                "shift" => mask = mask.union(Self::SHIFT),
                _ => {}
            }
        }
        if mask == Self::NONE { Self::WIN } else { mask }
    }

    /// The modifiers of a bind, which may have none (`bind = , Print, ...`).
    pub(crate) fn of_bind(kb: &Keybind) -> Self {
        if kb.modifiers.trim().is_empty() {
            Self::NONE
        } else {
            Self::parse(&kb.modifiers)
        }
    }
}

/// Unique hotkey chord key: `(modifier_mask, virtual_key_code)`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(crate) struct ChordKey {
    pub(crate) mods: ModMask,
    pub(crate) vk: u32,
}

/// Immutable lookup table built from `WmConfig`.
#[derive(Clone, Debug, Default)]
pub(crate) struct HotkeyTable {
    binds: HashMap<ChordKey, WmCommand>,
    /// Chords that fire again on key auto-repeat (`binde`, Caelestia's `repeating`).
    repeating: HashSet<ChordKey>,
    /// Optional solo `Super` tap action (upstream `bindi = Super, Super_L, global, caelestia:launcher`).
    super_tap: Option<WmCommand>,
}

impl HotkeyTable {
    pub(crate) fn from_config(config: &WmConfig) -> Self {
        let mut binds = HashMap::new();
        let mut repeating = HashSet::new();
        let mut super_tap = None;
        let base = ModMask::parse(&config.modifier);

        if !config.keybinds.is_empty() {
            for kb in &config.keybinds {
                if kb.key.eq_ignore_ascii_case("super_l") || kb.key.eq_ignore_ascii_case("super_r")
                {
                    super_tap = Some(bind_action_to_cmd(&kb.action));
                    continue;
                }
                if let Some(chord) = insert_custom_keybind(kb, &mut binds) {
                    if kb.repeat {
                        repeating.insert(chord);
                    }
                }
            }
            // Guarantee a working launcher bind if dotfiles define neither Super-tap nor a launcher chord.
            if super_tap.is_none()
                && !binds
                    .values()
                    .any(|c| matches!(c, WmCommand::ToggleLauncher))
            {
                binds.insert(
                    ChordKey {
                        mods: base,
                        vk: u32::from(VK_SPACE.0),
                    },
                    WmCommand::ToggleLauncher,
                );
            }
            // Add Overview / Clipboard defaults ONLY when the user's Hyprland binds leave them free.
            binds
                .entry(ChordKey {
                    mods: base,
                    vk: u32::from(VK_TAB.0),
                })
                .or_insert(WmCommand::ToggleOverview);
            binds
                .entry(ChordKey {
                    mods: base.union(ModMask::SHIFT),
                    vk: u32::from(b'V'),
                })
                .or_insert(WmCommand::OpenClipboard);
            return Self {
                binds,
                repeating,
                super_tap,
            };
        }

        let shift = base.union(ModMask::SHIFT);
        let right_vk = if base == ModMask::WIN {
            u32::from(VK_OEM_1.0) // `;` avoids Windows kernel `Win+L` lock screen
        } else {
            u32::from(b'L')
        };
        let defaults: &[(ModMask, u32, WmCommand)] = &[
            (base, u32::from(b'H'), WmCommand::Focus(Direction::Left)),
            (base, u32::from(b'J'), WmCommand::Focus(Direction::Down)),
            (base, u32::from(b'K'), WmCommand::Focus(Direction::Up)),
            (base, right_vk, WmCommand::Focus(Direction::Right)),
            (
                base,
                u32::from(VK_LEFT.0),
                WmCommand::Focus(Direction::Left),
            ),
            (
                base,
                u32::from(VK_DOWN.0),
                WmCommand::Focus(Direction::Down),
            ),
            (base, u32::from(VK_UP.0), WmCommand::Focus(Direction::Up)),
            (
                base,
                u32::from(VK_RIGHT.0),
                WmCommand::Focus(Direction::Right),
            ),
            (shift, u32::from(b'H'), WmCommand::Swap(Direction::Left)),
            (shift, u32::from(b'J'), WmCommand::Swap(Direction::Down)),
            (shift, u32::from(b'K'), WmCommand::Swap(Direction::Up)),
            (shift, right_vk, WmCommand::Swap(Direction::Right)),
            (
                shift,
                u32::from(VK_LEFT.0),
                WmCommand::Swap(Direction::Left),
            ),
            (
                shift,
                u32::from(VK_DOWN.0),
                WmCommand::Swap(Direction::Down),
            ),
            (shift, u32::from(VK_UP.0), WmCommand::Swap(Direction::Up)),
            (
                shift,
                u32::from(VK_RIGHT.0),
                WmCommand::Swap(Direction::Right),
            ),
            (base, u32::from(b'D'), WmCommand::ToggleDashboard),
            (base, u32::from(b'N'), WmCommand::ToggleSidebar),
            (base, u32::from(b'F'), WmCommand::ToggleMonocle),
            (shift, u32::from(VK_SPACE.0), WmCommand::ToggleFloat),
            (base, u32::from(b'M'), WmCommand::ToggleMonocle),
            (base, u32::from(b'V'), WmCommand::ToggleSplit),
            (base, u32::from(b'B'), WmCommand::CycleLayout),
            (base, u32::from(b'Q'), WmCommand::CloseFocused),
            (base, u32::from(VK_RETURN.0), WmCommand::LaunchTerminal),
            (base, u32::from(VK_OEM_MINUS.0), WmCommand::Resize(-0.05)),
            (base, u32::from(VK_OEM_PLUS.0), WmCommand::Resize(0.05)),
            (shift, u32::from(b'R'), WmCommand::Retile),
            (base, u32::from(VK_SPACE.0), WmCommand::ToggleLauncher),
            (base, u32::from(VK_TAB.0), WmCommand::ToggleOverview),
            (shift, u32::from(b'V'), WmCommand::OpenClipboard),
        ];
        for (mods, vk, cmd) in defaults {
            binds.insert(
                ChordKey {
                    mods: *mods,
                    vk: *vk,
                },
                cmd.clone(),
            );
        }
        for ws in 1..=10u8 {
            let vk = if ws == 10 {
                u32::from(b'0')
            } else {
                u32::from(b'0' + ws)
            };
            binds.insert(ChordKey { mods: base, vk }, WmCommand::SwitchWorkspace(ws));
            binds.insert(
                ChordKey { mods: shift, vk },
                WmCommand::MoveToWorkspace {
                    target: ws,
                    follow: false,
                },
            );
        }

        Self {
            binds,
            repeating,
            super_tap: Some(WmCommand::ToggleLauncher),
        }
    }

    pub(crate) fn get(&self, mods: ModMask, vk: u32) -> Option<&WmCommand> {
        self.binds.get(&ChordKey { mods, vk })
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.binds.len()
    }

    pub(crate) fn has_win_binds(&self) -> bool {
        self.binds.keys().any(|k| k.mods.contains(ModMask::WIN))
    }
}

fn insert_custom_keybind(kb: &Keybind, out: &mut HashMap<ChordKey, WmCommand>) -> Option<ChordKey> {
    let vk = parse_hypr_vk(&kb.key)?;
    let chord = ChordKey {
        mods: ModMask::of_bind(kb),
        vk,
    };
    // The importer keeps two binds on one chord only when both should run.
    let mut cmd = bind_action_to_cmd(&kb.action);
    if let Some(first) = out.remove(&chord) {
        cmd = WmCommand::Sequence(vec![first, cmd]);
    }
    out.insert(chord, cmd);
    Some(chord)
}

pub(crate) fn parse_hypr_vk(key: &str) -> Option<u32> {
    let trimmed = key.trim();
    if trimmed.len() == 1 {
        let ch = trimmed.chars().next()?.to_ascii_uppercase();
        if ch.is_ascii_alphanumeric() {
            return Some(u32::from(ch as u8));
        }
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "return" | "enter" | "kp_enter" => Some(u32::from(VK_RETURN.0)),
        "space" => Some(u32::from(VK_SPACE.0)),
        "tab" => Some(u32::from(VK_TAB.0)),
        "escape" | "esc" => Some(u32::from(VK_ESCAPE.0)),
        "backspace" => Some(u32::from(VK_BACK.0)),
        "delete" => Some(u32::from(VK_DELETE.0)),
        "left" => Some(u32::from(VK_LEFT.0)),
        "right" => Some(u32::from(VK_RIGHT.0)),
        "up" => Some(u32::from(VK_UP.0)),
        "down" => Some(u32::from(VK_DOWN.0)),
        "page_up" | "prior" => Some(u32::from(VK_PRIOR.0)),
        "page_down" | "next" => Some(u32::from(VK_NEXT.0)),
        "minus" | "-" => Some(u32::from(VK_OEM_MINUS.0)),
        "equal" | "plus" | "=" | "+" => Some(u32::from(VK_OEM_PLUS.0)),
        "semicolon" | ";" => Some(u32::from(VK_OEM_1.0)),
        "comma" | "," => Some(u32::from(VK_OEM_COMMA.0)),
        "period" | "." => Some(u32::from(VK_OEM_PERIOD.0)),
        "slash" | "/" => Some(u32::from(VK_OEM_2.0)),
        "grave" | "`" => Some(u32::from(VK_OEM_3.0)),
        "bracketleft" | "[" => Some(u32::from(VK_OEM_4.0)),
        "backslash" | "\\" => Some(u32::from(VK_OEM_5.0)),
        "bracketright" | "]" => Some(u32::from(VK_OEM_6.0)),
        "apostrophe" | "'" => Some(u32::from(VK_OEM_7.0)),
        "home" => Some(u32::from(VK_HOME.0)),
        "end" => Some(u32::from(VK_END.0)),
        "insert" => Some(u32::from(VK_INSERT.0)),
        "print" => Some(u32::from(VK_SNAPSHOT.0)),
        other => {
            if let Some(&[digit @ b'0'..=b'9']) = other.strip_prefix("kp_").map(str::as_bytes) {
                return Some(u32::from(VK_NUMPAD0.0) + u32::from(digit - b'0'));
            }
            if let Some(num) = other.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
                if (1..=12).contains(&num) {
                    return Some(u32::from(VK_F1.0) + (num - 1));
                }
            }
            None
        }
    }
}

/// Decision returned by the pure-Rust hook state machine.
#[derive(Clone, Debug)]
enum HookDecision {
    /// Pass event untouched to `CallNextHookEx`.
    PassThrough,
    /// Swallow event (`return LRESULT(1)`) without firing a new command (repeat or matched key-up).
    SwallowOnly,
    /// Swallow event, optionally inject the dummy menu/Start mask key, and dispatch `cmd`.
    Fire { cmd: WmCommand, mask_menu: bool },
    /// Inject menu mask + dispatch `cmd`, then pass the key-up through so modifier state stays balanced
    /// (used for solo `Super` tap `bindi = Super, Super_L, global, caelestia:launcher`).
    FirePassThrough { cmd: WmCommand, mask_menu: bool },
}

/// Pure, unit-testable hotkey matcher state machine living inside the hook thread.
#[derive(Default)]
struct HookMatcher {
    table: HotkeyTable,
    /// Virtual keys whose `KEYDOWN` we swallowed so we suppress auto-repeat and swallow `KEYUP`.
    swallowed_vks: HashSet<u32>,
    /// The key that holds a mouse drag; letting go of it ends the drag.
    drag_vk: Option<u32>,
    super_tap_armed: bool,
    super_tap_interrupted: bool,
    /// True when Windows refused `SendInput` at Win-down (e.g. a game blocks
    /// synthetic keys), so we hid the Win press from Windows entirely.
    win_hidden: bool,
    win_hidden_at: u32,
}

impl HookMatcher {
    fn set_table(&mut self, table: HotkeyTable) {
        self.table = table;
        self.swallowed_vks.clear();
        self.super_tap_armed = false;
        self.super_tap_interrupted = false;
        self.win_hidden = false;
        self.win_hidden_at = 0;
    }

    /// Reconciles cached modifier/Win state against Windows' live key state so
    /// releases lost behind `Win+L` or UAC never leave shortcuts stuck.
    fn reconcile(&mut self, vk: u32, live_mods: ModMask, now_ms: u32) {
        if self.win_hidden && !is_win_vk(vk) && now_ms.wrapping_sub(self.win_hidden_at) >= 5_000 {
            self.win_hidden = false;
            self.super_tap_armed = false;
        } else if !self.win_hidden
            && self.super_tap_armed
            && !is_win_vk(vk)
            && !live_mods.contains(ModMask::WIN)
        {
            self.super_tap_armed = false;
        }
    }

    fn on_key_event(
        &mut self,
        is_down: bool,
        vk: u32,
        held_mods: ModMask,
        now_ms: u32,
        deaf: bool,
    ) -> HookDecision {
        // Handle solo Super (`Win`) tap detection (`bindi = Super, Super_L, global, caelestia:launcher`).
        if is_win_vk(vk) {
            if is_down {
                if self.win_hidden {
                    self.win_hidden_at = now_ms;
                    return HookDecision::SwallowOnly;
                }
                if !self.super_tap_armed
                    && self.table.super_tap.is_some()
                    && held_mods.without_win() == ModMask::NONE
                {
                    SUPER_INTERRUPTED_EXTERNALLY.store(false, Ordering::Release);
                    self.super_tap_armed = true;
                    self.super_tap_interrupted = false;
                }
                if deaf && (self.table.super_tap.is_some() || self.table.has_win_binds()) {
                    self.win_hidden = true;
                    self.win_hidden_at = now_ms;
                    return HookDecision::SwallowOnly;
                }
                return HookDecision::PassThrough;
            }
            let was_hidden = std::mem::take(&mut self.win_hidden);
            if self.super_tap_armed {
                self.super_tap_armed = false;
                let ext = SUPER_INTERRUPTED_EXTERNALLY.swap(false, Ordering::AcqRel);
                if !self.super_tap_interrupted && !ext {
                    if let Some(cmd) = self.table.super_tap.clone() {
                        return if was_hidden {
                            HookDecision::Fire {
                                cmd,
                                mask_menu: false,
                            }
                        } else {
                            HookDecision::FirePassThrough {
                                cmd,
                                mask_menu: true,
                            }
                        };
                    }
                }
            }
            return if was_hidden {
                HookDecision::SwallowOnly
            } else {
                HookDecision::PassThrough
            };
        }

        // Any other key press while Super is held cancels the solo Super tap (`launcherInterrupt`).
        if is_down && self.super_tap_armed {
            self.super_tap_interrupted = true;
        }
        if self.win_hidden {
            self.win_hidden_at = now_ms;
        }

        if is_modifier_vk(vk) {
            return HookDecision::PassThrough;
        }
        if !is_down {
            if self.swallowed_vks.remove(&vk) {
                if self.drag_vk == Some(vk) {
                    self.drag_vk = None;
                    return HookDecision::Fire {
                        cmd: WmCommand::ReleaseDrag,
                        mask_menu: false,
                    };
                }
                return HookDecision::SwallowOnly;
            }
            return HookDecision::PassThrough;
        }

        let effective_mods = if self.win_hidden {
            held_mods.union(ModMask::WIN)
        } else {
            held_mods
        };

        // Key-down event: check whether `(effective_mods, vk)` matches a registered WM chord.
        if let Some(cmd) = self.table.get(effective_mods, vk).cloned() {
            if self.swallowed_vks.contains(&vk)
                && !self.table.repeating.contains(&ChordKey {
                    mods: effective_mods,
                    vk,
                })
            {
                // Suppress key auto-repeat while the chord stays held.
                return HookDecision::SwallowOnly;
            }
            self.swallowed_vks.insert(vk);
            if matches!(cmd, WmCommand::HoldDrag { .. }) {
                self.drag_vk = Some(vk);
            }
            return HookDecision::Fire {
                cmd,
                mask_menu: !self.win_hidden && effective_mods.needs_menu_mask(),
            };
        }

        // If a previous `KEYUP` was missed (e.g. UAC / lock screen), clear any stale
        // swallowed entry so normal typing of that key is never blocked.
        self.swallowed_vks.remove(&vk);
        HookDecision::PassThrough
    }
}

fn is_win_vk(vk: u32) -> bool {
    matches!(VIRTUAL_KEY(vk as u16), VK_LWIN | VK_RWIN)
}

fn is_modifier_vk(vk: u32) -> bool {
    let vk16 = vk as u16;
    matches!(
        VIRTUAL_KEY(vk16),
        VK_LCONTROL | VK_RCONTROL | VK_LMENU | VK_RMENU | VK_LSHIFT | VK_RSHIFT | VK_LWIN | VK_RWIN
    )
}

pub(super) fn live_modifier_mask() -> ModMask {
    let down = |vk: VIRTUAL_KEY| -> bool {
        (unsafe { GetAsyncKeyState(i32::from(vk.0)) } as u16 & 0x8000) != 0
    };
    let mut mask = ModMask::NONE;
    if down(VK_LCONTROL) || down(VK_RCONTROL) {
        mask = mask.union(ModMask::CTRL);
    }
    if down(VK_LMENU) || down(VK_RMENU) {
        mask = mask.union(ModMask::ALT);
    }
    if down(VK_LSHIFT) || down(VK_RSHIFT) {
        mask = mask.union(ModMask::SHIFT);
    }
    if down(VK_LWIN) || down(VK_RWIN) {
        mask = mask.union(ModMask::WIN);
    }
    mask
}

/// Injects an unassigned dummy key (`0xE8` down + up) while `Win` or `Alt` is held.
///
/// Explorer sees a non-Win key inside the `Win` hold and cancels the Start Menu
/// popup on `Win` release; Win32 apps see a non-Alt key inside the `Alt` hold and
/// cancel Menu Bar focus on `Alt` release. Because `SendInput` sets `LLKHF_INJECTED`,
/// our own hook ignores these events immediately (zero recursion).
pub(crate) fn inject_menu_mask_key() {
    let _ = super::super::layered::tap_dummy_key();
}

thread_local! {
    static MATCHER: RefCell<HookMatcher> = RefCell::new(HookMatcher::default());
}

unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code != HC_ACTION as i32 {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
    // Never intercept synthetic/injected events (including our own menu-mask key or IMEs).
    if info.dwExtraInfo == super::super::layered::DUMMY_KEY_EXTRA_INFO
        || (info.flags.0 & LLKHF_INJECTED.0) != 0
    {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let msg = wparam.0 as u32;
    let is_down = match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN => true,
        WM_KEYUP | WM_SYSKEYUP => false,
        _ => return unsafe { CallNextHookEx(None, code, wparam, lparam) },
    };

    let vk = info.vkCode;
    if !is_down && (vk == u32::from(VK_CAPITAL.0) || vk == u32::from(VK_NUMLOCK.0)) {
        crate::runtime::caelestia::poke_status();
    }
    let held_mods = live_modifier_mask();

    let decision = MATCHER.with(|cell| {
        let mut matcher = cell.borrow_mut();
        matcher.reconcile(vk, held_mods, info.time);
        let deaf = is_down
            && is_win_vk(vk)
            && !matcher.win_hidden
            && !super::super::layered::tap_dummy_key();
        matcher.on_key_event(is_down, vk, held_mods, info.time, deaf)
    });
    match decision {
        HookDecision::PassThrough => unsafe { CallNextHookEx(None, code, wparam, lparam) },
        HookDecision::SwallowOnly => LRESULT(1),
        HookDecision::Fire { cmd, mask_menu } => {
            if mask_menu {
                inject_menu_mask_key();
            }
            let _ = dispatch(cmd);
            LRESULT(1)
        }
        HookDecision::FirePassThrough { cmd, mask_menu } => {
            if mask_menu {
                inject_menu_mask_key();
            }
            let _ = dispatch(cmd);
            unsafe { CallNextHookEx(None, code, wparam, lparam) }
        }
    }
}

/// RAII handle owning the dedicated `WH_KEYBOARD_LL` thread.
pub(crate) struct HotkeyHook {
    thread: Option<MessageThread>,
    thread_id: u32,
    pending_table: Arc<Mutex<Option<HotkeyTable>>>,
}

impl HotkeyHook {
    pub(crate) fn spawn(config: &WmConfig) -> Self {
        let initial = HotkeyTable::from_config(config);
        let pending_table = Arc::new(Mutex::new(Some(initial)));
        let pending_for_thread = Arc::clone(&pending_table);
        let tid_slot = Arc::new(Mutex::new(0u32));
        let tid_for_thread = Arc::clone(&tid_slot);

        let thread = MessageThread::spawn("termielle-hotkeys", move || {
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
            }
            let tid = unsafe { GetCurrentThreadId() };
            if let Ok(mut g) = tid_for_thread.lock() {
                *g = tid;
            }
            if let Ok(mut g) = pending_for_thread.lock() {
                if let Some(table) = g.take() {
                    MATCHER.with(|cell| cell.borrow_mut().set_table(table));
                }
            }

            let install = || {
                unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), None, 0) }.ok()
            };
            let mut hook = install();

            Ok(Box::new(move || {
                let mut msg = MSG::default();
                let mut go_first = 0;
                while unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.as_bool() {
                    if msg.message == MSG_RELOAD_TABLE {
                        if let Ok(mut g) = pending_for_thread.lock() {
                            if let Some(table) = g.take() {
                                MATCHER.with(|cell| cell.borrow_mut().set_table(table));
                            }
                        }
                        continue;
                    }
                    if msg.message == MSG_GO_FIRST {
                        unsafe {
                            if go_first != 0 {
                                let _ = KillTimer(None, go_first);
                            }
                            go_first = SetTimer(None, 0, GO_FIRST_DELAY_MS, None);
                        }
                        continue;
                    }
                    if msg.message == WM_TIMER && go_first != 0 && msg.wParam.0 == go_first {
                        unsafe {
                            let _ = KillTimer(None, go_first);
                        }
                        go_first = 0;
                        // Windows calls the newest hook first.
                        if let Some(new) = install()
                            && let Some(old) = hook.replace(new)
                        {
                            unsafe {
                                let _ = UnhookWindowsHookEx(old);
                            }
                        }
                        continue;
                    }
                    unsafe {
                        let _ = TranslateMessage(&raw const msg);
                        let _ = DispatchMessageW(&raw const msg);
                    }
                }
                if let Some(h) = hook {
                    unsafe {
                        let _ = UnhookWindowsHookEx(h);
                    }
                }
                MATCHER.with(|cell| cell.borrow_mut().set_table(HotkeyTable::default()));
            }))
        })
        .ok();

        let thread_id = tid_slot.lock().map(|g| *g).unwrap_or(0);
        Self {
            thread,
            thread_id,
            pending_table,
        }
    }

    /// Puts our hook before those that apps installed since, so a full-screen
    /// Remote Desktop can't take the shell's shortcuts.
    pub(crate) fn go_first(&self) {
        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, MSG_GO_FIRST, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub(crate) fn reconfigure(&self, config: &WmConfig) {
        let next = HotkeyTable::from_config(config);
        if let Ok(mut g) = self.pending_table.lock() {
            *g = Some(next);
        }
        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, MSG_RELOAD_TABLE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

impl Drop for HotkeyHook {
    fn drop(&mut self) {
        // Dropping `MessageThread` posts `WM_QUIT` and joins cleanly so the hook is unhooked.
        let _ = self.thread.take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_table_binds_single_win_vim_homerow_and_leaves_alt_free_for_herdr() {
        let cfg = WmConfig::default();
        let table = HotkeyTable::from_config(&cfg);
        assert!(table.len() >= 35);

        assert!(matches!(
            table.get(ModMask::WIN, u32::from(b'1')),
            Some(WmCommand::SwitchWorkspace(1))
        ));
        assert!(matches!(
            table.get(ModMask::WIN, u32::from(VK_SPACE.0)),
            Some(WmCommand::ToggleLauncher)
        ));
        assert!(matches!(
            table.get(ModMask::WIN, u32::from(VK_OEM_1.0)),
            Some(WmCommand::Focus(Direction::Right))
        ));
        assert!(matches!(
            table.get(ModMask::WIN.union(ModMask::SHIFT), u32::from(b'H')),
            Some(WmCommand::Swap(Direction::Left))
        ));

        // Plain `Alt+*` must remain 100% untouched for `herdr`!
        assert!(table.get(ModMask::ALT, u32::from(b'1')).is_none());
        assert!(table.get(ModMask::ALT, u32::from(b'H')).is_none());
        assert!(table.get(ModMask::ALT, u32::from(b'Q')).is_none());
        assert!(table.get(ModMask::ALT, u32::from(VK_SPACE.0)).is_none());
    }

    #[test]
    fn repeating_binds_fire_again_on_auto_repeat() {
        let bind = |key: &str, repeat| Keybind {
            modifiers: "Win".into(),
            key: key.into(),
            action: termielle_wm::dotfiles::BindAction::WorkspaceRelative(1),
            repeat,
        };
        let config = WmConfig {
            keybinds: vec![bind("Right", true), bind("Left", false)],
            ..WmConfig::default()
        };
        let mut matcher = HookMatcher::default();
        matcher.set_table(HotkeyTable::from_config(&config));
        let right = u32::from(VK_RIGHT.0);
        for _ in 0..3 {
            assert!(matches!(
                matcher.on_key_event(true, right, ModMask::WIN, 0, false),
                HookDecision::Fire { .. }
            ));
        }
        assert!(matches!(
            matcher.on_key_event(false, right, ModMask::NONE, 0, false),
            HookDecision::SwallowOnly
        ));
        let left = u32::from(VK_LEFT.0);
        assert!(matches!(
            matcher.on_key_event(true, left, ModMask::WIN, 0, false),
            HookDecision::Fire { .. }
        ));
        assert!(matches!(
            matcher.on_key_event(true, left, ModMask::WIN, 0, false),
            HookDecision::SwallowOnly
        ));
    }

    #[test]
    fn matcher_swallows_chord_suppresses_repeat_masks_win_and_eats_keyup() {
        let mut matcher = HookMatcher::default();
        matcher.set_table(HotkeyTable::from_config(&WmConfig::default()));

        // 1. Initial keydown fires command + requests menu/Start mask key.
        let first = matcher.on_key_event(true, u32::from(b'1'), ModMask::WIN, 0, false);
        assert!(matches!(
            first,
            HookDecision::Fire {
                cmd: WmCommand::SwitchWorkspace(1),
                mask_menu: true
            }
        ));

        // 2. Auto-repeat while still held is swallowed without re-firing.
        let repeat = matcher.on_key_event(true, u32::from(b'1'), ModMask::WIN, 0, false);
        assert!(matches!(repeat, HookDecision::SwallowOnly));

        // 3. Matching key-up is swallowed cleanly.
        let up = matcher.on_key_event(false, u32::from(b'1'), ModMask::NONE, 0, false);
        assert!(matches!(up, HookDecision::SwallowOnly));

        // 4. Subsequent normal keypress passes straight through.
        let normal = matcher.on_key_event(true, u32::from(b'1'), ModMask::NONE, 0, false);
        assert!(matches!(normal, HookDecision::PassThrough));
    }

    #[test]
    fn a_held_drag_ends_when_its_key_goes_up() {
        let mut table = HotkeyTable::default();
        let vk = u32::from(b'Z');
        let mods = ModMask::WIN;
        let hold = WmCommand::HoldDrag { resize: false };
        table.binds.insert(ChordKey { mods, vk }, hold);
        let mut matcher = HookMatcher::default();
        matcher.set_table(table);
        let mut press = |down, mods| matcher.on_key_event(down, vk, mods, 0, false);
        assert!(matches!(
            press(true, mods),
            HookDecision::Fire {
                cmd: WmCommand::HoldDrag { .. },
                ..
            }
        ));
        assert!(matches!(press(true, mods), HookDecision::SwallowOnly));
        // Super may go up first.
        assert!(matches!(
            press(false, ModMask::NONE),
            HookDecision::Fire {
                cmd: WmCommand::ReleaseDrag,
                ..
            }
        ));
        assert!(matches!(press(false, mods), HookDecision::PassThrough));
    }

    #[test]
    fn matcher_recovers_cleanly_if_keyup_was_missed_during_uac() {
        let mut matcher = HookMatcher::default();
        matcher.set_table(HotkeyTable::from_config(&WmConfig::default()));

        let _ = matcher.on_key_event(true, u32::from(b'2'), ModMask::WIN, 0, false);
        // Simulate missed KEYUP (e.g. UAC secure desktop), then normal typing of '2':
        let normal_down = matcher.on_key_event(true, u32::from(b'2'), ModMask::NONE, 0, false);
        assert!(matches!(normal_down, HookDecision::PassThrough));
        let normal_up = matcher.on_key_event(false, u32::from(b'2'), ModMask::NONE, 0, false);
        assert!(matches!(normal_up, HookDecision::PassThrough));
    }

    #[test]
    fn supports_pure_win_super_chords_including_explorer_claimed_keys() {
        let cfg = WmConfig {
            modifier: "Win".into(),
            ..WmConfig::default()
        };
        let table = HotkeyTable::from_config(&cfg);
        assert!(matches!(
            table.get(ModMask::WIN, u32::from(b'1')),
            Some(WmCommand::SwitchWorkspace(1))
        ));
        assert!(matches!(
            table.get(ModMask::WIN, u32::from(b'0')),
            Some(WmCommand::SwitchWorkspace(10))
        ));
        assert!(matches!(
            table.get(ModMask::WIN, u32::from(VK_SPACE.0)),
            Some(WmCommand::ToggleLauncher)
        ));
    }

    #[test]
    fn solo_super_tap_toggles_launcher_and_cancels_on_chord_or_mouse_interrupt() {
        let mut matcher = HookMatcher::default();
        matcher.set_table(HotkeyTable::from_config(&WmConfig::default()));

        // 1. Clean solo Win down -> Win up opens Launcher with Start-menu mask.
        assert!(matches!(
            matcher.on_key_event(true, u32::from(VK_LWIN.0), ModMask::NONE, 0, false),
            HookDecision::PassThrough
        ));
        assert!(matches!(
            matcher.on_key_event(false, u32::from(VK_LWIN.0), ModMask::NONE, 0, false),
            HookDecision::FirePassThrough {
                cmd: WmCommand::ToggleLauncher,
                mask_menu: true
            }
        ));

        // 2. Win down -> '1' chord -> Win up switches workspace and does NOT toggle Launcher.
        let _ = matcher.on_key_event(true, u32::from(VK_LWIN.0), ModMask::NONE, 0, false);
        assert!(matches!(
            matcher.on_key_event(true, u32::from(b'1'), ModMask::WIN, 0, false),
            HookDecision::Fire {
                cmd: WmCommand::SwitchWorkspace(1),
                ..
            }
        ));
        let _ = matcher.on_key_event(false, u32::from(b'1'), ModMask::NONE, 0, false);
        assert!(matches!(
            matcher.on_key_event(false, u32::from(VK_LWIN.0), ModMask::NONE, 0, false),
            HookDecision::PassThrough
        ));

        // 3. Win down -> mouse interrupt -> Win up does NOT toggle Launcher.
        let _ = matcher.on_key_event(true, u32::from(VK_LWIN.0), ModMask::NONE, 0, false);
        notify_super_interrupted();
        assert!(matches!(
            matcher.on_key_event(false, u32::from(VK_LWIN.0), ModMask::NONE, 0, false),
            HookDecision::PassThrough
        ));
    }

    #[test]
    fn deaf_mode_swallows_win_and_fires_super_tap_and_chords() {
        let mut matcher = HookMatcher::default();
        matcher.set_table(HotkeyTable::from_config(&WmConfig::default()));

        // Solo Win tap while SendInput is blocked: both down and up are swallowed.
        assert!(matches!(
            matcher.on_key_event(true, u32::from(VK_LWIN.0), ModMask::NONE, 100, true),
            HookDecision::SwallowOnly
        ));
        assert!(matches!(
            matcher.on_key_event(false, u32::from(VK_LWIN.0), ModMask::NONE, 150, false),
            HookDecision::Fire {
                cmd: WmCommand::ToggleLauncher,
                mask_menu: false
            }
        ));

        // Win + '1' chord while Win is hidden: chord matches even though live Win is false.
        assert!(matches!(
            matcher.on_key_event(true, u32::from(VK_LWIN.0), ModMask::NONE, 200, true),
            HookDecision::SwallowOnly
        ));
        assert!(matches!(
            matcher.on_key_event(true, u32::from(b'1'), ModMask::NONE, 250, false),
            HookDecision::Fire {
                cmd: WmCommand::SwitchWorkspace(1),
                mask_menu: false
            }
        ));
        assert!(matches!(
            matcher.on_key_event(false, u32::from(b'1'), ModMask::NONE, 280, false),
            HookDecision::SwallowOnly
        ));
        assert!(matches!(
            matcher.on_key_event(false, u32::from(VK_LWIN.0), ModMask::NONE, 300, false),
            HookDecision::SwallowOnly
        ));

        // 5s staleness timeout drops a stuck hidden Win state.
        assert!(matches!(
            matcher.on_key_event(true, u32::from(VK_LWIN.0), ModMask::NONE, 1_000, true),
            HookDecision::SwallowOnly
        ));
        matcher.reconcile(u32::from(b'A'), ModMask::NONE, 6_001);
        assert!(!matcher.win_hidden);
        assert!(!matcher.super_tap_armed);
    }

    #[test]
    fn reconcile_clears_stale_super_tap_after_lock_screen() {
        let mut matcher = HookMatcher::default();
        matcher.set_table(HotkeyTable::from_config(&WmConfig::default()));

        let _ = matcher.on_key_event(true, u32::from(VK_LWIN.0), ModMask::NONE, 0, false);
        assert!(matcher.super_tap_armed);
        matcher.reconcile(u32::from(b'A'), ModMask::NONE, 50);
        assert!(!matcher.super_tap_armed);
        assert!(matches!(
            matcher.on_key_event(false, u32::from(VK_LWIN.0), ModMask::NONE, 60, false),
            HookDecision::PassThrough
        ));
    }

    #[test]
    fn overview_and_clipboard_defaults_respect_user_hyprland_binds() {
        let cfg = WmConfig::default();
        let table = HotkeyTable::from_config(&cfg);
        assert!(matches!(
            table.get(ModMask::WIN, u32::from(VK_TAB.0)),
            Some(WmCommand::ToggleOverview)
        ));
        assert!(matches!(
            table.get(ModMask::WIN.union(ModMask::SHIFT), u32::from(b'V')),
            Some(WmCommand::OpenClipboard)
        ));
        // Super+V remains ToggleSplit.
        assert!(matches!(
            table.get(ModMask::WIN, u32::from(b'V')),
            Some(WmCommand::ToggleSplit)
        ));

        let custom = WmConfig {
            keybinds: vec![Keybind {
                modifiers: "Win".into(),
                key: "Tab".into(),
                action: termielle_wm::dotfiles::BindAction::CycleWindow(1),
                repeat: false,
            }],
            ..WmConfig::default()
        };
        let custom_table = HotkeyTable::from_config(&custom);
        assert!(
            matches!(
                custom_table.get(ModMask::WIN, u32::from(VK_TAB.0)),
                Some(WmCommand::CycleWindow(1))
            ),
            "user Hyprland Super+Tab bind must take precedence"
        );
        assert!(matches!(
            custom_table.get(ModMask::WIN.union(ModMask::SHIFT), u32::from(b'V')),
            Some(WmCommand::OpenClipboard)
        ));
    }
}
