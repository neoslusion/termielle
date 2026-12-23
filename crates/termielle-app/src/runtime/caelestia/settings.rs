//! Settings drawer (`TermielleCaelestiaSettings`), after Caelestia's settings
//! app: every `shell.json` option this shell follows, in tabs. Each click
//! writes the value into `shell.json` and keeps every other key, so the file
//! stays Caelestia's; the dotfile watcher then reloads it like a hand edit.
//! Opened with `--ctl toggle-settings`.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use serde_json::Value;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, IDC_HAND, LoadCursorW, MA_NOACTIVATE, PostThreadMessageW, SetCursor, WM_APP,
    WM_KEYDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_SETCURSOR,
};
use windows::core::{PCWSTR, w};

use crate::animation::FrameBuffer;
use crate::theme::wallpaper::CaelestiaScheme;

use super::drawer::Drawer;
use super::ui;

const SETTINGS_CLASS: PCWSTR = w!("TermielleCaelestiaSettings");
const WM_MOUSELEAVE: u32 = 0x02A3;
pub(crate) const MSG_SETTINGS_INPUT: u32 = WM_APP + 57;

const W_DP: u32 = 380;
const PAD: i32 = 16;
const HEADER_H: i32 = 26;
const ROW_H: i32 = 34;
const TAB_H: i32 = 28;
const BUTTON_H: u32 = 30;
const SLIDE_DP: f32 = 20.0;

/// Where a setting lives in `shell.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Key {
    /// A plain value at this JSON pointer.
    Pointer(&'static str),
    /// The `enabled` flag of this id's entry in `bar.statusIcons`.
    StatusIcon(&'static str),
}

/// One `shell.json` option: its tab, label, where it lives, the values a
/// click cycles through, and the value Caelestia uses when it is missing.
struct Setting {
    tab: usize,
    label: &'static str,
    key: Key,
    choices: fn() -> Vec<Value>,
    default: fn() -> Value,
}

fn on_off() -> Vec<Value> {
    vec![Value::Bool(false), Value::Bool(true)]
}

const TABS: [&str; 4] = ["General", "Bar", "Desktop", "Panels"];

/// Caelestia's bar status icons, in its order, used when `shell.json` has
/// no `bar.statusIcons` list yet.
const STATUS_ICONS: [&str; 7] = [
    "lockStatus",
    "audio",
    "microphone",
    "kbLayout",
    "network",
    "bluetooth",
    "battery",
];

macro_rules! setting {
    ($tab:expr, $label:expr, $ptr:expr, on_off, $default:expr) => {
        Setting { tab: $tab, label: $label, key: Key::Pointer($ptr), choices: on_off, default: || Value::Bool($default) }
    };
    ($tab:expr, $label:expr, $ptr:expr, [$($c:expr),+], $default:expr) => {
        Setting { tab: $tab, label: $label, key: Key::Pointer($ptr), choices: || vec![$(Value::from($c)),+], default: || Value::from($default) }
    };
}

fn icon(label: &'static str, id: &'static str) -> Setting {
    Setting {
        tab: 1,
        label,
        key: Key::StatusIcon(id),
        choices: on_off,
        default: || Value::Bool(true),
    }
}

fn settings() -> Vec<Setting> {
    vec![
        setting!(
            0,
            "Show over fullscreen",
            "/general/showOverFullscreen",
            on_off,
            false
        ),
        // The shell only follows a short scale (minimal animations).
        setting!(
            0,
            "Animation length",
            "/appearance/anim/durations/scale",
            [0.5, 1.0],
            1.0
        ),
        setting!(
            0,
            "Frame thickness",
            "/border/thickness",
            [0, 5, 10, 15, 20],
            10
        ),
        setting!(0, "Frame rounding", "/border/rounding", [0, 10, 25, 40], 25),
        setting!(
            0,
            "Transparency",
            "/appearance/transparency/enabled",
            on_off,
            false
        ),
        setting!(
            1,
            "Workspaces shown",
            "/bar/workspaces/shown",
            [5, 7, 10],
            5
        ),
        setting!(
            1,
            "Window icons",
            "/bar/workspaces/showWindows",
            on_off,
            true
        ),
        setting!(
            1,
            "Wheel: workspaces",
            "/bar/scrollActions/workspaces",
            on_off,
            true
        ),
        setting!(
            1,
            "Wheel: volume",
            "/bar/scrollActions/volume",
            on_off,
            true
        ),
        setting!(
            1,
            "Wheel: brightness",
            "/bar/scrollActions/brightness",
            on_off,
            true
        ),
        icon("Icon: Caps/Num Lock", "lockStatus"),
        icon("Icon: audio", "audio"),
        icon("Icon: network", "network"),
        icon("Icon: battery", "battery"),
        setting!(
            2,
            "Desktop clock",
            "/background/desktopClock/enabled",
            on_off,
            false
        ),
        setting!(
            2,
            "Clock position",
            "/background/desktopClock/position",
            [
                "bottom-right",
                "bottom-left",
                "top-right",
                "top-left",
                "middle-center"
            ],
            "bottom-right"
        ),
        setting!(
            2,
            "Clock size",
            "/background/desktopClock/scale",
            [0.75, 1.0, 1.5, 2.0],
            1.0
        ),
        setting!(
            2,
            "Visualiser",
            "/background/visualiser/enabled",
            on_off,
            false
        ),
        setting!(
            2,
            "Visualiser auto hide",
            "/background/visualiser/autoHide",
            on_off,
            true
        ),
        setting!(
            2,
            "Visualiser bars",
            "/services/visualiserBars",
            [30, 45, 60, 90],
            60
        ),
        setting!(
            3,
            "Dashboard on hover",
            "/dashboard/showOnHover",
            on_off,
            true
        ),
        setting!(
            3,
            "Volume pop-up on hover",
            "/osd/showOnHover",
            on_off,
            true
        ),
        setting!(3, "Sidebar on hover", "/sidebar/showOnHover", on_off, false),
        setting!(
            3,
            "Microphone in pop-up",
            "/osd/enableMicrophone",
            on_off,
            false
        ),
        setting!(
            3,
            "Toast: charging",
            "/utilities/toasts/chargingChanged",
            on_off,
            true
        ),
        setting!(
            3,
            "Toast: Do Not Disturb",
            "/utilities/toasts/dndChanged",
            on_off,
            true
        ),
        setting!(
            3,
            "Toast: Caps Lock",
            "/utilities/toasts/capsLockChanged",
            on_off,
            true
        ),
        setting!(
            3,
            "Toast: Num Lock",
            "/utilities/toasts/numLockChanged",
            on_off,
            true
        ),
        setting!(
            3,
            "Toast: audio output",
            "/utilities/toasts/audioOutputChanged",
            on_off,
            true
        ),
        setting!(
            3,
            "Toast: audio input",
            "/utilities/toasts/audioInputChanged",
            on_off,
            true
        ),
        setting!(
            3,
            "Toast: keyboard layout",
            "/utilities/toasts/kbLayoutChanged",
            on_off,
            true
        ),
        setting!(
            3,
            "Toast: VPN",
            "/utilities/toasts/vpnChanged",
            on_off,
            true
        ),
        setting!(
            3,
            "Toast: now playing",
            "/utilities/toasts/nowPlaying",
            on_off,
            false
        ),
        setting!(
            3,
            "Toast: game mode",
            "/utilities/toasts/gameModeChanged",
            on_off,
            true
        ),
    ]
}

pub(super) fn read_json(path: &Path) -> Result<Value, String> {
    match std::fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => Ok(Value::Object(Default::default())),
        Ok(text) => {
            serde_json::from_str(&text).map_err(|e| format!("shell.json is not valid JSON: {e}"))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Object(Default::default())),
        Err(e) => Err(e.to_string()),
    }
}

fn current(root: &Value, s: &Setting) -> Value {
    match s.key {
        Key::Pointer(pointer) => root.pointer(pointer).cloned().unwrap_or_else(s.default),
        Key::StatusIcon(id) => match root.pointer("/bar/statusIcons").and_then(Value::as_array) {
            // A list without the id leaves its icon out.
            Some(list) => Value::Bool(list.iter().any(|e| {
                e.get("id").and_then(Value::as_str) == Some(id)
                    && e.get("enabled").and_then(Value::as_bool).unwrap_or(true)
            })),
            None => (s.default)(),
        },
    }
}

/// Writes `value` where `s` lives in `root`.
fn store(root: &mut Value, s: &Setting, value: Value) {
    match s.key {
        Key::Pointer(pointer) => set_pointer(root, pointer, value),
        Key::StatusIcon(id) => {
            if root
                .pointer("/bar/statusIcons")
                .and_then(Value::as_array)
                .is_none()
            {
                let list = STATUS_ICONS
                    .iter()
                    .map(|i| serde_json::json!({ "id": i, "enabled": true }))
                    .collect();
                set_pointer(root, "/bar/statusIcons", Value::Array(list));
            }
            let list = root
                .pointer_mut("/bar/statusIcons")
                .and_then(Value::as_array_mut)
                .expect("just made a list");
            match list
                .iter_mut()
                .find(|e| e.get("id").and_then(Value::as_str) == Some(id))
            {
                Some(entry) => set_pointer(entry, "/enabled", value),
                None => list.push(serde_json::json!({ "id": id, "enabled": value })),
            }
        }
    }
}

fn display(v: &Value) -> String {
    match v {
        Value::Bool(true) => "On".to_owned(),
        Value::Bool(false) => "Off".to_owned(),
        Value::String(s) => s.replace('-', " "),
        Value::Number(n) if n.is_f64() => format!("{}x", n),
        other => other.to_string(),
    }
}

/// The choice after the current value; a value not in the list starts over.
fn next_value(s: &Setting, now: &Value) -> Value {
    let choices = (s.choices)();
    let i = choices
        .iter()
        .position(|c| c == now)
        .map_or(0, |i| (i + 1) % choices.len());
    choices[i].clone()
}

/// Sets `pointer` in `root`, making the objects on the way.
fn set_pointer(root: &mut Value, pointer: &str, value: Value) {
    let mut node = root;
    let keys: Vec<&str> = pointer.trim_start_matches('/').split('/').collect();
    for (i, key) in keys.iter().enumerate() {
        if !node.is_object() {
            *node = Value::Object(Default::default());
        }
        let map = node.as_object_mut().expect("just made an object");
        if i + 1 == keys.len() {
            map.insert((*key).to_owned(), value);
            return;
        }
        node = map
            .entry((*key).to_owned())
            .or_insert_with(|| Value::Object(Default::default()));
    }
}

/// Cycles one setting in the file at `path`, keeping every other key.
/// Writes through a temporary file so a failed write leaves the old file.
fn cycle_setting(path: &Path, s: &Setting) -> Result<(), String> {
    let mut root = read_json(path)?;
    let next = next_value(s, &current(&root, s));
    store(&mut root, s, next);
    let text = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text + "\n").map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum SettingsEvent {
    Hover(i32, i32),
    Leave,
    Click(i32, i32),
    Dismiss,
}

thread_local! {
    static ST_TID: RefCell<u32> = const { RefCell::new(0) };
    static ST_EVENTS: RefCell<Vec<SettingsEvent>> = const { RefCell::new(Vec::new()) };
    static ST_TRACKING: RefCell<bool> = const { RefCell::new(false) };
}

pub(crate) fn set_settings_thread_id(tid: u32) {
    ST_TID.with(|c| *c.borrow_mut() = tid);
}

pub(crate) fn drain_settings_events() -> Vec<SettingsEvent> {
    ST_EVENTS.with(|c| std::mem::take(&mut *c.borrow_mut()))
}

fn push_event(ev: SettingsEvent) {
    ST_EVENTS.with(|c| c.borrow_mut().push(ev));
    ST_TID.with(|c| {
        let tid = *c.borrow();
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, MSG_SETTINGS_INPUT, WPARAM(0), LPARAM(0));
            }
        }
    });
}

fn point(lparam: LPARAM) -> (i32, i32) {
    let v = lparam.0 as usize;
    (
        i32::from(v as u16 as i16),
        i32::from((v >> 16) as u16 as i16),
    )
}

unsafe extern "system" fn settings_wndproc(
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
            push_event(SettingsEvent::Dismiss);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            ST_TRACKING.with(|cell| {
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
            let (x, y) = point(lparam);
            push_event(SettingsEvent::Hover(x, y));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            ST_TRACKING.with(|cell| *cell.borrow_mut() = false);
            push_event(SettingsEvent::Leave);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = point(lparam);
            push_event(SettingsEvent::Click(x, y));
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Target {
    Tab(usize),
    Row(usize),
    OpenFile,
}

#[derive(Clone, Copy, Debug)]
struct Hit {
    target: Target,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

pub(crate) struct SettingsDrawer {
    pub(super) win: Drawer,
    hits: Vec<Hit>,
    hovered: Option<Target>,
    /// The `shell.json` the settings read and write.
    path: Option<PathBuf>,
    /// Why the last write failed, shown until the next one.
    error: Option<String>,
    tab: usize,
    settings: Vec<Setting>,
}

impl SettingsDrawer {
    pub(crate) fn new() -> windows::core::Result<Self> {
        Ok(Self {
            win: Drawer::new(SETTINGS_CLASS, Some(settings_wndproc), (SLIDE_DP, 0.0))?,
            hits: Vec::new(),
            hovered: None,
            path: None,
            error: None,
            tab: 0,
            settings: settings(),
        })
    }

    pub(crate) fn is_open(&self) -> bool {
        self.win.anim.is_open_intent()
    }

    pub(crate) fn is_animating(&self) -> bool {
        self.win.anim.is_animating()
    }

    /// Opens on the `shell.json` at `path`, or closes.
    pub(crate) fn toggle(&mut self, path: Option<PathBuf>) {
        if self.win.anim.is_open_intent() {
            self.win.anim.close();
            self.hovered = None;
        } else {
            self.path = path;
            self.error = None;
            self.win.anim.open();
        }
    }

    pub(crate) fn hide(&mut self) {
        self.win.hide();
        self.hovered = None;
    }

    pub(crate) fn step_anim(&mut self) -> bool {
        self.win.step()
    }

    /// Handles one input event; returns `true` when the drawer must redraw.
    pub(crate) fn handle_event(&mut self, ev: SettingsEvent) -> bool {
        let scale = self.win.scale.max(0.5);
        let to_dp = |v: i32| (v as f32 / scale).round() as i32;
        match ev {
            SettingsEvent::Dismiss => {
                self.hide();
                false
            }
            SettingsEvent::Leave => self.hovered.take().is_some(),
            SettingsEvent::Hover(x, y) => {
                let next = self.hit_at(to_dp(x), to_dp(y));
                let changed = next != self.hovered;
                self.hovered = next;
                changed
            }
            SettingsEvent::Click(x, y) => {
                match (self.hit_at(to_dp(x), to_dp(y)), self.path.clone()) {
                    (Some(Target::Tab(i)), _) => {
                        let changed = self.tab != i;
                        self.tab = i;
                        changed
                    }
                    (Some(Target::Row(i)), Some(path)) => {
                        self.error = cycle_setting(&path, &self.settings[i]).err();
                        true
                    }
                    (Some(Target::OpenFile), Some(path)) => {
                        let _ = std::process::Command::new("explorer.exe")
                            .arg(&path)
                            .spawn();
                        false
                    }
                    _ => false,
                }
            }
        }
    }

    fn hit_at(&self, x: i32, y: i32) -> Option<Target> {
        self.hits
            .iter()
            .find(|h| x >= h.x && y >= h.y && x < h.x + h.w && y < h.y + h.h)
            .map(|h| h.target)
    }

    pub(crate) fn render(
        &mut self,
        monitor: RECT,
        scale: f32,
        edge_dp: u32,
        scheme: CaelestiaScheme,
    ) {
        if !self.win.anim.is_active() {
            return;
        }
        let root = match self.path.as_deref().map(read_json) {
            Some(Ok(root)) => Some(root),
            Some(Err(e)) => {
                self.error.get_or_insert(e);
                None
            }
            None => None,
        };
        let note = match (&self.error, &self.path) {
            (Some(e), _) => Some(e.clone()),
            (None, None) => Some("No shell.json location".to_owned()),
            _ => None,
        };
        let rows = if root.is_some() {
            self.settings.iter().filter(|s| s.tab == self.tab).count() as i32
        } else {
            0
        };
        let h = PAD
            + HEADER_H
            + 10
            + TAB_H
            + 10
            + rows * ROW_H
            + 10
            + BUTTON_H as i32
            + i32::from(note.is_some()) * 24
            + PAD;

        self.win.begin(W_DP, h as u32, scale);
        ui::panel(&mut self.win.frame, W_DP, h as u32, scheme);
        self.hits.clear();
        let inner_w = W_DP - 2 * PAD as u32;

        let mut y = PAD;
        ui::text(
            &mut self.win.frame,
            "Settings",
            (PAD, y, inner_w, HEADER_H as u32),
            ui::TITLE,
            true,
            scheme.primary,
        );
        y += HEADER_H + 10;
        for (i, name) in TABS.iter().enumerate() {
            let (x, tab_w) = ui::column(PAD, inner_w, i, TABS.len(), 4);
            let (selected, hovered) = (self.tab == i, self.hovered == Some(Target::Tab(i)));
            ui::button(
                &mut self.win.frame,
                name,
                (x, y, tab_w, TAB_H as u32),
                selected,
                hovered,
                scheme,
            );
            self.hits.push(Hit {
                target: Target::Tab(i),
                x,
                y,
                w: tab_w as i32,
                h: TAB_H,
            });
        }
        y += TAB_H + 10;
        let rows_top = y;
        if let Some(root) = &root {
            for (i, s) in self
                .settings
                .iter()
                .enumerate()
                .filter(|(_, s)| s.tab == self.tab)
            {
                let target = Target::Row(i);
                let hovered = self.hovered == Some(target);
                if hovered {
                    ui::fill(
                        &mut self.win.frame,
                        (PAD - 6, y, inner_w + 12, ROW_H as u32),
                        10,
                        scheme.surface,
                    );
                }
                let value = current(root, s);
                ui::text(
                    &mut self.win.frame,
                    s.label,
                    (PAD, y, inner_w - 120, ROW_H as u32),
                    ui::BODY,
                    false,
                    scheme.primary,
                );
                let right = PAD + inner_w as i32;
                if let Value::Bool(on) = value {
                    draw_switch(&mut self.win.frame, (right - 40, y + 6), on, scheme);
                } else {
                    let pill = (right - 90, y + 5, 90u32, ROW_H as u32 - 10);
                    let bg = if hovered {
                        scheme.selection
                    } else {
                        scheme.surface
                    };
                    ui::fill(&mut self.win.frame, pill, pill.3 / 2, bg);
                    ui::centred(
                        &mut self.win.frame,
                        &display(&value),
                        pill,
                        ui::CAPTION,
                        true,
                        scheme.primary,
                    );
                }
                self.hits.push(Hit {
                    target,
                    x: PAD - 6,
                    y,
                    w: inner_w as i32 + 12,
                    h: ROW_H,
                });
                y += ROW_H;
            }
            y = rows_top + rows * ROW_H;
        }
        y += 10;
        let hovered = self.hovered == Some(Target::OpenFile);
        ui::button(
            &mut self.win.frame,
            "Edit shell.json",
            (PAD, y, inner_w, BUTTON_H),
            false,
            hovered,
            scheme,
        );
        self.hits.push(Hit {
            target: Target::OpenFile,
            x: PAD,
            y,
            w: inner_w as i32,
            h: BUTTON_H as i32,
        });
        y += BUTTON_H as i32;
        if let Some(note) = &note {
            ui::text(
                &mut self.win.frame,
                note,
                (PAD, y + 4, inner_w, 20),
                ui::CAPTION,
                false,
                scheme.secondary,
            );
        }

        let edge_px = ((edge_dp + 8) as f32 * scale).round() as i32;
        let origin_x = monitor.right - self.win.frame.width as i32 - edge_px;
        let origin_y = monitor.top + edge_px;
        self.win.present((origin_x, origin_y));
    }
}

fn draw_switch(f: &mut FrameBuffer, (x, y): (i32, i32), on: bool, scheme: CaelestiaScheme) {
    let (track, knob, at) = if on {
        (scheme.accent, scheme.on_accent, x + 21)
    } else {
        (scheme.raised, scheme.secondary, x + 3)
    };
    ui::fill(f, (x, y, 40, 22), 11, track);
    ui::fill(f, (at, y + 3, 16, 16), 8, knob);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str, text: Option<&str>) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("termielle-settings-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shell.json");
        if let Some(text) = text {
            std::fs::write(&path, text).unwrap();
        }
        path
    }

    #[test]
    fn cycling_writes_the_value_and_keeps_other_keys() {
        let path = temp_file(
            "keep",
            Some(r#"{"launcher":{"maxShown":7},"bar":{"workspaces":{"shown":7}}}"#),
        );
        let all = settings();
        let clock = all.iter().find(|s| s.label == "Desktop clock").unwrap();
        cycle_setting(&path, clock).unwrap();
        let root = read_json(&path).unwrap();
        assert_eq!(
            root.pointer("/background/desktopClock/enabled"),
            Some(&Value::Bool(true))
        );
        assert_eq!(
            root.pointer("/launcher/maxShown"),
            Some(&Value::from(7)),
            "other keys stay"
        );
        // 7 -> 10 -> 5.
        let ws = all
            .iter()
            .find(|s| s.key == Key::Pointer("/bar/workspaces/shown"))
            .unwrap();
        cycle_setting(&path, ws).unwrap();
        cycle_setting(&path, ws).unwrap();
        assert_eq!(
            read_json(&path).unwrap().pointer("/bar/workspaces/shown"),
            Some(&Value::from(5))
        );
        // The importer reads back what was written.
        let text = std::fs::read_to_string(&path).unwrap();
        let imp = termielle_wm::dotfiles::parse_caelestia_shell_str(&text).unwrap();
        assert!(imp.desktop_clock.unwrap().enabled);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_missing_file_is_created_and_a_broken_one_is_left_alone() {
        let path = temp_file("new", None);
        // It starts off, so one press turns it on.
        let all = settings();
        let find = |label: &str| all.iter().find(|s| s.label == label).unwrap();
        cycle_setting(&path, find("Show over fullscreen")).unwrap();
        assert_eq!(
            read_json(&path)
                .unwrap()
                .pointer("/general/showOverFullscreen"),
            Some(&Value::Bool(true))
        );
        let broken = temp_file("broken", Some("{ not json"));
        assert!(cycle_setting(&broken, find("Desktop clock")).is_err());
        assert_eq!(std::fs::read_to_string(&broken).unwrap(), "{ not json");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let _ = std::fs::remove_dir_all(broken.parent().unwrap());
    }

    #[test]
    fn status_icons_toggle_their_entry_in_the_current_list() {
        let path = temp_file(
            "icons",
            Some(
                r#"{"bar":{"statusIcons":[{"id":"audio","enabled":false},{"id":"network","enabled":true}]}}"#,
            ),
        );
        let all = settings();
        let find = |label: &str| all.iter().find(|s| s.label == label).unwrap();
        cycle_setting(&path, find("Icon: audio")).unwrap();
        cycle_setting(&path, find("Icon: network")).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let icons = termielle_wm::dotfiles::parse_caelestia_shell_str(&text)
            .unwrap()
            .bar_status_icons
            .unwrap();
        assert_eq!(
            icons,
            vec!["audio".to_owned()],
            "audio turned on, network off, order kept"
        );
        // An id missing from the list counts as off and is added on.
        cycle_setting(&path, find("Icon: battery")).unwrap();
        let root = read_json(&path).unwrap();
        assert_eq!(
            root.pointer("/bar/statusIcons/2"),
            Some(&serde_json::json!({"id": "battery", "enabled": true}))
        );
        // No list yet: Caelestia's full list is written with just this one changed.
        let fresh = temp_file("icons-new", Some("{}"));
        cycle_setting(&fresh, find("Icon: network")).unwrap();
        let text = std::fs::read_to_string(&fresh).unwrap();
        let icons = termielle_wm::dotfiles::parse_caelestia_shell_str(&text)
            .unwrap()
            .bar_status_icons
            .unwrap();
        assert!(!icons.contains(&"network".to_owned()) && icons.contains(&"battery".to_owned()));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let _ = std::fs::remove_dir_all(fresh.parent().unwrap());
    }

    #[test]
    fn every_setting_is_read_back_by_the_importer() {
        // Each setting's non-default value, written then imported, changes the
        // import: nothing in the drawer writes a key the shell ignores.
        let empty = termielle_wm::dotfiles::parse_caelestia_shell_str("{}").unwrap();
        for s in settings() {
            let mut root = Value::Object(Default::default());
            let other = (s.choices)()
                .into_iter()
                .find(|c| *c != (s.default)())
                .unwrap();
            store(&mut root, &s, other);
            let imp = termielle_wm::dotfiles::parse_caelestia_shell_str(&root.to_string()).unwrap();
            assert_ne!(
                format!("{imp:?}"),
                format!("{empty:?}"),
                "{} is ignored by the import",
                s.label
            );
        }
    }
}
