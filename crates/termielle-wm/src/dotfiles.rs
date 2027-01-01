//! Hyprland (`hyprland.conf`) and Caelestia (`shell.json`, `scheme.json`) dotfile
//! parser, translator, and exporter for seamless Linux <-> Windows workflows.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::MasterCommand;
use crate::animation::Animations;
use crate::coverage::{self, Coverage, Group, Skip};
use crate::fonts::Fonts;
use crate::geometry::Direction;
use crate::groupbar::{GroupBar, GroupBorders};
use crate::rules::{
    Alpha, IdleInhibit, RuleAction, RuleLen, WindowAlphas, WindowBlur, WindowRule, split_negative,
};
use crate::schemes;
use crate::snapshot::{LayoutMode, WindowId};

/// Starts the note on a Lua config that failed before its end.
pub const LUA_STOPPED: &str = "hyprland.lua stopped early";

/// A portable WM keybinding parsed from Hyprland `bind = MOD, KEY, DISPATCHER, ARG`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Keybind {
    /// Modifier chord (e.g. `"Alt"`, `"Alt+Shift"`, `"Win"`, `"Ctrl+Alt"`).
    pub modifiers: String,
    /// Key name (e.g. `"H"`, `"1"`, `"Return"`, `"Space"`, `"minus"`, `"equal"`).
    pub key: String,
    /// Action dispatched when pressed.
    pub action: BindAction,
    /// Fires again while the key is held (Hyprland's `e` flag, Caelestia's `repeating`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub repeat: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// A workspace that depends on what is open or was shown before.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspacePlace {
    /// The one shown before this one.
    Previous,
    /// The first without windows.
    Empty,
    /// The first without windows after this one.
    NextEmpty,
}

impl WorkspacePlace {
    fn parse(arg: &str) -> Option<Self> {
        match arg.trim().to_ascii_lowercase().as_str() {
            "previous" | "prev" => Some(Self::Previous),
            "empty" => Some(Self::Empty),
            "emptyn" => Some(Self::NextEmpty),
            _ => None,
        }
    }
}

/// Supported Hyprland dispatchers translated to Termielle WM actions.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "arg", rename_all = "snake_case")]
pub enum BindAction {
    Focus(Direction),
    Swap(Direction),
    Workspace(u8),
    WorkspaceRelative(i8),
    MoveToWorkspace(u8),
    MoveToWorkspaceRelative(i8),
    /// `movetoworkspacesilent N`: moves the window but stays on this workspace.
    MoveToWorkspaceSilent(u8),
    MoveToWorkspaceRelativeSilent(i8),
    /// Caelestia's `wsaction`: workspace `n` of the current group, or with
    /// `group` the same position in group `n`. `carry` takes the focused window
    /// along; `Some(false)` sends it and stays here.
    GroupedWorkspace {
        n: u8,
        group: bool,
        carry: Option<bool>,
    },
    /// `workspace previous` or `workspace empty`; `carry` as above.
    WorkspacePlace {
        place: WorkspacePlace,
        carry: Option<bool>,
    },
    /// `moveintogroup`: joins the window group on that side.
    MoveIntoGroup(Direction),
    /// `centerwindow`: centres the focused floating window.
    CenterWindow,
    /// `resizeactive exact W% H%`: a floating window's share of its monitor.
    ResizeExact(u8, u8),
    /// `caelestia resizer pip`: a small floating window in the corner.
    PictureInPicture,
    /// `bindm` on a key: while it's held, the mouse moves or resizes the window
    /// under it.
    HoldDrag {
        resize: bool,
    },
    /// `pin`: keeps the focused floating window on every workspace.
    Pin,
    ToggleSpecialWorkspace(String),
    MoveToSpecialWorkspace(String),
    FocusMonitor(Direction),
    /// Hyprland's `focuswindow address:0x…`.
    FocusWindow(WindowId),
    /// Hyprland's `movewindow mon:<dir>`: the window goes to that monitor.
    MoveWindowToMonitor(Direction),
    /// Hyprland's `movecurrentworkspacetomonitor <dir>`.
    MoveWorkspaceToMonitor(Direction),
    CycleWindow(i8),
    ToggleGroup,
    /// Hyprland's `lockactivegroup`; `None` toggles.
    LockGroup(Option<bool>),
    Ungroup,
    CycleGroup(i8),
    ToggleFloat,
    ToggleMonocle,
    ToggleSplit,
    /// Hyprland's `layoutmsg` for the master layout.
    Master(MasterCommand),
    CycleLayout,
    SetLayout(LayoutMode),
    Resize(i32),
    CloseActive,
    Retile,
    Exec(String),
    ToggleLauncher,
    ToggleDashboard,
    ToggleSession,
    /// Lock the PC, through the shell's lock screen.
    Lock,
    /// Put the PC to sleep.
    Sleep,
    /// The launcher's clipboard history.
    OpenClipboard,
    /// `caelestia clipboard -d`: picks a clipboard entry to delete.
    DeleteClipboard,
    ToggleSidebar,
    ClearNotifs,
    MediaToggle,
    MediaNext,
    MediaPrev,
    AudioToggleMute,
    /// Screen brightness up or down by this many percent.
    Brightness(i8),
}

/// Optional Material You / Caelestia color scheme loaded from `scheme.json`
/// (BGRA `[b, g, r, a]`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ImportedScheme {
    pub light: bool,
    pub bar_tint: [u8; 4],
    pub surface: [u8; 4],
    pub raised: [u8; 4],
    pub border: [u8; 4],
    pub hover_border: [u8; 4],
    pub primary: [u8; 4],
    pub secondary: [u8; 4],
    pub accent: [u8; 4],
    pub accent_secondary: [u8; 4],
    pub selection: [u8; 4],
    pub on_accent: [u8; 4],
    /// Caelestia's `error`: warnings and actions that end something.
    pub danger: [u8; 4],
    /// Text on `danger`.
    pub on_danger: [u8; 4],
}

/// Unified settings extracted from Hyprland + Caelestia dotfiles.
/// Caelestia's desktop clock (`shell.json` `background.desktopClock`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopClock {
    pub enabled: bool,
    /// `"bottom-right"`, `"top-left"`, `"middle-center"`, ...
    pub position: String,
    pub scale: f32,
}

impl Default for DesktopClock {
    fn default() -> Self {
        Self {
            enabled: false,
            position: "bottom-right".to_owned(),
            scale: 1.0,
        }
    }
}

/// Caelestia's audio visualiser on the desktop (`shell.json`
/// `background.visualiser` and `services.visualiserBars`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Visualiser {
    pub enabled: bool,
    /// Show it only while the workspace has no tiled windows.
    pub auto_hide: bool,
    pub bars: u16,
    /// Share of the width left empty in the middle.
    pub center_gap: f32,
}

impl Default for Visualiser {
    fn default() -> Self {
        Self {
            enabled: false,
            auto_hide: true,
            bars: 60,
            center_gap: 0.2,
        }
    }
}

/// Which panels open when the pointer touches their screen edge
/// (`shell.json` `dashboard`/`osd`/`sidebar.showOnHover`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HoverPanels {
    pub dashboard: bool,
    pub osd: bool,
    pub sidebar: bool,
}

impl Default for HoverPanels {
    /// Caelestia's defaults.
    fn default() -> Self {
        Self {
            dashboard: true,
            osd: true,
            sidebar: false,
        }
    }
}

/// A launcher action from `shell.json` `launcher.actions`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherActionDef {
    pub name: String,
    pub description: String,
    /// Program and arguments, as Caelestia's `command` list.
    pub command: Vec<String>,
}

/// App icons under each workspace number (`shell.json` `bar.workspaces`
/// `showWindows` and `maxWindowIcons`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceWindows {
    pub show: bool,
    pub max: u8,
}

impl Default for WorkspaceWindows {
    fn default() -> Self {
        Self { show: true, max: 5 }
    }
}

/// Factors on the shell's distances: `shell.json` `appearance.spacing.scale`
/// (between things) and `appearance.padding.scale` (inside them).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpaceScale {
    pub spacing: f32,
    pub padding: f32,
}

impl Default for SpaceScale {
    fn default() -> Self {
        Self {
            spacing: 1.0,
            padding: 1.0,
        }
    }
}

impl SpaceScale {
    /// Within values that keep the panels usable.
    pub fn clamped(self) -> Self {
        let within = |v: f32| {
            if v.is_finite() {
                v.clamp(0.0, 2.0)
            } else {
                1.0
            }
        };
        Self {
            spacing: within(self.spacing),
            padding: within(self.padding),
        }
    }
}

/// See-through, blurred panels: `shell.json` `appearance.transparency`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Transparency {
    pub enabled: bool,
    /// Opacity of the bar, frame and panels.
    pub base: f32,
    /// Opacity of the cards on them.
    pub layers: f32,
}

impl Default for Transparency {
    fn default() -> Self {
        Self {
            enabled: false,
            base: 0.85,
            layers: 0.4,
        }
    }
}

impl Transparency {
    /// Within values that keep the panels visible.
    pub fn clamped(self) -> Self {
        let within = |v: f32, low: f32, default: f32| {
            if v.is_finite() {
                v.clamp(low, 1.0)
            } else {
                default
            }
        };
        Self {
            enabled: self.enabled,
            base: within(self.base, 0.2, 0.85),
            layers: within(self.layers, 0.0, 0.4),
        }
    }
}

/// The launcher's size, in logical pixels: Caelestia's `shell-tokens.json`
/// `sizes.launcher.itemWidth` / `itemHeight` and `shell.json` `launcher.maxShown`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LauncherSize {
    /// Width of a result row.
    pub item_width: u32,
    /// Height of a result row.
    pub item_height: u32,
    /// Result rows shown at most.
    pub max_shown: u8,
}

impl Default for LauncherSize {
    fn default() -> Self {
        Self {
            item_width: 600,
            item_height: 57,
            max_shown: 7,
        }
    }
}

impl LauncherSize {
    /// Within sizes that still draw and fit on a screen.
    pub fn clamped(self) -> Self {
        Self {
            item_width: self.item_width.clamp(300, 1600),
            item_height: self.item_height.clamp(28, 120),
            max_shown: self.max_shown.clamp(1, 20),
        }
    }
}

/// What the mouse wheel does over the bar (`shell.json` `bar.scrollActions`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BarScroll {
    /// Over the workspaces: switch workspace.
    pub workspaces: bool,
    /// Top half of the bar: volume.
    pub volume: bool,
    /// Bottom half of the bar: brightness.
    pub brightness: bool,
}

impl Default for BarScroll {
    fn default() -> Self {
        Self {
            workspaces: true,
            volume: true,
            brightness: true,
        }
    }
}

/// The clock in the bar (`shell.json` `bar.clock`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BarClock {
    pub background: bool,
    pub show_date: bool,
    pub show_icon: bool,
}

impl Default for BarClock {
    fn default() -> Self {
        Self {
            background: false,
            show_date: false,
            show_icon: true,
        }
    }
}

/// A warning as the battery runs down (`general.battery.warnLevels`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatteryWarning {
    pub level: u8,
    #[serde(default = "BatteryWarning::usual_title")]
    pub title: String,
    #[serde(default = "BatteryWarning::usual_message")]
    pub message: String,
}

impl BatteryWarning {
    fn usual_title() -> String {
        "Battery warning".to_owned()
    }

    fn usual_message() -> String {
        "Battery level is low".to_owned()
    }
}

/// Steps, times and warnings from `shell.json`; the numbers default to
/// Caelestia's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShellDetails {
    /// `services.audioIncrement`, in percent.
    pub volume_step: u8,
    /// `services.brightnessIncrement`, in percent.
    pub brightness_step: u8,
    /// `osd.hideDelay`, in milliseconds.
    pub osd_hold_ms: u32,
    /// `notifs.defaultExpireTimeout`, in milliseconds; `None` keeps
    /// notifications up until they are closed (`notifs.expire` off).
    pub notification_ms: Option<u32>,
    /// Lowest level first.
    pub battery_warnings: Vec<BatteryWarning>,
    /// Panels whose `enabled` is off, by their section name (`dashboard`).
    pub disabled_panels: Vec<String>,
    /// `osd.enableBrightness`
    pub osd_brightness: bool,
    /// `services.clockFormat`; `None` follows Windows' own time format.
    pub twelve_hour_clock: Option<bool>,
    /// `launcher.hiddenApps` and `favouriteApps`; see [`AppList`].
    pub hidden_apps: Vec<String>,
    pub favourite_apps: Vec<String>,
}

/// Apps by name, as Caelestia lists them: `^...$` entries are patterns, the
/// others whole names. Case doesn't matter, as in Windows' own app names.
#[derive(Clone, Debug, Default)]
pub struct AppList {
    names: Vec<String>,
    patterns: Vec<regex_lite::Regex>,
}

impl AppList {
    #[must_use]
    pub fn new(entries: &[String]) -> Self {
        let mut list = Self::default();
        for entry in entries {
            if entry.starts_with('^') && entry.ends_with('$') {
                let pattern = regex_lite::RegexBuilder::new(entry)
                    .case_insensitive(true)
                    .build();
                list.patterns.extend(pattern);
            } else {
                list.names.push(entry.to_lowercase());
            }
        }
        list
    }

    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        let lower = name.to_lowercase();
        self.names.contains(&lower) || self.patterns.iter().any(|p| p.is_match(name))
    }
}

impl Default for ShellDetails {
    fn default() -> Self {
        Self {
            volume_step: 10,
            brightness_step: 10,
            osd_hold_ms: 2000,
            notification_ms: Some(5000),
            battery_warnings: [5, 10, 20]
                .map(|level| BatteryWarning {
                    level,
                    title: BatteryWarning::usual_title(),
                    message: BatteryWarning::usual_message(),
                })
                .to_vec(),
            disabled_panels: Vec::new(),
            osd_brightness: true,
            twelve_hour_clock: None,
            hidden_apps: Vec::new(),
            favourite_apps: Vec::new(),
        }
    }
}

impl ShellDetails {
    #[must_use]
    pub fn panel_enabled(&self, panel: &str) -> bool {
        !self.disabled_panels.iter().any(|p| p == panel)
    }

    fn from_shell_json(root: &serde_json::Value) -> Self {
        let d = Self::default();
        let number = |path: &str| root.pointer(path).and_then(serde_json::Value::as_f64);
        let percent = |path: &str, default: u8| {
            number(path).map_or(default, |v| (v * 100.0).round().clamp(1.0, 100.0) as u8)
        };
        let millis = |path: &str, default: u32| {
            number(path)
                .filter(|v| *v > 0.0)
                .map_or(default, |v| v.clamp(200.0, 600_000.0) as u32)
        };
        let expires = root.pointer("/notifs/expire").and_then(|v| v.as_bool()) != Some(false);
        let mut battery_warnings: Vec<BatteryWarning> = root
            .pointer("/general/battery/warnLevels")
            .and_then(serde_json::Value::as_array)
            .map_or(d.battery_warnings, |levels| {
                levels
                    .iter()
                    .filter_map(|v| serde_json::from_value(v.clone()).ok())
                    .collect()
            });
        for warning in &mut battery_warnings {
            // Toasts here show plain text.
            for tag in ["<b>", "</b>", "<i>", "</i>"] {
                warning.message = warning.message.replace(tag, "");
            }
        }
        battery_warnings.sort_by_key(|w| w.level);
        let off = |path: &str| root.pointer(path).and_then(|v| v.as_bool()) == Some(false);
        let names = |path: &str| -> Vec<String> {
            root.pointer(path)
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        };
        let clock = root.pointer("/services/clockFormat");
        Self {
            volume_step: percent("/services/audioIncrement", d.volume_step),
            brightness_step: percent("/services/brightnessIncrement", d.brightness_step),
            osd_hold_ms: millis("/osd/hideDelay", d.osd_hold_ms),
            notification_ms: expires.then(|| millis("/notifs/defaultExpireTimeout", 5000)),
            battery_warnings,
            disabled_panels: [
                "dashboard",
                "launcher",
                "osd",
                "session",
                "sidebar",
                "utilities",
            ]
            .into_iter()
            .filter(|panel| off(&format!("/{panel}/enabled")))
            .map(str::to_owned)
            .collect(),
            osd_brightness: !off("/osd/enableBrightness"),
            twelve_hour_clock: match clock.and_then(|v| v.as_str()) {
                Some("TwelveHour") => Some(true),
                Some("TwentyFourHour") => Some(false),
                _ => None,
            },
            hidden_apps: names("/launcher/hiddenApps"),
            favourite_apps: names("/launcher/favouriteApps"),
        }
    }
}

/// Which short status toasts show (`shell.json` `utilities.toasts`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatusToasts {
    pub charging: bool,
    pub dnd: bool,
    pub caps_lock: bool,
    pub num_lock: bool,
    pub audio_output: bool,
    pub audio_input: bool,
    pub kb_layout: bool,
    pub vpn: bool,
    /// Off by default, as in Caelestia.
    pub now_playing: bool,
    pub game_mode: bool,
}

impl Default for StatusToasts {
    fn default() -> Self {
        Self {
            charging: true,
            dnd: true,
            caps_lock: true,
            num_lock: true,
            audio_output: true,
            audio_input: true,
            kb_layout: true,
            vpn: true,
            now_playing: false,
            game_mode: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DotfileImport {
    pub gaps_in: Option<i32>,
    pub gaps_out: Option<i32>,
    /// `workspace = w[tv1], gapsout:N`: around a single tiled window.
    pub single_gaps_out: Option<i32>,
    /// `workspace = f[1], gapsout:N`: around a maximized window.
    pub maximized_gaps_out: Option<i32>,
    pub gaps_workspaces: Option<i32>,
    /// `input:focus_on_close = 1`: focus goes to the window under the pointer.
    pub focus_on_close_cursor: Option<bool>,
    pub focus_follows_mouse: Option<bool>,
    /// `misc:on_focus_under_fullscreen = 2`: another tile getting the focus
    /// ends the maximized state.
    pub focus_ends_maximized: Option<bool>,
    pub new_is_master: Option<bool>,
    pub new_on_top: Option<bool>,
    pub auto_group: Option<bool>,
    pub workspace_back_and_forth: Option<bool>,
    /// `general:resize_on_border`.
    pub resize_on_border: Option<bool>,
    pub groupbar: Option<GroupBar>,
    pub group_borders: Option<GroupBorders>,
    pub border_width: Option<u32>,
    pub border_radius: Option<u32>,
    pub frame_thickness: Option<u32>,
    pub frame_rounding: Option<u32>,
    pub transparency: Option<Transparency>,
    pub fonts: Option<Fonts>,
    pub space_scale: Option<SpaceScale>,
    pub show_over_fullscreen: Option<bool>,
    pub active_border_colors: Option<([u8; 4], [u8; 4])>,
    pub inactive_border_color: Option<[u8; 4]>,
    /// `decoration`'s active, inactive and fullscreen opacity; 255 is opaque.
    pub window_opacity: [Option<u8>; 3],
    pub blur_enabled: Option<bool>,
    pub blur_size: Option<u8>,
    pub blur_passes: Option<u8>,
    pub default_layout: Option<LayoutMode>,
    pub default_split_ratio: Option<f32>,
    pub no_gaps_when_only: Option<bool>,
    pub minimal_animations: Option<bool>,
    /// Hyprland's `bezier` and `animation` lines.
    #[serde(default)]
    pub animations: Animations,
    /// Caelestia's `appearance.anim.durations.scale`.
    pub motion_scale: Option<f32>,
    pub workspace_count: Option<u8>,
    /// Ids of the status icons `shell.json` turns on (`bar.statusIcons`), in order.
    pub bar_status_icons: Option<Vec<String>>,
    pub desktop_clock: Option<DesktopClock>,
    pub visualiser: Option<Visualiser>,
    pub hover_panels: Option<HoverPanels>,
    pub bar_scroll: Option<BarScroll>,
    pub bar_clock: Option<BarClock>,
    pub status_toasts: Option<StatusToasts>,
    /// `osd.enableMicrophone`: the microphone level in the volume pop-up.
    pub osd_microphone: Option<bool>,
    pub workspace_windows: Option<WorkspaceWindows>,
    /// `launcher.maxShown`: result rows in the launcher.
    pub launcher_max_shown: Option<u8>,
    pub shell_details: Option<ShellDetails>,
    /// `shell-tokens.json` `sizes.launcher.itemWidth` / `itemHeight`.
    pub launcher_item_size: Option<(u32, u32)>,
    /// Enabled launcher actions; dangerous ones only with
    /// `launcher.enableDangerousActions`.
    pub launcher_actions: Option<Vec<LauncherActionDef>>,
    pub terminal: Option<String>,
    pub modifier: Option<String>,
    pub rules: Vec<WindowRule>,
    pub keybinds: Vec<Keybind>,
    /// The chord each bind has in the dotfiles, by the keys it has here.
    #[serde(skip)]
    written_chords: HashMap<(String, String), (String, String)>,
    pub exec_once: Vec<String>,
    pub scheme: Option<ImportedScheme>,
    /// Human-readable warnings for unmapped or skipped directives.
    pub notes: Vec<String>,
    /// Which lines are used, and why the others are not.
    #[serde(default)]
    pub coverage: Coverage,
}

/// Options controlling Linux -> Windows translation.
/// How Hyprland's `SUPER` / `$mainMod = SUPER` is translated on Windows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SuperMapping {
    /// `Win+Alt` (recommended: avoids Windows' `Win+*` AND terminal/mux `Alt+*` like herdr/tmux).
    WinAlt,
    /// `Alt` (classic single-modifier remap; may overlap with terminal `Alt+*`).
    Alt,
    /// `Ctrl+Alt`.
    CtrlAlt,
    /// Keep `Win` unchanged.
    Win,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ImportOptions {
    /// Remap Hyprland `SUPER` / `$mainMod = SUPER` on Windows so bindings
    /// don't collide with Windows' hardcoded `Win+L`, `Win+D`, `Win+1..9` or
    /// terminal multiplexers' `Alt+*`.
    pub super_mapping: SuperMapping,
}

impl ImportOptions {
    pub fn from_modifier(modifier: &str, remap_super: bool) -> Self {
        if !remap_super {
            return Self {
                super_mapping: SuperMapping::Win,
            };
        }
        let lower = modifier.to_ascii_lowercase();
        let has_win = lower.contains("win") || lower.contains("super");
        let has_alt = lower.contains("alt");
        let has_ctrl = lower.contains("ctrl");
        let super_mapping = if has_win && has_alt {
            SuperMapping::WinAlt
        } else if has_ctrl && has_alt {
            SuperMapping::CtrlAlt
        } else if has_alt {
            SuperMapping::Alt
        } else if has_win {
            SuperMapping::Win
        } else {
            SuperMapping::WinAlt
        };
        Self { super_mapping }
    }
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            super_mapping: SuperMapping::Win,
        }
    }
}

/// Parses a `hyprland.conf` file from disk, recursively resolving `source = ...` includes.
pub fn parse_hyprland_file(path: &Path, opts: ImportOptions) -> Result<DotfileImport, String> {
    let mut visited = HashSet::new();
    let mut vars = home_vars(path.parent().unwrap_or(Path::new(".")));
    let mut out = DotfileImport::default();
    let mut rules = Vec::new();
    parse_hyprland_recursive(path, opts, &mut visited, &mut vars, &mut rules, &mut out)?;
    let resolved = resolve_rules(rules, &mut out.notes);
    out.rules.extend(resolved);
    Ok(out)
}

/// The home folder a config's paths start from: the folder holding
/// `.config/hypr` when the config lives there, else the Windows profile.
pub fn config_home(dir: &Path) -> Option<PathBuf> {
    let hypr = dir
        .file_name()?
        .to_string_lossy()
        .eq_ignore_ascii_case("hypr");
    let parent = dir.parent()?;
    let dot_config = parent
        .file_name()?
        .to_string_lossy()
        .eq_ignore_ascii_case(".config");
    if hypr && dot_config {
        return parent.parent().map(Path::to_path_buf);
    }
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

/// `$HOME` and `$XDG_CONFIG_HOME`, which configs build their paths from.
fn home_vars(dir: &Path) -> HashMap<String, String> {
    let mut vars = HashMap::new();
    if let Some(home) = config_home(dir) {
        let home = home.to_string_lossy().replace('\\', "/");
        vars.insert("XDG_CONFIG_HOME".to_owned(), format!("{home}/.config"));
        vars.insert("HOME".to_owned(), home);
    }
    vars
}

fn parse_hyprland_recursive(
    path: &Path,
    opts: ImportOptions,
    visited: &mut HashSet<PathBuf>,
    vars: &mut HashMap<String, String>,
    rules: &mut Vec<ParsedRule>,
    out: &mut DotfileImport,
) -> Result<(), String> {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !visited.insert(canonical) {
        return Ok(());
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    parse_hyprland_into(&text, Some(base_dir), opts, visited, vars, rules, out);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    out.coverage.set_file(&name);
    Ok(())
}

/// Parses raw `hyprland.conf` text without touching the filesystem (ideal for tests).
pub fn parse_hyprland_str(text: &str, opts: ImportOptions) -> DotfileImport {
    let mut visited = HashSet::new();
    let mut vars = HashMap::new();
    let mut out = DotfileImport::default();
    let mut rules = Vec::new();
    parse_hyprland_into(
        text,
        None,
        opts,
        &mut visited,
        &mut vars,
        &mut rules,
        &mut out,
    );
    let resolved = resolve_rules(rules, &mut out.notes);
    out.rules.extend(resolved);
    out
}

fn parse_hyprland_into(
    text: &str,
    base_dir: Option<&Path>,
    opts: ImportOptions,
    visited: &mut HashSet<PathBuf>,
    vars: &mut HashMap<String, String>,
    rules: &mut Vec<ParsedRule>,
    out: &mut DotfileImport,
) {
    let mut sections: Vec<String> = Vec::new();
    // The lines of a `windowrule { ... }` block being read.
    let mut rule_block: Option<(usize, Vec<String>)> = None;
    for (number, raw_line) in (1..).zip(text.lines()) {
        let line = strip_hypr_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if let Some((start, block)) = rule_block.as_mut() {
            if line == "}" {
                let (start, joined) = (*start, block.join(", "));
                rule_block = None;
                let skip = add_window_rule(&joined, true, rules, &mut out.notes);
                out.coverage
                    .add(start, format!("windowrule {{ {joined} }}"), skip);
            } else if let Some((k, v)) = line.split_once('=') {
                let k = k.trim();
                if !k.eq_ignore_ascii_case("name") {
                    block.push(format!("{k} {}", expand_vars(v.trim(), vars)));
                }
            }
            continue;
        }
        if line == "}" {
            sections.pop();
            continue;
        }
        if sections.is_empty()
            && line
                .strip_suffix('{')
                .is_some_and(|h| h.trim().eq_ignore_ascii_case("windowrule"))
        {
            rule_block = Some((number, Vec::new()));
            continue;
        }
        if let Some(header) = line.strip_suffix('{') {
            let name = header.trim().to_ascii_lowercase();
            if !name.is_empty() {
                sections.push(name);
            }
            continue;
        }

        // Variable assignment: `$mainMod = SUPER`
        if let Some(rest) = line.strip_prefix('$') {
            if let Some((name, val)) = rest.split_once('=') {
                let key = name.trim().to_owned();
                let expanded = expand_vars(val.trim(), vars);
                if key.eq_ignore_ascii_case("mainMod") {
                    out.modifier = Some(translate_mods(&expanded, opts));
                } else if key.eq_ignore_ascii_case("terminal") {
                    out.terminal = Some(expanded.clone());
                }
                vars.insert(key, expanded);
                continue;
            }
        }

        let Some((raw_key, raw_val)) = line.split_once('=') else {
            let reason = "the line has no `=`".to_owned();
            out.coverage
                .add(number, line.to_owned(), Some((Group::Unknown, reason)));
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        let val = expand_vars(raw_val.trim(), vars);
        let section_path = sections.join(".");

        if key == "source" {
            if let Some(dir) = base_dir {
                let target = resolve_source_path(&val, dir, vars);
                let files = expand_source_glob(&target);
                if files.is_empty() {
                    out.notes
                        .push(format!("skipped missing source: {}", target.display()));
                }
                for file in files {
                    let _ = parse_hyprland_recursive(&file, opts, visited, vars, rules, out);
                }
            }
            continue;
        }

        let name = if sections.is_empty() {
            key.clone()
        } else {
            format!("{}:{key}", sections.join(":"))
        };
        let bad_value = || Some((Group::Unknown, "this value can't be read".to_owned()));
        // Why the line isn't used, if it isn't.
        let mut skip: Option<Skip> = None;

        // Handle colon-prefixed keys like `general:gaps_in = 5` as well as nested blocks.
        let (eff_sec, eff_key) = if let Some((s, k)) = key.split_once(':') {
            (s.to_owned(), k.to_owned())
        } else {
            (section_path, key)
        };

        match (eff_sec.as_str(), eff_key.as_str()) {
            ("general", "gaps_in") => {
                if let Some(v) = parse_first_i32(&val) {
                    // Hyprland gaps_in is half-gap per window edge; double for inter-window gap.
                    out.gaps_in = Some((v * 2).clamp(0, 64));
                } else {
                    skip = bad_value();
                }
            }
            ("general", "gaps_out") => {
                if let Some(v) = parse_first_i32(&val) {
                    out.gaps_out = Some(v.clamp(0, 96));
                } else {
                    skip = bad_value();
                }
            }
            ("general", "gaps_workspaces") => {
                if let Some(v) = parse_first_i32(&val) {
                    out.gaps_workspaces = Some(v.clamp(0, 100));
                } else {
                    skip = bad_value();
                }
            }
            ("input", "follow_mouse") => match val.trim() {
                "1" => out.focus_follows_mouse = Some(true),
                // Windows scrolls what is under the pointer and focuses on a click, as 2 does.
                "0" | "2" => out.focus_follows_mouse = Some(false),
                "3" => {
                    let why = "a click always moves the keyboard focus on Windows";
                    skip = Some((Group::Cannot, why.to_owned()));
                }
                _ => skip = bad_value(),
            },
            ("input", "focus_on_close") => match val.trim() {
                "0" => {
                    out.focus_on_close_cursor = Some(false);
                    let why = "Windows picks the most recent window instead";
                    skip = Some((Group::Yet, why.to_owned()));
                }
                "1" => out.focus_on_close_cursor = Some(true),
                // Windows itself goes back to the most recent window.
                "2" => out.focus_on_close_cursor = Some(false),
                _ => skip = bad_value(),
            },
            ("misc", "on_focus_under_fullscreen") => match val.trim() {
                "0" => {
                    let why = "Windows lets the other window have the focus";
                    skip = Some((Group::Cannot, why.to_owned()));
                }
                "1" => out.focus_ends_maximized = Some(false),
                "2" => out.focus_ends_maximized = Some(true),
                _ => skip = bad_value(),
            },
            ("binds", "workspace_back_and_forth") => match val.trim() {
                "2" | "per_monitor" => {
                    let why = "going back per monitor isn't built yet";
                    skip = Some((Group::Yet, why.to_owned()));
                }
                "all_monitors" => out.workspace_back_and_forth = Some(true),
                "disabled" => out.workspace_back_and_forth = Some(false),
                other => match parse_hypr_bool(other) {
                    Some(v) => out.workspace_back_and_forth = Some(v),
                    None => skip = bad_value(),
                },
            },
            ("general", "resize_on_border") => match parse_hypr_bool(&val) {
                Some(v) => out.resize_on_border = Some(v),
                None => skip = bad_value(),
            },
            ("group", "auto_group") => {
                if let Some(v) = parse_hypr_bool(&val) {
                    out.auto_group = Some(v);
                } else {
                    skip = bad_value();
                }
            }
            // `group { groupbar { height` or `group:groupbar:height`.
            ("group.groupbar" | "group", option)
                if eff_sec == "group.groupbar" || option.starts_with("groupbar:") =>
            {
                let option = option.trim_start_matches("groupbar:");
                match out.groupbar.get_or_insert_default().set(option, &val) {
                    Some(true) => {}
                    Some(false) => skip = bad_value(),
                    None => skip = coverage::hyprland_option(&name, &val),
                }
            }
            (
                "group",
                state @ ("col.border_active"
                | "col.border_inactive"
                | "col.border_locked_active"
                | "col.border_locked_inactive"),
            ) => {
                // Windows draws one colour, so a gradient gives its first.
                let color = val.split_whitespace().find_map(parse_hypr_color_bgra);
                let borders = out.group_borders.get_or_insert_default();
                *match state {
                    "col.border_active" => &mut borders.active,
                    "col.border_inactive" => &mut borders.inactive,
                    "col.border_locked_active" => &mut borders.locked_active,
                    _ => &mut borders.locked_inactive,
                } = color;
                if color.is_none() {
                    skip = bad_value();
                }
            }
            ("", "workspace") => skip = add_workspace_rule(&val, out),
            ("general", "border_size") => {
                if let Some(v) = parse_first_i32(&val) {
                    out.border_width = Some(v.clamp(0, 8) as u32);
                } else {
                    skip = bad_value();
                }
            }
            ("general", "layout") => {
                if let Some(mode) = LayoutMode::parse(&val) {
                    out.default_layout = Some(mode);
                } else {
                    skip = Some((Group::Yet, "this layout isn't built yet".to_owned()));
                }
            }
            ("general", "col.active_border") => {
                let colors: Vec<[u8; 4]> = val
                    .split_whitespace()
                    .filter_map(parse_hypr_color_bgra)
                    .collect();
                if colors.len() >= 2 {
                    out.active_border_colors = Some((colors[0], colors[1]));
                } else if colors.len() == 1 {
                    out.active_border_colors = Some((colors[0], colors[0]));
                } else {
                    skip = bad_value();
                }
            }
            ("general", "col.inactive_border") => {
                // Windows draws one colour, so a gradient gives its first.
                out.inactive_border_color = val.split_whitespace().find_map(parse_hypr_color_bgra);
                if out.inactive_border_color.is_none() {
                    skip = bad_value();
                }
            }
            (
                "decoration",
                name @ ("active_opacity" | "inactive_opacity" | "fullscreen_opacity"),
            ) => {
                let state = match name {
                    "active_opacity" => 0,
                    "inactive_opacity" => 1,
                    _ => 2,
                };
                match parse_alpha(&val) {
                    Some(alpha) => out.window_opacity[state] = Some(alpha),
                    None => skip = bad_value(),
                }
            }
            ("decoration.blur", "enabled") | ("decoration", "blur:enabled") => {
                match parse_hypr_bool(&val) {
                    Some(on) => out.blur_enabled = Some(on),
                    None => skip = bad_value(),
                }
            }
            ("decoration.blur", name @ ("size" | "passes"))
            | ("decoration", name @ ("blur:size" | "blur:passes")) => {
                match parse_first_i32(&val).and_then(|v| u8::try_from(v).ok()) {
                    Some(v) if name.ends_with("size") => out.blur_size = Some(v),
                    Some(v) => out.blur_passes = Some(v),
                    None => skip = bad_value(),
                }
            }
            ("decoration", "rounding") => {
                if let Some(v) = parse_first_i32(&val) {
                    out.border_radius = Some(v.clamp(0, 24) as u32);
                } else {
                    skip = bad_value();
                }
            }
            ("animations", "enabled") => {
                if let Some(enabled) = parse_hypr_bool(&val) {
                    out.minimal_animations = Some(!enabled);
                } else {
                    skip = bad_value();
                }
            }
            ("animations" | "", "bezier") => {
                skip = noted(out.animations.add_bezier(&val), &val, &mut out.notes)
            }
            ("animations" | "", "animation") => {
                skip = noted(out.animations.add_animation(&val), &val, &mut out.notes)
                    .or_else(|| unplayed_animation(&val))
            }
            ("animations", "spring") => {
                skip = noted(out.animations.add_spring(&val), &val, &mut out.notes)
            }
            ("dwindle", "default_split_ratio") => {
                if let Ok(v) = val.parse::<f32>() {
                    // Hyprland uses 0.1..1.9 centered at 1.0 (50/50).
                    out.default_split_ratio = Some((v * 0.5).clamp(0.2, 0.8));
                } else {
                    skip = bad_value();
                }
            }
            ("dwindle", "no_gaps_when_only") | ("master", "no_gaps_when_only") => {
                if let Some(v) = parse_hypr_bool(&val) {
                    out.no_gaps_when_only = Some(v);
                } else {
                    skip = bad_value();
                }
            }
            ("master", "new_status") => match val.trim() {
                "master" => out.new_is_master = Some(true),
                "slave" => out.new_is_master = Some(false),
                "inherit" => {
                    let why = "new windows can't copy the focused one's side yet";
                    skip = Some((Group::Yet, why.to_owned()));
                }
                _ => skip = bad_value(),
            },
            ("master", "new_on_top") => {
                if let Some(v) = parse_hypr_bool(&val) {
                    out.new_on_top = Some(v);
                } else {
                    skip = bad_value();
                }
            }
            ("master", "mfact") => {
                if let Ok(v) = val.parse::<f32>() {
                    out.default_split_ratio = Some(v.clamp(0.2, 0.8));
                } else {
                    skip = bad_value();
                }
            }
            ("", "windowrule") | ("", "windowrulev2") => {
                let v2 = eff_key == "windowrulev2";
                skip = add_window_rule(&val, v2, rules, &mut out.notes);
            }
            // Plugins are Linux libraries Hyprland loads into itself.
            ("", "plugin") => {
                let note = format!("skipped Hyprland plugin (Linux only): {val}");
                skip = noted(Err(note), &val, &mut out.notes).map(|(_, why)| (Group::Cannot, why));
            }
            ("", "exec-once") => {
                let cleaned = strip_exec_wrappers(&val);
                if is_linux_only_exec(cleaned) {
                    skip = Some((Group::Cannot, "it starts a Linux program".to_owned()));
                } else if !out.exec_once.iter().any(|existing| existing == cleaned) {
                    out.exec_once.push(cleaned.to_owned());
                }
            }
            // Leaving a submap; binds inside one are read as normal binds.
            ("", "submap") if matches!(val.as_str(), "reset" | "global") => {}
            ("", kw) if kw.starts_with("bind") => {
                match parse_hypr_bind(&val, opts, BindFlags::parse(&kw[4..])) {
                    Ok(Some(bind)) => skip = add_keybind(out, &val, bind),
                    Ok(None) => {}
                    Err(why) => skip = Some(why),
                }
            }
            _ => skip = coverage::hyprland_option(&name, &val),
        }
        out.coverage
            .add(number, format!("{name} = {}", raw_val.trim()), skip);
    }
}

/// Keeps a failure as a note, and as the reason its line isn't used.
fn noted(result: Result<(), String>, val: &str, notes: &mut Vec<String>) -> Option<Skip> {
    let note = result.err()?;
    let reason = note.trim_end_matches(val).trim_end_matches(": ").to_owned();
    notes.push(note);
    Some((Group::Unknown, reason))
}

/// `animation` lines are all kept, but only those of workspaces and
/// windows play.
fn unplayed_animation(val: &str) -> Option<Skip> {
    let mut parts = val.split(',').map(str::trim);
    let leaf = parts.next()?.to_ascii_lowercase();
    // Turned off is what happens anyway.
    let off = parts.next().and_then(parse_hypr_bool) == Some(false);
    if off
        || matches!(
            leaf.as_str(),
            "global"
                | "workspaces"
                | "workspacesin"
                | "workspacesout"
                | "specialworkspace"
                | "specialworkspacein"
                | "specialworkspaceout"
                | "windows"
                | "windowsin"
                | "windowsout"
                | "windowsmove"
                | "fade"
                | "fadein"
                | "fadeout"
                | "border"
        )
    {
        return None;
    }
    Some(match leaf.as_str() {
        "layers" | "layersin" | "layersout" | "fadelayers" | "fadelayersin" | "fadelayersout" => (
            Group::Cannot,
            "it animates Linux panels; Termielle's own move as Caelestia's do".to_owned(),
        ),
        "fadedim" => (Group::Yet, "dimming windows isn't built yet".to_owned()),
        _ => (Group::Yet, "this animation isn't built yet".to_owned()),
    })
}

/// Reads one window rule into `rules`; returns what of it isn't used.
fn add_window_rule(
    val: &str,
    v2: bool,
    rules: &mut Vec<ParsedRule>,
    notes: &mut Vec<String>,
) -> Option<Skip> {
    let mut ignored = Vec::new();
    match parse_window_rule(val, v2, &mut ignored) {
        Ok(rule) => rules.extend(rule),
        Err(note) => {
            return noted(Err(note), val, notes).map(|(_, why)| (Group::Yet, why));
        }
    }
    if ignored.is_empty() {
        return None;
    }
    if ignored.iter().any(|name| name == ONLY_XWAYLAND) {
        let reason = "it names only XWayland windows, which Windows doesn't have".to_owned();
        return Some((Group::Cannot, reason));
    }
    let linux = ignored.iter().all(|name| {
        matches!(
            name.replace('_', "").as_str(),
            "noshadow" | "xray" | "immediate" | "renderunfocused" | "forcergbx"
        )
    });
    if linux {
        let reason = "Windows draws app windows, so rules can't change this".to_owned();
        return Some((Group::Cannot, reason));
    }
    ignored.sort_unstable();
    ignored.dedup();
    Some((
        Group::Yet,
        format!("`{}` in window rules isn't built yet", ignored.join("`, `")),
    ))
}

/// Parses Caelestia `shell.json` (from `~/.config/caelestia/shell.json`) into `DotfileImport`.
/// Reads Caelestia's `shell-tokens.json`: the launcher's row size; a size it
/// leaves out keeps Caelestia's default.
pub fn parse_caelestia_tokens_str(json: &str) -> Result<DotfileImport, String> {
    let root: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("invalid shell-tokens.json: {e}"))?;
    let mut out = DotfileImport::default();
    if let Some(launcher) = root.pointer("/sizes/launcher") {
        let d = LauncherSize::default();
        let size = |key: &str, default: u32| {
            launcher
                .get(key)
                .and_then(serde_json::Value::as_u64)
                .map_or(default, |n| n.min(u64::from(u32::MAX)) as u32)
        };
        out.launcher_item_size = Some((
            size("itemWidth", d.item_width),
            size("itemHeight", d.item_height),
        ));
    }
    Ok(out)
}

pub fn parse_caelestia_shell_str(json: &str) -> Result<DotfileImport, String> {
    let root: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("invalid shell.json: {e}"))?;
    let mut out = DotfileImport {
        coverage: coverage::caelestia_shell(&root),
        ..DotfileImport::default()
    };

    // `border.thickness` -> Caelestia outer screen frame thickness, `border.rounding` -> concave corner radius
    if let Some(border) = root.get("border") {
        if let Some(thick) = border.get("thickness").and_then(serde_json::Value::as_i64) {
            out.frame_thickness = Some(thick.clamp(0, 28) as u32);
        }
        if let Some(round) = border.get("rounding").and_then(serde_json::Value::as_u64) {
            out.frame_rounding = Some(round.clamp(0, 40) as u32);
        }
    }
    if let Some(show_fs) = root
        .pointer("/general/showOverFullscreen")
        .and_then(serde_json::Value::as_bool)
    {
        out.show_over_fullscreen = Some(show_fs);
    }

    // `appearance.anim.durations.scale`
    if let Some(app) = root.get("appearance") {
        if let Some(value) = app.get("transparency") {
            out.transparency = serde_json::from_value::<Transparency>(value.clone())
                .ok()
                .map(Transparency::clamped);
        }
        out.fonts = app.get("font").filter(|f| f.is_object()).map(Fonts::read);
        let factor = |path| app.pointer(path).and_then(serde_json::Value::as_f64);
        let (spacing, padding) = (factor("/spacing/scale"), factor("/padding/scale"));
        if spacing.or(padding).is_some() {
            out.space_scale = Some(
                SpaceScale {
                    spacing: spacing.unwrap_or(1.0) as f32,
                    padding: padding.unwrap_or(1.0) as f32,
                }
                .clamped(),
            );
        }
        if let Some(scale) = app
            .pointer("/anim/durations/scale")
            .and_then(serde_json::Value::as_f64)
        {
            out.motion_scale = Some(scale as f32);
        }
    }

    // `bar.workspaces.shown` + `bar.status`
    if let Some(bar) = root.get("bar") {
        if let Some(shown) = bar
            .pointer("/workspaces/shown")
            .and_then(serde_json::Value::as_u64)
        {
            out.workspace_count = Some((shown as u8).clamp(1, crate::WORKSPACE_GROUP));
        }
        // `bar.statusIcons`: a list of `{ id, enabled }`. Older configs used
        // `bar.status.show*` flags.
        let icons: Option<Vec<String>> =
            if let Some(list) = bar.get("statusIcons").and_then(serde_json::Value::as_array) {
                Some(
                    list.iter()
                        .filter(|e| {
                            e.get("enabled")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(true)
                        })
                        .filter_map(|e| {
                            e.get("id")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                        })
                        .collect(),
                )
            } else {
                bar.get("status").map(|status| {
                    let on = |key: &str| {
                        status
                            .get(key)
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(true)
                    };
                    [
                        ("showAudio", "audio"),
                        ("showNetwork", "network"),
                        ("showBattery", "battery"),
                    ]
                    .into_iter()
                    .filter(|(key, _)| on(key))
                    .map(|(_, id)| id.to_owned())
                    .collect()
                })
            };
        if let Some(icons) = icons {
            out.bar_status_icons = Some(icons);
        }
    }

    // `background.desktopClock`
    if let Some(clock) = root.pointer("/background/desktopClock") {
        let mut dc = DesktopClock::default();
        if let Some(v) = clock.get("enabled").and_then(serde_json::Value::as_bool) {
            dc.enabled = v;
        }
        if let Some(v) = clock.get("position").and_then(serde_json::Value::as_str) {
            dc.position = v.to_owned();
        }
        if let Some(v) = clock.get("scale").and_then(serde_json::Value::as_f64) {
            dc.scale = (v as f32).clamp(0.25, 4.0);
        }
        out.desktop_clock = Some(dc);
    }

    // `background.visualiser`, `services.visualiserBars`
    let vis = root.pointer("/background/visualiser");
    let bars = root
        .pointer("/services/visualiserBars")
        .and_then(serde_json::Value::as_u64);
    if vis.is_some() || bars.is_some() {
        let mut v = Visualiser::default();
        let flag = |key: &str| {
            vis.and_then(|o| o.get(key))
                .and_then(serde_json::Value::as_bool)
        };
        v.enabled = flag("enabled").unwrap_or(v.enabled);
        v.auto_hide = flag("autoHide").unwrap_or(v.auto_hide);
        if let Some(gap) = vis
            .and_then(|o| o.get("centerGap"))
            .and_then(serde_json::Value::as_f64)
        {
            v.center_gap = (gap as f32).clamp(0.0, 0.9);
        }
        if let Some(n) = bars {
            v.bars = n.clamp(4, 200) as u16;
        }
        out.visualiser = Some(v);
    }

    // `launcher.actions`
    if let Some(list) = root
        .pointer("/launcher/actions")
        .and_then(serde_json::Value::as_array)
    {
        let dangerous_ok = root
            .pointer("/launcher/enableDangerousActions")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let flag = |a: &serde_json::Value, key: &str, default: bool| {
            a.get(key)
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(default)
        };
        let text = |a: &serde_json::Value, key: &str| {
            a.get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        out.launcher_actions = Some(
            list.iter()
                .filter(|a| {
                    flag(a, "enabled", true) && (dangerous_ok || !flag(a, "dangerous", false))
                })
                .filter_map(|a| {
                    let command: Vec<String> = a
                        .get("command")?
                        .as_array()?
                        .iter()
                        .filter_map(|c| c.as_str().map(str::to_owned))
                        .collect();
                    (!command.is_empty()).then(|| LauncherActionDef {
                        name: text(a, "name"),
                        description: text(a, "description"),
                        command,
                    })
                })
                .collect(),
        );
    }

    // `bar.workspaces.showWindows` / `maxWindowIcons`
    if let Some(ws) = root.pointer("/bar/workspaces") {
        let d = WorkspaceWindows::default();
        out.workspace_windows = Some(WorkspaceWindows {
            show: ws
                .get("showWindows")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(d.show),
            max: ws
                .get("maxWindowIcons")
                .and_then(serde_json::Value::as_u64)
                .map_or(d.max, |n| n.min(9) as u8),
        });
    }

    if let Some(mic) = root
        .pointer("/osd/enableMicrophone")
        .and_then(serde_json::Value::as_bool)
    {
        out.osd_microphone = Some(mic);
    }
    if let Some(rows) = root
        .pointer("/launcher/maxShown")
        .and_then(serde_json::Value::as_u64)
    {
        out.launcher_max_shown = Some(rows.min(u64::from(u8::MAX)) as u8);
    }

    out.shell_details = Some(ShellDetails::from_shell_json(&root));

    // `utilities.toasts`
    if let Some(toasts) = root.pointer("/utilities/toasts") {
        let d = StatusToasts::default();
        let on = |key: &str, default: bool| {
            toasts
                .get(key)
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(default)
        };
        out.status_toasts = Some(StatusToasts {
            charging: on("chargingChanged", d.charging),
            dnd: on("dndChanged", d.dnd),
            caps_lock: on("capsLockChanged", d.caps_lock),
            num_lock: on("numLockChanged", d.num_lock),
            audio_output: on("audioOutputChanged", d.audio_output),
            audio_input: on("audioInputChanged", d.audio_input),
            kb_layout: on("kbLayoutChanged", d.kb_layout),
            vpn: on("vpnChanged", d.vpn),
            now_playing: on("nowPlaying", d.now_playing),
            game_mode: on("gameModeChanged", d.game_mode),
        });
    }

    // `bar.scrollActions`
    if let Some(actions) = root.pointer("/bar/scrollActions") {
        let d = BarScroll::default();
        let on = |key: &str, default: bool| {
            actions
                .get(key)
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(default)
        };
        out.bar_scroll = Some(BarScroll {
            workspaces: on("workspaces", d.workspaces),
            volume: on("volume", d.volume),
            brightness: on("brightness", d.brightness),
        });
    }

    // `bar.clock`
    if let Some(clock) = root.pointer("/bar/clock") {
        let d = BarClock::default();
        let on = |key: &str, default: bool| {
            clock
                .get(key)
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(default)
        };
        out.bar_clock = Some(BarClock {
            background: on("background", d.background),
            show_date: on("showDate", d.show_date),
            show_icon: on("showIcon", d.show_icon),
        });
    }

    // `<panel>.showOnHover`
    let hover = |panel: &str| {
        root.pointer(&format!("/{panel}/showOnHover"))
            .and_then(serde_json::Value::as_bool)
    };
    let (dash, osd, side) = (hover("dashboard"), hover("osd"), hover("sidebar"));
    if dash.is_some() || osd.is_some() || side.is_some() {
        let d = HoverPanels::default();
        out.hover_panels = Some(HoverPanels {
            dashboard: dash.unwrap_or(d.dashboard),
            osd: osd.unwrap_or(d.osd),
            sidebar: side.unwrap_or(d.sidebar),
        });
    }

    // `general.apps.terminal`
    if let Some(term) = root.pointer("/general/apps/terminal") {
        if let Some(first) = term
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(serde_json::Value::as_str)
            .or_else(|| term.as_str())
        {
            if !first.trim().is_empty() {
                out.terminal = Some(first.trim().to_owned());
            }
        }
    }

    Ok(out)
}

/// Parses Caelestia's dynamic color scheme (`~/.local/state/caelestia/scheme.json`).
pub fn parse_caelestia_scheme_str(json: &str) -> Result<ImportedScheme, String> {
    let root: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("invalid scheme.json: {e}"))?;
    let light = root
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|m| m.eq_ignore_ascii_case("light"));
    let colours = root
        .get("colours")
        .or_else(|| root.get("colors"))
        .ok_or_else(|| "scheme.json missing `colours` object".to_owned())?;

    let hex = |key: &str, alpha: u8, fallback: [u8; 4]| -> [u8; 4] {
        colours
            .get(key)
            .and_then(serde_json::Value::as_str)
            .and_then(|s| parse_hex_rgb_bgra(s, alpha))
            .unwrap_or(fallback)
    };

    let accent = hex("primary", 255, [255, 197, 180, 255]);
    let accent_secondary = hex("tertiary", 255, hex("secondary", 255, accent));
    let bar_tint = hex("surface", 218, [24, 19, 18, 218]);
    let surface = hex("surfaceContainer", 232, [37, 31, 30, 232]);
    let raised = hex("surfaceContainerHigh", 246, [47, 42, 40, 246]);
    let border = hex("outline", 56, [154, 144, 143, 56]);
    let hover_border = hex("primary", 128, [accent[0], accent[1], accent[2], 128]);
    let primary = hex("onSurface", 255, [233, 226, 227, 255]);
    let secondary = hex("onSurfaceVariant", 255, [208, 198, 197, 255]);
    let selection = hex("primaryContainer", 240, [120, 68, 51, 240]);
    let on_accent = hex("onPrimary", 255, [96, 45, 27, 255]);
    let (red, on_red) = if light {
        (schemes::DANGER_LIGHT, schemes::ON_DANGER_LIGHT)
    } else {
        (schemes::DANGER_DARK, schemes::ON_DANGER_DARK)
    };

    Ok(ImportedScheme {
        light,
        bar_tint,
        surface,
        raised,
        border,
        hover_border,
        primary,
        secondary,
        accent,
        accent_secondary,
        selection,
        on_accent,
        danger: hex("error", 255, red),
        on_danger: hex("onError", 255, on_red),
    })
}

/// Merges two imports (`overlay` wins on any `Some(...)`, rules/binds append).
pub fn merge_imports(mut base: DotfileImport, overlay: DotfileImport) -> DotfileImport {
    macro_rules! take_opt {
        ($field:ident) => {
            if overlay.$field.is_some() {
                base.$field = overlay.$field;
            }
        };
    }
    take_opt!(gaps_in);
    take_opt!(gaps_out);
    take_opt!(single_gaps_out);
    take_opt!(maximized_gaps_out);
    take_opt!(gaps_workspaces);
    take_opt!(focus_on_close_cursor);
    take_opt!(focus_follows_mouse);
    take_opt!(focus_ends_maximized);
    take_opt!(new_is_master);
    take_opt!(new_on_top);
    take_opt!(auto_group);
    take_opt!(workspace_back_and_forth);
    take_opt!(resize_on_border);
    take_opt!(groupbar);
    take_opt!(group_borders);
    take_opt!(border_width);
    take_opt!(border_radius);
    take_opt!(frame_thickness);
    take_opt!(frame_rounding);
    take_opt!(transparency);
    take_opt!(fonts);
    take_opt!(space_scale);
    take_opt!(show_over_fullscreen);
    take_opt!(active_border_colors);
    take_opt!(inactive_border_color);
    for (base, overlay) in base.window_opacity.iter_mut().zip(overlay.window_opacity) {
        *base = overlay.or(*base);
    }
    take_opt!(blur_enabled);
    take_opt!(blur_size);
    take_opt!(blur_passes);
    take_opt!(default_layout);
    take_opt!(default_split_ratio);
    take_opt!(no_gaps_when_only);
    take_opt!(minimal_animations);
    take_opt!(motion_scale);
    if !overlay.animations.is_empty() {
        base.animations = overlay.animations;
    }
    take_opt!(workspace_count);
    take_opt!(bar_status_icons);
    take_opt!(desktop_clock);
    take_opt!(visualiser);
    take_opt!(hover_panels);
    take_opt!(bar_scroll);
    take_opt!(bar_clock);
    take_opt!(status_toasts);
    take_opt!(osd_microphone);
    take_opt!(workspace_windows);
    take_opt!(launcher_max_shown);
    take_opt!(shell_details);
    take_opt!(launcher_item_size);
    take_opt!(launcher_actions);
    take_opt!(terminal);
    take_opt!(modifier);
    take_opt!(scheme);
    base.rules.extend(overlay.rules);
    for bind in overlay.keybinds {
        push_unique_keybind(&mut base.keybinds, bind);
    }
    for cmd in overlay.exec_once {
        if !base.exec_once.iter().any(|e| e == &cmd) {
            base.exec_once.push(cmd);
        }
    }
    base.notes.extend(overlay.notes);
    base.coverage.extend(overlay.coverage);
    base
}

/// Parameters exported into a Linux-compatible `hyprland.conf`.
#[derive(Clone, Debug)]
pub struct HyprExport<'a> {
    pub gaps_in: i32,
    pub gaps_out: i32,
    pub border_width: u32,
    pub border_radius: u32,
    pub layout: LayoutMode,
    pub split_ratio: f32,
    pub no_gaps_when_only: bool,
    pub minimal_animations: bool,
    pub animations: &'a Animations,
    pub terminal: &'a str,
    pub active_colors: Option<([u8; 4], [u8; 4])>,
    pub inactive_color: Option<[u8; 4]>,
    pub window_opacity: WindowAlphas,
    pub window_blur: WindowBlur,
    pub rules: &'a [WindowRule],
}

/// Generates a clean, Linux-compatible `hyprland.conf` snippet from Termielle's WM settings.
pub fn export_hyprland_conf(params: &HyprExport<'_>) -> String {
    let mut out = String::new();
    out.push_str("# Exported by Termielle (compatible with Hyprland + Caelestia)\n");
    out.push_str("$mainMod = SUPER\n");
    out.push_str(&format!("$terminal = {}\n\n", params.terminal));

    out.push_str("general {\n");
    out.push_str(&format!("    gaps_in = {}\n", (params.gaps_in / 2).max(0)));
    out.push_str(&format!("    gaps_out = {}\n", params.gaps_out));
    out.push_str(&format!("    border_size = {}\n", params.border_width));
    let layout_name = match params.layout {
        LayoutMode::Master => "master",
        LayoutMode::Dwindle | LayoutMode::Monocle => "dwindle",
    };
    out.push_str(&format!("    layout = {layout_name}\n"));
    if let Some((c1, c2)) = params.active_colors {
        out.push_str(&format!(
            "    col.active_border = {} {} 45deg\n",
            bgra_to_hypr_rgba(c1),
            bgra_to_hypr_rgba(c2)
        ));
    }
    if let Some(color) = params.inactive_color {
        out.push_str(&format!(
            "    col.inactive_border = {}\n",
            bgra_to_hypr_rgba(color)
        ));
    }
    out.push_str("}\n\n");

    out.push_str("decoration {\n");
    out.push_str(&format!("    rounding = {}\n", params.border_radius));
    for (state, alpha) in ["active", "inactive", "fullscreen"]
        .iter()
        .zip(params.window_opacity)
    {
        out.push_str(&format!(
            "    {state}_opacity = {:.3}\n",
            f32::from(alpha) / 255.0
        ));
    }
    let blur = params.window_blur;
    out.push_str(&format!(
        "    blur {{\n        enabled = {}\n        size = {}\n        passes = {}\n    }}\n",
        blur.enabled, blur.size, blur.passes
    ));
    out.push_str("}\n\n");

    out.push_str("animations {\n");
    out.push_str(&format!("    enabled = {}\n", !params.minimal_animations));
    out.push_str(&params.animations.to_conf());
    out.push_str("}\n\n");

    out.push_str("dwindle {\n");
    out.push_str(&format!(
        "    default_split_ratio = {:.2}\n",
        params.split_ratio * 2.0
    ));
    out.push_str(&format!(
        "    no_gaps_when_only = {}\n",
        u8::from(params.no_gaps_when_only)
    ));
    out.push_str("}\n\n");

    out.push_str("# Core Hyprland bindings\n");
    out.push_str("bind = $mainMod, Return, exec, $terminal\n");
    out.push_str("bind = $mainMod, Q, killactive,\n");
    out.push_str("bind = $mainMod, F, togglefloating,\n");
    out.push_str("bind = $mainMod, M, fullscreen, 1\n");
    out.push_str("bind = $mainMod, V, togglesplit,\n");
    out.push_str("bind = $mainMod, H, movefocus, l\n");
    out.push_str("bind = $mainMod, J, movefocus, d\n");
    out.push_str("bind = $mainMod, K, movefocus, u\n");
    out.push_str("bind = $mainMod, L, movefocus, r\n");
    out.push_str("bind = $mainMod SHIFT, H, swapwindow, l\n");
    out.push_str("bind = $mainMod SHIFT, J, swapwindow, d\n");
    out.push_str("bind = $mainMod SHIFT, K, swapwindow, u\n");
    out.push_str("bind = $mainMod SHIFT, L, swapwindow, r\n");
    for ws in 1..=9 {
        out.push_str(&format!("bind = $mainMod, {ws}, workspace, {ws}\n"));
        out.push_str(&format!(
            "bind = $mainMod SHIFT, {ws}, movetoworkspace, {ws}\n"
        ));
    }

    if !params.rules.is_empty() {
        out.push_str("\n# Window rules\n");
        for rule in params.rules {
            let mut conds = Vec::new();
            let not = |negative| if negative { "negative:" } else { "" };
            if let Some(proc_name) = &rule.process {
                let (negative, name) = split_negative(proc_name);
                conds.push(format!("class:{}^({name})$", not(negative)));
            } else if let Some(class) = &rule.class {
                conds.push(format!("class:^({class})$"));
            }
            if let Some(title) = &rule.title_contains {
                let (negative, title) = split_negative(title);
                conds.push(format!("title:{}({title})", not(negative)));
            }
            if let Some(on) = rule.fullscreen {
                conds.push(format!("fullscreen:{}", u8::from(on)));
            }
            if conds.is_empty() && arranges(rule) {
                conds.push("floating:1".to_owned());
            }
            if conds.is_empty() {
                continue;
            }
            let cond_str = conds.join(", ");
            if let Some(action) = rule.action {
                let verb = match action {
                    RuleAction::Float => "float",
                    RuleAction::Tile => "tile",
                    RuleAction::Ignore => "float",
                };
                out.push_str(&format!("windowrulev2 = {verb}, {cond_str}\n"));
            }
            if let Some(ws) = rule.workspace {
                out.push_str(&format!("windowrulev2 = workspace {ws}, {cond_str}\n"));
            }
            if let Some((w, h)) = rule.size {
                out.push_str(&format!(
                    "windowrulev2 = size {} {}, {cond_str}\n",
                    w.to_hypr(),
                    h.to_hypr()
                ));
            }
            if let Some((x, y)) = rule.position {
                out.push_str(&format!(
                    "windowrulev2 = move {} {}, {cond_str}\n",
                    x.to_hypr(),
                    y.to_hypr()
                ));
            }
            if rule.center {
                out.push_str(&format!("windowrulev2 = center 1, {cond_str}\n"));
            }
            if rule.pin {
                out.push_str(&format!("windowrulev2 = pin, {cond_str}\n"));
            }
            if let Some(opacity) = rule.opacity {
                let values = opacity.map(|a| {
                    let replace = if a.replace { " override" } else { "" };
                    format!("{:.3}{replace}", f32::from(a.value) / 255.0)
                });
                out.push_str(&format!(
                    "windowrulev2 = opacity {}, {cond_str}\n",
                    values.join(" ")
                ));
            }
            if let Some(on) = rule.opaque {
                out.push_str(&format!("windowrulev2 = opaque {on}, {cond_str}\n"));
            }
            if let Some(on) = rule.no_blur {
                out.push_str(&format!("windowrulev2 = no_blur {on}, {cond_str}\n"));
            }
            if let Some(radius) = rule.rounding {
                out.push_str(&format!("windowrulev2 = rounding {radius}, {cond_str}\n"));
            }
            if let Some(mode) = rule.idle_inhibit {
                let mode = mode.to_hypr();
                out.push_str(&format!("windowrulev2 = idle_inhibit {mode}, {cond_str}\n"));
            }
            if let Some(on) = rule.keep_aspect_ratio {
                out.push_str(&format!(
                    "windowrulev2 = keep_aspect_ratio {on}, {cond_str}\n"
                ));
            }
        }
    }

    out
}

/// Generates a Caelestia-compatible `shell.json` from Termielle settings.
pub fn export_caelestia_shell_json(
    frame_thickness: u32,
    frame_rounding: u32,
    status_icons: &[String],
    workspace_count: u8,
    motion_scale: f32,
    terminal: &str,
) -> String {
    let obj = serde_json::json!({
        "appearance": {
            "anim": {
                "durations": {
                    "scale": motion_scale
                }
            }
        },
        "border": {
            "thickness": frame_thickness,
            "rounding": frame_rounding
        },
        "bar": {
            "persistent": true,
            "workspaces": {
                "shown": workspace_count,
                "activeIndicator": true,
                "occupiedBg": true
            },
            "statusIcons": status_icons
                .iter()
                .map(|id| serde_json::json!({ "id": id, "enabled": true }))
                .collect::<Vec<_>>()
        },
        "general": {
            "apps": {
                "terminal": [terminal]
            }
        }
    });
    serde_json::to_string_pretty(&obj).unwrap_or_else(|_| "{}".into())
}

// ---- Helpers --------------------------------------------------------------

fn strip_hypr_comment(line: &str) -> &str {
    // Hyprland uses `#` for comments (`##` escapes literal `#`, but not at the
    // start of a line).
    if line.trim_start().starts_with('#') {
        return "";
    }
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'#' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'#' {
                i += 2;
                continue;
            }
            return &line[..i];
        }
        i += 1;
    }
    line
}

fn expand_vars(input: &str, vars: &HashMap<String, String>) -> String {
    // Replace longest variable names first so `$mainModShift` beats `$mainMod`.
    let mut keys: Vec<&String> = vars.keys().collect();
    keys.sort_by_key(|k| std::cmp::Reverse(k.len()));
    let mut out = input.to_owned();
    for key in keys {
        let needle = format!("${key}");
        if out.contains(&needle) {
            out = out.replace(&needle, &vars[key]);
        }
    }
    out
}

fn resolve_source_path(raw: &str, base_dir: &Path, vars: &HashMap<String, String>) -> PathBuf {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
    let expanded = expand_vars(&trimmed.replace("${", "$").replace('}', ""), vars);
    if let Some(rest) = expanded
        .strip_prefix("~/")
        .or_else(|| expanded.strip_prefix("~\\"))
    {
        if let Some(home) = vars.get("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    let p = PathBuf::from(&expanded);
    if p.is_absolute() { p } else { base_dir.join(p) }
}

/// The files a `source` path names: itself, or the matches when its last
/// part has `*` wildcards (Hyprland allows `source = conf.d/*.conf`).
fn expand_source_glob(target: &Path) -> Vec<PathBuf> {
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !name.contains('*') {
        return if target.is_file() {
            vec![target.to_path_buf()]
        } else {
            Vec::new()
        };
    }
    let Some(dir) = target.parent() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| wildcard_match(&name, &n.to_string_lossy()))
        })
        .collect();
    files.sort();
    files
}

/// `*` matches any run of characters; everything else matches itself.
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    for (i, part) in parts.iter().enumerate() {
        if i + 1 == parts.len() {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.is_empty()
}

/// Reads `workspace = <selector>, <rules>`. Built so far: the outer gap of a
/// workspace with a single tiled or a maximized window.
fn add_workspace_rule(val: &str, out: &mut DotfileImport) -> Option<(Group, String)> {
    let yet = |why: &str| Some((Group::Yet, why.to_owned()));
    let (selector, rules) = val.split_once(',').unwrap_or((val, ""));
    // The scratchpads never tile, so leaving them out changes nothing.
    let selector = selector.replace(' ', "").replace("s[false]", "");
    let gap = match selector.as_str() {
        "w[t1]" | "w[tv1]" | "w[vt1]" | "w[tg1]" | "w[gt1]" | "w[tvg1]" => &mut out.single_gaps_out,
        "f[1]" => &mut out.maximized_gaps_out,
        _ => return yet("rules for these workspaces aren't built yet"),
    };
    let mut others = false;
    for rule in rules.split(',') {
        match rule.split_once(':').map(|(k, v)| (k.trim(), v)) {
            Some(("gapsout", v)) => match parse_first_i32(v) {
                Some(v) => *gap = Some(v.clamp(0, 96)),
                None => return Some((Group::Yet, format!("`{}` isn't a gap", v.trim()))),
            },
            // One window has nothing to keep a gap from.
            Some(("gapsin", _)) => {}
            _ => others = true,
        }
    }
    others.then(|| (Group::Yet, "only its gaps are used".to_owned()))
}

pub(crate) fn parse_first_i32(val: &str) -> Option<i32> {
    val.split(|c: char| c.is_whitespace() || c == ',')
        .find(|tok| !tok.is_empty())
        .and_then(|tok| tok.parse::<i32>().ok())
}

pub(crate) fn parse_hypr_bool(val: &str) -> Option<bool> {
    match val.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Parses `rgba(rrggbbaa)`, `rgb(rrggbb)`, or `0xAARRGGBB` into BGRA `[b, g, r, a]`.
pub fn parse_hypr_color_bgra(token: &str) -> Option<[u8; 4]> {
    let tok = token.trim();
    if let Some(inner) = tok.strip_prefix("rgba(").and_then(|s| s.strip_suffix(')')) {
        let hex = inner.trim().trim_start_matches('#');
        if hex.len() == 8 {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
            return Some([b, g, r, a]);
        }
    }
    if let Some(inner) = tok.strip_prefix("rgb(").and_then(|s| s.strip_suffix(')')) {
        return parse_hex_rgb_bgra(inner, 255);
    }
    if let Some(hex) = tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X")) {
        if hex.len() == 8 {
            let a = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let r = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let g = u8::from_str_radix(&hex[4..6], 16).ok()?;
            let b = u8::from_str_radix(&hex[6..8], 16).ok()?;
            return Some([b, g, r, a]);
        }
    }
    None
}

fn parse_hex_rgb_bgra(raw: &str, alpha: u8) -> Option<[u8; 4]> {
    let hex = raw.trim().trim_start_matches('#');
    if hex.len() < 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    let a = if hex.len() == 8 {
        u8::from_str_radix(&hex[6..8], 16).ok()?
    } else {
        alpha
    };
    Some([b, g, r, a])
}

fn bgra_to_hypr_rgba(bgra: [u8; 4]) -> String {
    format!(
        "rgba({:02x}{:02x}{:02x}{:02x})",
        bgra[2], bgra[1], bgra[0], bgra[3]
    )
}

/// Adds a bind. Two in a row on one chord both run, as in Hyprland (Caelestia
/// resizes and then centres). One further down (e.g. in `hypr-user.conf`)
/// replaces the earlier ones: people expect their file to win.
fn push_unique_keybind(list: &mut Vec<Keybind>, bind: Keybind) {
    let chord = canonical_chord(&bind.modifiers, &bind.key);
    let same = |b: &Keybind| canonical_chord(&b.modifiers, &b.key) == chord;
    if !list.last().is_some_and(same) {
        list.retain(|b| !same(b));
    }
    if list.last() != Some(&bind) {
        list.push(bind);
    }
}

/// Adds the bind on line `val`. With Super remapped, two chords can end up on
/// the same keys (Super+Shift and Super+Alt are both Win+Alt+Shift): the later
/// one gets them, and a note says so.
fn add_keybind(out: &mut DotfileImport, val: &str, bind: Keybind) -> Option<Skip> {
    let mut fields = val.split(',').map(str::trim);
    let written = canonical_chord(fields.next()?, fields.next()?);
    let chord = canonical_chord(&bind.modifiers, &bind.key);
    let clash = out.written_chords.get(&chord).filter(|w| **w != written);
    if let Some((mods, key)) = clash {
        let name = |mods: &str, key: &str| format!("`{}+{key}`", mods.replace("Win", "Super"));
        let (first, second) = (name(mods, key), name(&written.0, &written.1));
        let same_keys = format!("is on the same keys as {first} here");
        // Whoever presses these to lock the PC must not put it to sleep.
        if bind.action == BindAction::Sleep {
            return Some((Group::Yet, format!("it {same_keys}")));
        }
        out.notes
            .push(format!("{second} {same_keys}; only {second} works"));
        out.keybinds
            .retain(|b| canonical_chord(&b.modifiers, &b.key) != chord);
    }
    out.written_chords.insert(chord, written);
    push_unique_keybind(&mut out.keybinds, bind);
    None
}

/// Normalizes a modifier+key chord (e.g. `"Shift+Alt"`, `"space"`) into canonical
/// order (`"Alt+Shift"`, `"space"`) for collision detection across WM & shell shortcuts.
pub fn canonical_chord(modifiers: &str, key: &str) -> (String, String) {
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut win = false;
    for tok in modifiers.split(|c: char| c.is_whitespace() || c == '+' || c == '_') {
        match tok.trim().to_ascii_uppercase().as_str() {
            "CTRL" | "CONTROL" => ctrl = true,
            "ALT" | "MOD1" => alt = true,
            "SHIFT" => shift = true,
            "WIN" | "SUPER" | "MOD4" | "LOGO" | "META" => win = true,
            _ => {}
        }
    }
    let mut mods = Vec::new();
    if ctrl {
        mods.push("Ctrl");
    }
    if alt {
        mods.push("Alt");
    }
    if shift {
        mods.push("Shift");
    }
    if win {
        mods.push("Win");
    }
    let norm_key = match key.trim().to_ascii_lowercase().as_str() {
        "enter" | "kp_enter" => "return".to_owned(),
        "esc" => "escape".to_owned(),
        ";" => "semicolon".to_owned(),
        "\\" => "backslash".to_owned(),
        "." => "period".to_owned(),
        "/" => "slash".to_owned(),
        "'" => "apostrophe".to_owned(),
        "`" => "grave".to_owned(),
        "[" => "bracketleft".to_owned(),
        "]" => "bracketright".to_owned(),
        other => other.to_owned(),
    };
    (mods.join("+"), norm_key)
}

fn translate_mods(raw: &str, opts: ImportOptions) -> String {
    let mut has_super = false;
    let mut has_alt = false;
    let mut has_shift = false;
    let mut has_ctrl = false;
    for tok in raw.split(|c: char| c.is_whitespace() || c == '+' || c == '_') {
        match tok.trim().to_ascii_uppercase().as_str() {
            "SUPER" | "WIN" | "MOD4" | "LOGO" | "META" => has_super = true,
            "ALT" | "MOD1" => has_alt = true,
            "SHIFT" => has_shift = true,
            "CTRL" | "CONTROL" => has_ctrl = true,
            _ => {}
        }
    }

    let (ctrl, win, alt, shift) = match opts.super_mapping {
        SuperMapping::WinAlt => {
            if has_super && has_alt {
                // Keep `Super+Alt` distinct from `Super` (`Win+Alt`):
                // promote the extra Alt to `Shift` (`Win+Alt+Shift`), or add `Ctrl` if Shift was already set.
                if has_shift {
                    (true, true, true, true)
                } else {
                    (has_ctrl, true, true, true)
                }
            } else if has_super {
                (has_ctrl, true, true, has_shift)
            } else {
                (has_ctrl, false, has_alt, has_shift)
            }
        }
        SuperMapping::Alt => {
            if has_super && has_alt {
                if has_shift {
                    (true, false, true, true)
                } else {
                    (has_ctrl, false, true, true)
                }
            } else {
                (has_ctrl, false, has_super || has_alt, has_shift)
            }
        }
        SuperMapping::CtrlAlt => {
            if has_super && (has_alt || has_ctrl) {
                (true, false, true, true)
            } else if has_super {
                (true, false, true, has_shift)
            } else {
                (has_ctrl, false, has_alt, has_shift)
            }
        }
        SuperMapping::Win => (has_ctrl, has_super, has_alt, has_shift),
    };

    let mut mods: Vec<&'static str> = Vec::new();
    if ctrl {
        mods.push("Ctrl");
    }
    if win {
        mods.push("Win");
    }
    if alt {
        mods.push("Alt");
    }
    if shift {
        mods.push("Shift");
    }
    mods.join("+")
}

fn is_supported_bind_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "super_l" | "super_r" | "mouse_down" | "mouse_up"
    ) {
        return true;
    }
    if lower.len() == 1 && lower.as_bytes()[0].is_ascii_alphanumeric() {
        return true;
    }
    if matches!(
        lower.as_str(),
        "return"
            | "enter"
            | "kp_enter"
            | "space"
            | "tab"
            | "escape"
            | "esc"
            | "backspace"
            | "delete"
            | "left"
            | "right"
            | "up"
            | "down"
            | "page_up"
            | "page_down"
            | "prior"
            | "next"
            | "minus"
            | "-"
            | "equal"
            | "plus"
            | "="
            | "+"
            | "semicolon"
            | ";"
            | "comma"
            | ","
            | "backslash"
            | "\\"
            | "period"
            | "."
            | "slash"
            | "/"
            | "apostrophe"
            | "'"
            | "grave"
            | "`"
            | "bracketleft"
            | "["
            | "bracketright"
            | "]"
            | "home"
            | "end"
            | "insert"
            | "print"
    ) {
        return true;
    }
    is_function_key(&lower) || is_numpad_digit(&lower)
}

/// `kp_0`..`kp_9`; Windows sends these only while Num Lock is on.
fn is_numpad_digit(lower: &str) -> bool {
    lower
        .strip_prefix("kp_")
        .is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
}

fn is_function_key(lower: &str) -> bool {
    lower
        .strip_prefix('f')
        .and_then(|n| n.parse::<u32>().ok())
        .is_some_and(|n| (1..=12).contains(&n))
}

/// Keys that may be bound without a modifier: they don't type anything.
fn works_without_modifier(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    lower == "print" || is_function_key(&lower)
}

fn is_reserved_windows_chord(modifiers: &str, key: &str) -> bool {
    let (m, k) = canonical_chord(modifiers, key);
    matches!(
        (m.as_str(), k.as_str()),
        ("Ctrl+Shift", "escape") | ("Ctrl+Alt", "delete") | ("Win", "l") | ("Alt", "f4")
    )
}

fn parse_exact_workspace(arg: &str) -> Option<u8> {
    let trimmed = arg.trim();
    if trimmed.starts_with('+') || trimmed.starts_with('-') {
        return None;
    }
    let ws = trimmed.parse::<u8>().ok()?;
    (1..=crate::MAX_WORKSPACES).contains(&ws).then_some(ws)
}

/// `exact 55% 70%`. Sizes in pixels aren't read.
fn parse_resize_exact(arg: &str) -> Option<BindAction> {
    let mut parts = arg.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("exact") {
        return None;
    }
    let mut percent = || {
        let n = parts.next()?.strip_suffix('%')?.parse::<u8>().ok()?;
        (1..=100).contains(&n).then_some(n)
    };
    Some(BindAction::ResizeExact(percent()?, percent()?))
}

fn parse_resize_active(arg: &str) -> Option<i32> {
    let mut parts = arg.split_whitespace();
    let first = parts.next()?;
    if first.eq_ignore_ascii_case("exact") {
        return None;
    }
    let parse_delta = |tok: &str| -> Option<i32> {
        let stripped = tok.trim().trim_end_matches('%');
        stripped.parse::<i32>().ok()
    };
    let dx = parse_delta(first).unwrap_or(0);
    if dx != 0 {
        return Some(dx.clamp(-40, 40));
    }
    let dy = parts.next().and_then(parse_delta).unwrap_or(0);
    (dy != 0).then(|| dy.clamp(-40, 40))
}

fn strip_exec_wrappers(raw: &str) -> &str {
    let mut s = raw.trim();
    for prefix in ["app2unit -- ", "uwsm app -- ", "uwsm-app -- "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
        }
    }
    s
}

fn is_linux_only_exec(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty()
        || trimmed.contains("&&")
        || trimmed.contains("||")
        || trimmed.contains(';')
        || trimmed.contains("$(")
    {
        return true;
    }
    let exe = trimmed.split_whitespace().next().unwrap_or("");
    let lower = exe.to_ascii_lowercase();
    if [".fish", ".sh", ".py", ".lua"]
        .iter()
        .any(|ext| lower.ends_with(ext))
        || lower.starts_with("/usr/")
        || lower.contains("polkit")
        || lower.starts_with("xdg-desktop-portal")
        || lower.starts_with("dbus-")
    {
        return true;
    }
    let base = Path::new(&lower)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or(lower);
    matches!(
        base.as_str(),
        "caelestia"
            | "qs"
            | "quickshell"
            | "wpctl"
            | "pactl"
            | "amixer"
            | "brightnessctl"
            | "playerctl"
            | "systemctl"
            | "loginctl"
            | "pkill"
            | "killall"
            | "ydotool"
            | "xdotool"
            | "hyprpicker"
            | "hyprctl"
            | "hyprlock"
            | "notify-send"
            | "cliphist"
            | "wl-copy"
            | "wl-paste"
            | "grim"
            | "slurp"
            | "swappy"
            | "sleep"
            | "qps"
            | "gsettings"
            | "gnome-keyring-daemon"
            | "trash-empty"
            | "mpris-proxy"
            | "gammastep"
            | "bash"
            | "sh"
            | "fish"
            | "zsh"
            // Linux desktop parts that Termielle itself stands in for (bar,
            // notifications, wallpaper, idle, tray applets, launchers).
            | "waybar"
            | "swaync"
            | "swaync-client"
            | "mako"
            | "dunst"
            | "hyprpaper"
            | "hypridle"
            | "hyprsunset"
            | "hyprpm"
            | "swww"
            | "swww-daemon"
            | "awww"
            | "awww-daemon"
            | "swaybg"
            | "waypaper"
            | "wallust"
            | "matugen"
            | "wlsunset"
            | "wl-clip-persist"
            | "nm-applet"
            | "nm-tray"
            | "blueman-applet"
            | "udiskie"
            | "easyeffects"
            | "uwsm"
            | "hyde-shell"
            | "ags"
            | "eww"
            | "rofi"
            | "wofi"
            | "fuzzel"
            | "walker"
            | "pypr"
    )
}

/// Snipping Tool's documented launch URIs (`ms-screenclip:`).
const SNIP_SCREENSHOT: &str = "explorer.exe ms-screenclip:";
/// Quoted: explorer.exe ignores this link without quotes.
const SNIP_RECORD: &str = r#"explorer.exe "ms-screenclip://capture/video?user-agent=Termielle""#;

fn parse_exec_bind_action(arg: &str) -> Option<BindAction> {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();

    // Linux lockers lock through the shell's lock screen.
    if lower == "loginctl lock-session" || lower.split_whitespace().next() == Some("hyprlock") {
        return Some(BindAction::Lock);
    }

    if let Some(rest) = lower.strip_prefix("systemctl ") {
        if rest.trim_start().starts_with("suspend") {
            return Some(BindAction::Sleep);
        }
    }
    if lower.ends_with("caelestia resizer pip") {
        return Some(BindAction::PictureInPicture);
    }
    if lower.ends_with("caelestia clipboard -d") {
        return Some(BindAction::DeleteClipboard);
    }
    // `pkill fuzzel || caelestia clipboard`
    if lower.ends_with("caelestia clipboard") {
        return Some(BindAction::OpenClipboard);
    }

    // Caelestia's `wsaction [-g] <dispatcher> N`: workspace N of the current
    // group of ten, or with `-g` group N.
    if lower.contains("wsaction") {
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        if tokens.len() >= 3 {
            let verb = tokens[tokens.len() - 2].to_ascii_lowercase();
            let n = parse_exact_workspace(tokens[tokens.len() - 1])
                .filter(|&n| n <= crate::WORKSPACE_GROUP)?;
            let carry = match verb.as_str() {
                "workspace" => None,
                "movetoworkspace" => Some(true),
                "movetoworkspacesilent" => Some(false),
                _ => return None,
            };
            return Some(BindAction::GroupedWorkspace {
                n,
                group: tokens.contains(&"-g"),
                carry,
            });
        }
        return None;
    }

    // Recognize Caelestia's `caelestia toggle <specialws|sysmon|music|communication|todo>`
    if let Some(rest) = lower.strip_prefix("caelestia toggle ") {
        let name = rest.split_whitespace().next().unwrap_or("special").trim();
        if !name.is_empty() {
            return Some(BindAction::ToggleSpecialWorkspace(name.to_owned()));
        }
    }

    // Caelestia's `caelestia record [-s|-r]` and `caelestia screenshot`: the
    // Windows Snipping Tool, which records or snips a region the user picks.
    if lower.starts_with("caelestia record") {
        return Some(BindAction::Exec(SNIP_RECORD.to_owned()));
    }
    if lower.starts_with("caelestia screenshot") {
        return Some(BindAction::Exec(SNIP_SCREENSHOT.to_owned()));
    }

    // Recognize Caelestia's audio mute chord (`wpctl set-mute @DEFAULT_AUDIO_SINK@ toggle`).
    if lower.contains("wpctl") && lower.contains("set-mute") && lower.contains("audio_sink") {
        return Some(BindAction::AudioToggleMute);
    }

    // Launcher shortcuts (excluding `pkill fuzzel || ...` clipboard/emoji tools).
    if (lower.contains("launcher") && !lower.contains("interrupt"))
        || lower.starts_with("rofi")
        || lower.starts_with("wofi")
        || lower.starts_with("fuzzel")
        || lower.starts_with("anyrun")
    {
        return Some(BindAction::ToggleLauncher);
    }

    let cleaned = strip_exec_wrappers(trimmed);
    if is_linux_only_exec(cleaned) {
        return None;
    }
    Some(BindAction::Exec(cleaned.to_owned()))
}

/// The flag letters after `bind` that change how a bind is read.
#[derive(Clone, Copy, Default)]
struct BindFlags {
    /// `e`: repeats while held.
    repeat: bool,
    /// `d`: a description comes before the dispatcher.
    described: bool,
    /// `m`: the key is held while the mouse moves the window.
    mouse: bool,
}

impl BindFlags {
    /// Reads `binde`, `bindel`, `bindd`... `None` for mouse binds (`m`) and
    /// unknown letters.
    fn parse(letters: &str) -> Option<Self> {
        let mut flags = Self::default();
        for c in letters.chars() {
            match c {
                'e' => flags.repeat = true,
                'd' => flags.described = true,
                // Hyprland's other flags (locked, release, non-consuming...)
                // don't change what the bind does here.
                'l' | 'r' | 'o' | 'n' | 't' | 'i' | 's' | 'p' | 'c' | 'g' | 'u' => {}
                'm' => flags.mouse = true,
                _ => return None,
            }
        }
        Some(flags)
    }
}

/// `Ok(None)` when Termielle already does what the bind asks; `Err` says why
/// the bind isn't used.
fn parse_hypr_bind(
    val: &str,
    opts: ImportOptions,
    flags: Option<BindFlags>,
) -> Result<Option<Keybind>, Skip> {
    let yet = |why: &str| (Group::Yet, why.to_owned());
    let incomplete = || (Group::Unknown, "the bind is incomplete".to_owned());
    // Win on its own opens the launcher only when nothing else was pressed.
    if val.to_ascii_lowercase().contains("launcherinterrupt") {
        return Ok(None);
    }
    let Some(flags) = flags else {
        return Err(yet("Termielle doesn't know this kind of bind"));
    };
    let mut parts = val
        .splitn(if flags.described { 5 } else { 4 }, ',')
        .map(str::trim);
    let mods_raw = parts.next().ok_or_else(incomplete)?;
    let key_raw = parts.next().ok_or_else(incomplete)?;
    if flags.described {
        parts.next().ok_or_else(incomplete)?;
    }
    let dispatcher = parts.next().ok_or_else(incomplete)?.to_ascii_lowercase();
    let arg = parts.next().unwrap_or("").trim();
    if is_built_in_mouse_bind(mods_raw, key_raw, &dispatcher) {
        return Ok(None);
    }
    let key_raw = key_from_code(key_raw).unwrap_or(key_raw);

    if !is_supported_bind_key(key_raw) {
        let key = key_raw.to_ascii_lowercase();
        return Err(if key.starts_with("xf86") {
            let why = "Windows handles the media and brightness keys itself";
            (Group::Windows, why.to_owned())
        } else if key.starts_with("mouse") {
            yet("binds on mouse buttons and sideways scrolling aren't built yet")
        } else {
            yet("binds on this key aren't built yet")
        });
    }
    let modifiers = translate_mods(mods_raw, opts);
    if modifiers.is_empty() && !works_without_modifier(key_raw) {
        return Err(yet(
            "only Print and F1-F12 work without Super, Ctrl, Alt or Shift",
        ));
    }
    if is_reserved_windows_chord(&modifiers, key_raw) {
        let why = "Windows keeps this shortcut for itself";
        return Err((Group::Windows, why.to_owned()));
    }
    let action = match dispatcher.as_str() {
        "movewindow" if flags.mouse => Some(BindAction::HoldDrag { resize: false }),
        "resizewindow" if flags.mouse => Some(BindAction::HoldDrag { resize: true }),
        _ => parse_dispatcher(&dispatcher, arg),
    };
    let Some(action) = action else {
        return Err(match dispatcher.as_str() {
            "exec" | "execr" if arg.contains("caelestia emoji") => {
                let why = "Win+. opens the Windows emoji panel instead";
                (Group::Windows, why.to_owned())
            }
            // Linux commands for things Windows can do as well.
            "exec" | "execr"
                if ["wsaction", "caelestia clipboard", "caelestia resizer"]
                    .iter()
                    .any(|command| arg.contains(command)) =>
            {
                yet("Termielle has no action for this command yet")
            }
            "exec" | "execr" => (Group::Cannot, "it runs a Linux command".to_owned()),
            "global" => yet("Termielle has no such action yet"),
            _ => (
                Group::Yet,
                format!("`{dispatcher}` isn't built for this yet"),
            ),
        });
    };

    Ok(Some(Keybind {
        modifiers,
        key: key_raw.to_owned(),
        action,
        repeat: flags.repeat,
    }))
}

/// Super with a drag, which the mouse hook always handles.
fn is_built_in_mouse_bind(mods: &str, key: &str, dispatcher: &str) -> bool {
    mods.eq_ignore_ascii_case("super")
        && matches!(
            (key.to_ascii_lowercase().as_str(), dispatcher),
            ("mouse:272", "movewindow") | ("mouse:273", "resizewindow")
        )
}

/// The key at an X11 keycode (`code:10` is the `1` key), named as on a US
/// keyboard. Also the number pad's Num Lock-off names (`KP_End`), which
/// Hyprland matches whether Num Lock is on or off.
fn key_from_code(key: &str) -> Option<&'static str> {
    const ROWS: [(usize, &[&str]); 6] = [
        (
            10,
            &[
                "1", "2", "3", "4", "5", "6", "7", "8", "9", "0", "minus", "equal",
            ],
        ),
        (24, &["q", "w", "e", "r", "t", "y", "u", "i", "o", "p"]),
        (38, &["a", "s", "d", "f", "g", "h", "j", "k", "l"]),
        (52, &["z", "x", "c", "v", "b", "n", "m"]),
        (79, &["kp_7", "kp_8", "kp_9"]),
        (83, &["kp_4", "kp_5", "kp_6"]),
    ];
    const NUMPAD: [(&str, &str); 10] = [
        ("kp_insert", "kp_0"),
        ("kp_end", "kp_1"),
        ("kp_down", "kp_2"),
        ("kp_next", "kp_3"),
        ("kp_left", "kp_4"),
        ("kp_begin", "kp_5"),
        ("kp_right", "kp_6"),
        ("kp_home", "kp_7"),
        ("kp_up", "kp_8"),
        ("kp_prior", "kp_9"),
    ];
    let lower = key.trim().to_ascii_lowercase();
    if let Some((_, digit)) = NUMPAD.iter().find(|(name, _)| *name == lower) {
        return Some(digit);
    }
    let code: usize = lower.strip_prefix("code:")?.trim().parse().ok()?;
    match code {
        87 => Some("kp_1"),
        88 => Some("kp_2"),
        89 => Some("kp_3"),
        90 => Some("kp_0"),
        _ => ROWS
            .iter()
            .find_map(|(first, keys)| keys.get(code.checked_sub(*first)?).copied()),
    }
}

/// Maps a Hyprland dispatcher and its argument (`movetoworkspace`, `+1`) to a
/// WM action. Used for binds and `--ctl dispatch`.
pub fn parse_dispatcher(dispatcher: &str, arg: &str) -> Option<BindAction> {
    let dispatcher = dispatcher.trim().to_ascii_lowercase();
    let arg = arg.trim();
    let action = match dispatcher.as_str() {
        "movefocus" => BindAction::Focus(Direction::parse(arg)?),
        "movewindow" if arg.to_ascii_lowercase().starts_with("mon:") => {
            BindAction::MoveWindowToMonitor(Direction::parse(&arg[4..])?)
        }
        "swapwindow" | "movewindow" => BindAction::Swap(Direction::parse(arg)?),
        "movecurrentworkspacetomonitor" => {
            BindAction::MoveWorkspaceToMonitor(Direction::parse(arg)?)
        }
        // Only by address: Windows class and title matching differ from Wayland's.
        "focuswindow" => {
            let hex = arg
                .strip_prefix("address:")?
                .trim()
                .trim_start_matches("0x");
            BindAction::FocusWindow(WindowId(isize::from_str_radix(hex, 16).ok()?))
        }
        "focusmonitor" => BindAction::FocusMonitor(Direction::parse(arg)?),
        "workspace" => {
            // Caelestia's scratchpad keys focus `special:<name>` to show it
            // and again to hide it, which is a toggle.
            if let Some(sp) = parse_special_workspace_arg(arg) {
                BindAction::ToggleSpecialWorkspace(sp)
            } else if let Some(ws) = parse_exact_workspace(arg) {
                BindAction::Workspace(ws)
            } else if let Some(place) = WorkspacePlace::parse(arg) {
                BindAction::WorkspacePlace { place, carry: None }
            } else {
                BindAction::WorkspaceRelative(parse_relative_workspace(arg)?)
            }
        }
        "movetoworkspace" | "movetoworkspacesilent" => {
            // Hyprland follows the window unless the dispatcher is `...silent`.
            let silent = dispatcher == "movetoworkspacesilent";
            if let Some(sp) = parse_special_workspace_arg(arg) {
                BindAction::MoveToSpecialWorkspace(sp)
            } else if let Some(ws) = parse_exact_workspace(arg) {
                if silent {
                    BindAction::MoveToWorkspaceSilent(ws)
                } else {
                    BindAction::MoveToWorkspace(ws)
                }
            } else if let Some(place) = WorkspacePlace::parse(arg) {
                BindAction::WorkspacePlace {
                    place,
                    carry: Some(!silent),
                }
            } else if matches!(
                arg.trim().to_ascii_lowercase().as_str(),
                "e+0" | "e-0" | "+0"
            ) {
                // The current workspace: takes a window out of a scratchpad.
                BindAction::MoveToWorkspaceRelative(0)
            } else {
                let delta = parse_relative_workspace(arg)?;
                if silent {
                    BindAction::MoveToWorkspaceRelativeSilent(delta)
                } else {
                    BindAction::MoveToWorkspaceRelative(delta)
                }
            }
        }
        "cyclenext" => {
            let delta = if arg.to_ascii_lowercase().contains("prev") {
                -1
            } else {
                1
            };
            BindAction::CycleWindow(delta)
        }
        "togglegroup" => BindAction::ToggleGroup,
        "lockactivegroup" => BindAction::LockGroup(match arg.trim() {
            "lock" => Some(true),
            "unlock" => Some(false),
            _ => None,
        }),
        "moveoutofgroup" => BindAction::Ungroup,
        "moveintogroup" => BindAction::MoveIntoGroup(Direction::parse(arg)?),
        "changegroupactive" => {
            let delta = if arg.eq_ignore_ascii_case("b") || arg.eq_ignore_ascii_case("prev") {
                -1
            } else {
                1
            };
            BindAction::CycleGroup(delta)
        }
        "togglespecialworkspace" => {
            let name = parse_special_workspace_arg(arg).unwrap_or_else(|| {
                let t = arg.trim();
                if t.is_empty() {
                    "special".to_owned()
                } else {
                    t.to_ascii_lowercase()
                }
            });
            BindAction::ToggleSpecialWorkspace(name)
        }
        "togglefloating" => BindAction::ToggleFloat,
        "centerwindow" => BindAction::CenterWindow,
        "pin" => BindAction::Pin,
        "fullscreen" => BindAction::ToggleMonocle,
        "togglesplit" => BindAction::ToggleSplit,
        "layoutmsg" => parse_layout_message(arg)?,
        "killactive" => BindAction::CloseActive,
        "exec" | "execr" => parse_exec_bind_action(arg)?,
        "global"
            if arg.to_ascii_lowercase().contains("launcher")
                && !arg.to_ascii_lowercase().contains("interrupt") =>
        {
            BindAction::ToggleLauncher
        }
        "global" if arg.to_ascii_lowercase().contains("showall") => BindAction::ToggleDashboard,
        "global" if arg.to_ascii_lowercase().contains("session") => BindAction::ToggleSession,
        "global" if arg.trim().eq_ignore_ascii_case("caelestia:lock") => BindAction::Lock,
        "global" if arg.to_ascii_lowercase().contains("sidebar") => BindAction::ToggleSidebar,
        "global" if arg.to_ascii_lowercase().contains("clearnotifs") => BindAction::ClearNotifs,
        "global" if arg.to_ascii_lowercase().contains("mediatoggle") => BindAction::MediaToggle,
        "global" if arg.to_ascii_lowercase().contains("brightnessup") => BindAction::Brightness(10),
        "global" if arg.to_ascii_lowercase().contains("brightnessdown") => {
            BindAction::Brightness(-10)
        }
        // Caelestia's region screenshot: the Windows snipping overlay.
        "global" if arg.to_ascii_lowercase().contains("screenshot") => {
            BindAction::Exec(SNIP_SCREENSHOT.to_owned())
        }
        "global" if arg.to_ascii_lowercase().contains("medianext") => BindAction::MediaNext,
        "global" if arg.to_ascii_lowercase().contains("mediaprev") => BindAction::MediaPrev,
        "splitratio" => {
            let delta = arg.parse::<f32>().ok()?;
            BindAction::Resize((delta * 100.0).round() as i32)
        }
        "resizeactive" => match parse_resize_exact(arg) {
            Some(exact) => exact,
            None => BindAction::Resize(parse_resize_active(arg)?),
        },
        _ => return None,
    };
    Some(action)
}

/// Reads the argument of `layoutmsg`.
fn parse_layout_message(message: &str) -> Option<BindAction> {
    let (command, arg) = message.split_once(' ').unwrap_or((message, ""));
    let arg = arg.trim();
    Some(match command {
        "togglesplit" | "splitratio" => parse_dispatcher(command, arg)?,
        "cyclenext" => BindAction::CycleWindow(1),
        "cycleprev" => BindAction::CycleWindow(-1),
        "swapwithmaster" => {
            let ignore_master = match arg {
                "" | "auto" => false,
                "ignoremaster" | "auto ignoremaster" => true,
                _ => return None,
            };
            BindAction::Master(MasterCommand::Swap { ignore_master })
        }
        "focusmaster" if matches!(arg, "" | "auto") => BindAction::Master(MasterCommand::Focus),
        "swapnext" => BindAction::Master(MasterCommand::SwapNext(1)),
        "swapprev" => BindAction::Master(MasterCommand::SwapNext(-1)),
        "addmaster" => BindAction::Master(MasterCommand::Add),
        "removemaster" => BindAction::Master(MasterCommand::Remove),
        _ => return None,
    })
}

/// A window rule as read, before rules on tags are resolved.
#[derive(Clone, Debug, Default, PartialEq)]
struct ParsedRule {
    /// (`class` | `title`, pattern): the window must match all of them.
    conds: Vec<(&'static str, String)>,
    /// Matches the windows other rules tag with this.
    tag: Option<String>,
    /// The tag this rule gives the windows it matches.
    adds_tag: Option<String>,
    /// Only the effect fields are set.
    effect: WindowRule,
}

/// What [`parse_window_rule`] ignores in a rule for XWayland windows: all of it.
const ONLY_XWAYLAND: &str = "xwayland";

/// Reads one window rule, in any of Hyprland's forms: `float, ^(kitty)$`,
/// `float, class:^(kitty)$, title:x` or `match:class kitty, float on, size
/// 800 600`. `Ok(None)` when it does nothing Termielle acts on; `Err` when it
/// has a condition Termielle can't check: such a rule is dropped, since
/// leaving the condition out would apply it to windows it doesn't name.
/// Effects it can't apply are added to `ignored`.
fn parse_window_rule(
    val: &str,
    v2: bool,
    ignored: &mut Vec<String>,
) -> Result<Option<ParsedRule>, String> {
    let mut rule = ParsedRule::default();
    // Why the rule can't be applied safely, reported only if it acts.
    let mut unsupported: Option<String> = None;
    let mut effects: Vec<&str> = Vec::new();
    let mut bare: Vec<&str> = Vec::new();
    let mut floating = None;
    for part in val.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        // `match:class a match:title b` holds two conditions in one part.
        let mut rest = part;
        let mut pieces = Vec::new();
        while let Some(at) = rest.get(1..).and_then(|r| r.find(" match:")).map(|i| i + 1) {
            pieces.push(rest[..at].trim());
            rest = &rest[at..];
        }
        pieces.push(rest.trim());
        for piece in pieces {
            let first = piece.split_whitespace().next().unwrap_or("");
            if !first.contains(':') || first.starts_with("special:") {
                effects.push(piece);
                bare.push(piece);
                continue;
            }
            let (key, value) = match piece.strip_prefix("match:") {
                Some(m) => m
                    .split_once(char::is_whitespace)
                    .map_or((m, ""), |(k, v)| (k, v.trim())),
                None => piece
                    .split_once(':')
                    .map_or((piece, ""), |(k, v)| (k, v.trim())),
            };
            let (negative, pattern) = split_negative(value);
            // One that can't be read would match every window.
            if negative && regex_lite::Regex::new(pattern).is_err() {
                unsupported = Some("a pattern it can't read".to_owned());
                continue;
            }
            let not = if negative { "negative:" } else { "" };
            match key.to_ascii_lowercase().replace('_', "").as_str() {
                "class" | "initialclass" => {
                    let name = clean_regex_atom(pattern);
                    rule.conds.push(("class", format!("{not}{name}")));
                }
                // Hyprland matches the whole title; the rule matcher looks
                // for a title pattern anywhere, so anchor it.
                "title" | "initialtitle" => rule
                    .conds
                    .push(("title", format!("{not}^(?:{})$", pattern.trim()))),
                "tag" => rule.tag = Some(value.trim_start_matches('+').to_owned()),
                "fullscreen" if parse_hypr_bool(value).is_some() => {
                    rule.effect.fullscreen = parse_hypr_bool(value);
                }
                "float" | "floating" if parse_hypr_bool(value).is_some() => {
                    floating = parse_hypr_bool(value);
                }
                "xwayland" if parse_hypr_bool(value).is_some() => {
                    if parse_hypr_bool(value) == Some(true) {
                        ignored.push(ONLY_XWAYLAND.to_owned());
                        return Ok(None);
                    }
                }
                other => unsupported = Some(format!("a match on `{other}`")),
            }
        }
    }
    // The oldest form, `windowrule = float, ^(kitty)$`, names the window
    // with a bare pattern after the effect.
    if !v2 && rule.conds.is_empty() && rule.tag.is_none() && bare.len() >= 2 {
        rule.conds.push(("class", clean_regex_atom(bare[1])));
        effects.truncate(1);
    }
    for effect in effects {
        let lower = effect.to_ascii_lowercase();
        let mut words = lower.split_whitespace();
        let Some(name) = words.next() else { continue };
        let args: Vec<&str> = words.collect();
        // `center`, `center on`, `pin true`: on unless the argument turns it off.
        let flag = !matches!(args.first(), Some(&("0" | "false" | "off" | "no")));
        let pair = || {
            Some((
                RuleLen::parse(args.first()?)?,
                RuleLen::parse(args.get(1)?)?,
            ))
        };
        let e = &mut rule.effect;
        match name {
            "float" if flag => e.action = Some(RuleAction::Float),
            "tile" if flag => e.action = Some(RuleAction::Tile),
            "workspace" => {
                if let Some(first) = args.first() {
                    match parse_special_workspace_arg(first) {
                        Some(sp) => e.special_workspace = Some(sp),
                        None => e.workspace = parse_exact_workspace(first),
                    }
                    if e.special_workspace.is_none() && e.workspace.is_none() {
                        ignored.push(format!("workspace {first}"));
                    }
                }
            }
            "size" => e.size = pair(),
            "move" => e.position = pair(),
            "center" => e.center = flag,
            "pin" => e.pin = flag,
            // Rules can only add tags here; removing one needs the live state.
            "tag" => {
                rule.adds_tag = effect
                    .split_whitespace()
                    .nth(1)
                    .and_then(|t| t.strip_prefix('+'))
                    .map(str::to_owned)
            }
            // Windows open like that anyway.
            "fullscreen" | "maximize" if !flag => {}
            "opaque" => e.opaque = Some(flag),
            "no_blur" | "noblur" => e.no_blur = Some(flag),
            "keep_aspect_ratio" | "keepaspectratio" => e.keep_aspect_ratio = Some(flag),
            "idle_inhibit" | "idleinhibit" => {
                e.idle_inhibit = args.first().and_then(|v| IdleInhibit::parse(v));
                if e.idle_inhibit.is_none() {
                    ignored.push(lower.clone());
                }
            }
            "rounding" => {
                e.rounding = args.first().and_then(|v| v.parse().ok());
                if e.rounding.is_none() {
                    ignored.push(lower.clone());
                }
            }
            "opacity" => {
                e.opacity = parse_opacity(&args);
                if e.opacity.is_none() {
                    ignored.push(lower.clone());
                }
            }
            // Animations and the like don't move windows.
            other => ignored.push(other.to_owned()),
        }
    }
    let acts = has_effect(&rule.effect) || rule.adds_tag.is_some();
    // Windows change this all the time, and only opacity and keeping the
    // screen on are kept up with it.
    let fullscreen = rule.effect.fullscreen.is_some();
    let kept_up = WindowRule {
        idle_inhibit: rule.effect.idle_inhibit.filter(|mode| {
            rule.effect.fullscreen != Some(true)
                || !matches!(mode, IdleInhibit::Always | IdleInhibit::Fullscreen)
        }),
        ..rule.effect.clone()
    };
    if fullscreen && (arranges(&kept_up) || kept_up.no_blur.is_some() || rule.adds_tag.is_some()) {
        unsupported = Some("a match on `fullscreen`".to_owned());
    }
    // `size`, `move`, `center`, `pin` and `keep_aspect_ratio` act on floating
    // windows alone, so there this condition says nothing new.
    let implied = floating == Some(true)
        && rule.adds_tag.is_none()
        && !has_effect(&WindowRule {
            size: None,
            position: None,
            center: false,
            pin: false,
            keep_aspect_ratio: None,
            ..rule.effect.clone()
        });
    if floating.is_some() && !implied {
        unsupported = Some("a match on `float`".to_owned());
    }
    if let (true, Some(why)) = (acts, unsupported) {
        return Err(format!("skipped window rule with {why}: {val}"));
    }
    let names_windows = !rule.conds.is_empty() || rule.tag.is_some() || fullscreen || implied;
    Ok((acts && names_windows).then_some(rule))
}

/// An opacity between 0 and 1, as 0 to 255.
fn parse_alpha(val: &str) -> Option<u8> {
    let v: f32 = val.trim().parse().ok()?;
    v.is_finite()
        .then(|| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
}

/// `opacity A [override] [B [override] [C [override]]]`: focused, not focused
/// and fullscreen. One value serves all three.
fn parse_opacity(args: &[&str]) -> Option<[Alpha; 3]> {
    let mut out = [Alpha {
        value: 255,
        replace: false,
    }; 3];
    let mut count = 0usize;
    for arg in args {
        if *arg == "override" {
            out.get_mut(count.checked_sub(1)?)?.replace = true;
        } else {
            out.get_mut(count)?.value = parse_alpha(arg)?;
            count += 1;
        }
    }
    match count {
        0 => None,
        1 => Some([out[0]; 3]),
        _ => Some(out),
    }
}

fn has_effect(r: &WindowRule) -> bool {
    arranges(r)
        || r.opacity.is_some()
        || r.opaque.is_some()
        || r.no_blur.is_some()
        || r.rounding.is_some()
}

/// Whether the rule does more than change how opaque a window is.
fn arranges(r: &WindowRule) -> bool {
    r.action.is_some()
        || r.workspace.is_some()
        || r.special_workspace.is_some()
        || r.size.is_some()
        || r.position.is_some()
        || r.center
        || r.pin
        || r.idle_inhibit.is_some()
        || r.keep_aspect_ratio.is_some()
}

/// Turns parsed rules into window rules. A rule on a tag applies to each
/// window pattern that rules tag with it; Hyprland tags windows as they
/// appear, which these patterns describe.
fn resolve_rules(parsed: Vec<ParsedRule>, notes: &mut Vec<String>) -> Vec<WindowRule> {
    let mut taggers: HashMap<String, Vec<Vec<(&'static str, String)>>> = HashMap::new();
    for p in &parsed {
        if let (Some(tag), None) = (&p.adds_tag, &p.tag) {
            taggers
                .entry(tag.clone())
                .or_default()
                .push(p.conds.clone());
        }
    }
    let mut out = Vec::new();
    for p in parsed.into_iter().filter(|p| has_effect(&p.effect)) {
        let sets: Vec<Vec<(&'static str, String)>> = match &p.tag {
            None => vec![p.conds.clone()],
            Some(tag) => {
                let Some(found) = taggers.get(tag) else {
                    notes.push(format!(
                        "skipped window rule on tag `{tag}`, which no rule gives"
                    ));
                    continue;
                };
                found
                    .iter()
                    .filter_map(|t| merge_conds(t, &p.conds))
                    .collect()
            }
        };
        for conds in sets {
            let mut rule = p.effect.clone();
            for (key, pattern) in conds {
                match key {
                    "class" => rule.process = Some(pattern),
                    _ => rule.title_contains = Some(pattern),
                }
            }
            out.push(rule);
        }
    }
    out
}

/// Both condition lists at once; `None` when they name the same field with
/// different patterns, which one rule can't express.
fn merge_conds(
    a: &[(&'static str, String)],
    b: &[(&'static str, String)],
) -> Option<Vec<(&'static str, String)>> {
    let mut out = a.to_vec();
    for (key, pattern) in b {
        match out.iter().find(|(k, _)| k == key) {
            Some((_, existing)) if existing != pattern => return None,
            Some(_) => {}
            None => out.push((key, pattern.clone())),
        }
    }
    Some(out)
}

/// A rule pattern as the matcher reads it: regex syntax is kept (rules are
/// matched case-insensitively anyway); a lone `^(name)$` becomes plain `name`.
fn clean_regex_atom(pat: &str) -> String {
    let s = pat.trim();
    let s = s.strip_prefix("(?i)").unwrap_or(s);
    let inner = s.strip_prefix("^(").and_then(|r| r.strip_suffix(")$"));
    match inner {
        Some(name) if !name.contains(['|', '(', ')', '[', ']', '\\', '*', '+', '?', '^', '$']) => {
            name.trim().to_owned()
        }
        _ => s.to_owned(),
    }
}

fn parse_relative_workspace(arg: &str) -> Option<i8> {
    let trimmed = arg.trim().to_ascii_lowercase();
    let num_str = trimmed
        .strip_prefix("e")
        .or_else(|| trimmed.strip_prefix("m"))
        .or_else(|| trimmed.strip_prefix("r"))
        .unwrap_or(&trimmed);
    if !(num_str.starts_with('+') || num_str.starts_with('-')) {
        return None;
    }
    let delta = num_str.parse::<i8>().ok()?;
    // Small steps stay in the group; tens jump between groups.
    let group = crate::WORKSPACE_GROUP as i8;
    (delta != 0 && (delta.abs() < group || delta % group == 0)).then_some(delta)
}

fn parse_special_workspace_arg(arg: &str) -> Option<String> {
    let trimmed = arg.trim();
    if trimmed.eq_ignore_ascii_case("special") {
        return Some("special".to_owned());
    }
    let rest = trimmed
        .strip_prefix("special:")
        .or_else(|| trimmed.strip_prefix("SPECIAL:"))?;
    let name = rest.trim().to_ascii_lowercase();
    Some(if name.is_empty() {
        "special".to_owned()
    } else {
        name
    })
}

/// Parses key settings from upstream `caelestia-dots/caelestia` Lua configs
/// (`hypr/variables.lua` and optional `hypr/scheme/current.lua` or `default.lua`).
pub fn parse_caelestia_lua_vars_str(lua: &str) -> DotfileImport {
    let mut out = DotfileImport::default();
    for raw in lua.lines() {
        let line = raw.split("--").next().unwrap_or("").trim();
        let Some((lhs, rhs)) = line.split_once('=') else {
            continue;
        };
        let key = lhs.trim();
        let val = rhs.trim().trim_end_matches(',').trim().trim_matches('"');
        match key {
            "windowGapsIn" => {
                if let Ok(v) = val.parse::<i32>() {
                    out.gaps_in = Some((v * 2).clamp(0, 64));
                }
            }
            "windowGapsOut" => {
                if let Ok(v) = val.parse::<i32>() {
                    out.gaps_out = Some(v.clamp(0, 96));
                }
            }
            "windowBorderSize" => {
                if let Ok(v) = val.parse::<u32>() {
                    out.border_width = Some(v.clamp(0, 8));
                }
            }
            "windowRounding" => {
                if let Ok(v) = val.parse::<u32>() {
                    out.border_radius = Some(v.clamp(0, 24));
                }
            }
            "terminal" if !val.is_empty() => out.terminal = Some(val.to_owned()),
            _ => {}
        }
    }
    out
}

/// Parses a `caelestia-dots/caelestia` Lua Hyprland directory (`hyprland.lua` + `variables.lua` + `scheme/default.lua`).
/// With the `lua` feature, `hyprland.lua` itself is also run (see
/// [`crate::hypr_lua`]) and what it sets wins over the values read here.
pub fn parse_hyprland_lua_dir(dir: &Path, opts: ImportOptions) -> Result<DotfileImport, String> {
    // Caelestia keeps its settings in `variables.lua`; other Lua configs
    // have none, and are read from `hyprland.lua` alone.
    let mut out = match std::fs::read_to_string(dir.join("variables.lua")) {
        Ok(text) => parse_caelestia_lua_vars_str(&text),
        Err(_) => DotfileImport::default(),
    };
    for scheme_rel in ["scheme/current.lua", "scheme/default.lua"] {
        let sp = dir.join(scheme_rel);
        if let Ok(lua_scheme) = std::fs::read_to_string(&sp) {
            if let Some(parsed) = parse_caelestia_lua_scheme_str(&lua_scheme) {
                out.scheme = Some(parsed);
                break;
            }
        }
    }
    #[cfg(feature = "lua")]
    {
        let entry = dir.join("hyprland.lua");
        if entry.is_file() {
            let (conf, notes) = crate::hypr_lua::lua_config_to_conf(&entry)?;
            let mut run = parse_hyprland_str(&conf, opts);
            run.notes.extend(notes);
            // The lines are the recording's, not the config's.
            run.coverage.set_file("hyprland.lua");
            for skipped in &mut run.coverage.skipped {
                skipped.line = 0;
            }
            out = merge_imports(out, run);
        }
    }
    #[cfg(not(feature = "lua"))]
    let _ = opts;
    Ok(out)
}

fn parse_caelestia_lua_scheme_str(lua: &str) -> Option<ImportedScheme> {
    let mut map: HashMap<String, String> = HashMap::new();
    for raw in lua.lines() {
        let line = raw.split("--").next().unwrap_or("").trim();
        let Some((lhs, rhs)) = line.split_once('=') else {
            continue;
        };
        let key = lhs.trim();
        let val = rhs.trim().trim_end_matches(',').trim().trim_matches('"');
        if val.len() == 6 && val.chars().all(|c| c.is_ascii_hexdigit()) {
            map.insert(key.to_owned(), val.to_owned());
        }
    }
    if map.is_empty() {
        return None;
    }
    let hex = |k: &str, alpha: u8, fallback: [u8; 4]| -> [u8; 4] {
        map.get(k)
            .and_then(|s| parse_hex_rgb_bgra(s, alpha))
            .unwrap_or(fallback)
    };
    let accent = hex("primary", 255, [255, 193, 194, 255]);
    Some(ImportedScheme {
        light: false,
        bar_tint: hex("surface", 242, [23, 19, 19, 242]),
        surface: hex("surfaceContainer", 244, [35, 31, 32, 244]),
        raised: hex("surfaceContainerHigh", 248, [46, 41, 42, 248]),
        border: hex("outline", 68, [154, 143, 145, 68]),
        hover_border: hex("primary", 140, [accent[0], accent[1], accent[2], 140]),
        primary: hex("onSurface", 255, [231, 225, 229, 255]),
        secondary: hex("onSurfaceVariant", 255, [209, 197, 200, 255]),
        accent,
        accent_secondary: hex("tertiary", 255, hex("secondary", 255, accent)),
        selection: hex("primaryContainer", 244, [172, 113, 113, 244]),
        on_accent: hex("onPrimary", 255, [96, 42, 42, 255]),
        danger: hex("error", 255, schemes::DANGER_DARK),
        on_danger: hex("onError", 255, schemes::ON_DANGER_DARK),
    })
}

/// Maps common Linux app commands found in shared Hyprland/Caelestia dotfiles to
/// Windows-native equivalents when the exact command isn't present.
pub fn resolve_cross_env_command(raw_cmd: &str) -> (String, Vec<String>) {
    let cleaned = strip_exec_wrappers(raw_cmd);
    let mut tokens = cleaned.split_whitespace();
    let exe = tokens.next().unwrap_or("wt.exe");
    let args: Vec<String> = tokens.map(str::to_owned).collect();
    let base = Path::new(exe)
        .file_name()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_else(|| exe.to_ascii_lowercase());

    let mapped = match base.as_str() {
        "kitty" | "foot" | "ghostty" | "konsole" | "gnome-terminal" | "xfce4-terminal" => {
            "wt.exe".to_owned()
        }
        "thunar" | "dolphin" | "nautilus" | "nemo" | "pcmanfm" => "explorer.exe".to_owned(),
        "codium" => "code".to_owned(),
        "pavucontrol" => "sndvol.exe".to_owned(),
        _ => exe.to_owned(),
    };
    (mapped, args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hyprland_conf_vars_blocks_colors_binds_and_rules() {
        let conf = r#"
# Shared Hyprland config
$mainMod = SUPER
$terminal = kitty

general {
    gaps_in = 4
    gaps_out = 12
    border_size = 3
    layout = master
    col.active_border = rgba(b4c5ffee) rgba(e2bbdbee) 45deg
}

decoration {
    rounding = 12
    blur {
        enabled = true
        size = 6
    }
}

animations {
    enabled = false
}

dwindle {
    default_split_ratio = 1.1
    no_gaps_when_only = 1
}

windowrulev2 = float, class:^(pavucontrol)$
windowrulev2 = workspace 3, class:^(code)$, title:^(.*Visual Studio.*)$

bind = $mainMod, Return, exec, $terminal
bind = $mainMod, H, movefocus, l
bind = $mainMod SHIFT, 2, movetoworkspace, 2
bind = $mainMod, Space, exec, caelestia shell drawers toggle launcher
"#;

        let parsed = parse_hyprland_str(conf, ImportOptions::default());
        assert_eq!(parsed.gaps_in, Some(8));
        assert_eq!(parsed.gaps_out, Some(12));
        assert_eq!(parsed.border_width, Some(3));
        assert_eq!(parsed.border_radius, Some(12));
        assert_eq!(parsed.default_layout, Some(LayoutMode::Master));
        assert_eq!(parsed.minimal_animations, Some(true));
        assert_eq!(parsed.no_gaps_when_only, Some(true));
        assert_eq!(parsed.modifier.as_deref(), Some("Win"));
        assert_eq!(parsed.terminal.as_deref(), Some("kitty"));
        assert_eq!(
            parsed.active_border_colors,
            Some(([0xff, 0xc5, 0xb4, 0xee], [0xdb, 0xbb, 0xe2, 0xee]))
        );
        assert_eq!(parsed.rules.len(), 2);
        assert_eq!(parsed.rules[0].process.as_deref(), Some("pavucontrol"));
        assert_eq!(parsed.rules[0].action, Some(RuleAction::Float));
        assert_eq!(parsed.rules[1].workspace, Some(3));
        assert_eq!(parsed.keybinds.len(), 4);
        assert_eq!(parsed.keybinds[0].action, BindAction::Exec("kitty".into()));
        assert_eq!(
            parsed.keybinds[1].action,
            BindAction::Focus(Direction::Left)
        );
        assert_eq!(parsed.keybinds[2].modifiers, "Win+Shift");
        assert_eq!(parsed.keybinds[2].action, BindAction::MoveToWorkspace(2));
        assert_eq!(parsed.keybinds[3].action, BindAction::ToggleLauncher);
    }

    #[test]
    fn parses_caelestia_shell_and_scheme_json() {
        let shell = r#"{
            "appearance": {
                "transparency": { "enabled": true, "base": 0.85 },
                "anim": { "durations": { "scale": 0.3 } }
            },
            "border": { "thickness": 10, "rounding": 16 },
            "bar": {
                "workspaces": { "shown": 7 },
                "status": { "showAudio": true, "showBattery": false, "showNetwork": true }
            },
            "general": { "apps": { "terminal": ["foot"] } }
        }"#;

        let parsed = parse_caelestia_shell_str(shell).expect("parse shell.json");
        assert_eq!(parsed.frame_thickness, Some(10));
        assert_eq!(parsed.frame_rounding, Some(16));
        assert_eq!(
            parsed.transparency,
            Some(Transparency {
                enabled: true,
                base: 0.85,
                layers: 0.4
            }),
            "missing values keep Caelestia's defaults"
        );
        assert_eq!(parsed.workspace_count, Some(7));
        assert_eq!(parsed.motion_scale, Some(0.3));
        assert_eq!(parsed.terminal.as_deref(), Some("foot"));
        assert_eq!(
            parsed.bar_status_icons,
            Some(vec!["audio".to_owned(), "network".to_owned()])
        );
        let scheme_json = r#"{
            "mode": "dark",
            "colours": {
                "primary": "b4c5ff",
                "tertiary": "e2bbdb",
                "surface": "121318",
                "onSurface": "e3e2e9",
                "error": "fa746f",
                "onError": "490006"
            }
        }"#;
        let scheme = parse_caelestia_scheme_str(scheme_json).expect("parse scheme.json");
        assert!(!scheme.light);
        assert_eq!(scheme.accent, [0xff, 0xc5, 0xb4, 255]);
        assert_eq!(scheme.accent_secondary, [0xdb, 0xbb, 0xe2, 255]);
        assert_eq!(scheme.danger, [0x6f, 0x74, 0xfa, 255]);
        assert_eq!(scheme.on_danger, [0x06, 0x00, 0x49, 255]);
    }

    #[test]
    fn export_hyprland_conf_roundtrips_cleanly() {
        let animations = parse_hyprland_str(
            "animations {\nbezier = Snap, 0.05, 0.9, 0.1, 1.05\nanimation = workspaces, 1, 5, Snap, slidefade 20%\n}",
            ImportOptions::default(),
        )
        .animations;
        assert!(animations.get("workspacesIn").is_some());
        let exported = export_hyprland_conf(&HyprExport {
            gaps_in: 8,
            gaps_out: 12,
            border_width: 2,
            border_radius: 10,
            layout: LayoutMode::Dwindle,
            split_ratio: 0.5,
            no_gaps_when_only: true,
            minimal_animations: true,
            animations: &animations,
            terminal: "wt.exe",
            active_colors: Some(([0xff, 0xc5, 0xb4, 0xff], [0xdb, 0xbb, 0xe2, 0xff])),
            inactive_color: Some([0xd1, 0xc5, 0xc8, 0x11]),
            window_opacity: [255, 204, 255],
            window_blur: WindowBlur {
                enabled: false,
                size: 6,
                passes: 3,
            },
            rules: &[],
        });
        let reimported = parse_hyprland_str(&exported, ImportOptions::default());
        assert_eq!(reimported.gaps_in, Some(8));
        assert_eq!(reimported.gaps_out, Some(12));
        assert_eq!(reimported.border_width, Some(2));
        assert_eq!(
            reimported.inactive_border_color,
            Some([0xd1, 0xc5, 0xc8, 0x11])
        );
        assert_eq!(reimported.border_radius, Some(10));
        assert_eq!(reimported.no_gaps_when_only, Some(true));
        assert_eq!(reimported.minimal_animations, Some(true));
        assert_eq!(
            (
                reimported.blur_enabled,
                reimported.blur_size,
                reimported.blur_passes
            ),
            (Some(false), Some(6), Some(3))
        );
        assert_eq!(reimported.animations, animations);
        assert_eq!(reimported.terminal.as_deref(), Some("wt.exe"));
    }

    #[test]
    fn parses_official_caelestia_keybinds_without_modifier_collapse_or_linux_junk() {
        let conf = r#"
$terminal = foot
$wsaction = ~/.config/hypr/scripts/wsaction.fish
bind = Super, 1, exec, $wsaction workspace 1
bind = Super+Alt, 1, exec, $wsaction movetoworkspace 1
bind = Super+Alt, Space, togglefloating,
bind = Super, F, fullscreen, 0
bind = Super+Alt, F, fullscreen, 1
bind = Super, left, movefocus, l
bind = Super+Shift, left, movewindow, l
binde = Super, Minus, resizeactive, -10% 0
bind = Super, T, exec, app2unit -- $terminal
bind = Super, L, exec, caelestia shell -d
bind = Ctrl+Shift, Escape, exec, caelestia toggle sysmon
bind = Super, mouse_up, workspace, +1
windowrule = float true, match:title Save As
windowrule = float true, match:class steam, match:title Friends List
"#;
        let parsed = parse_hyprland_str(conf, ImportOptions::default());

        let grouped = |carry| BindAction::GroupedWorkspace {
            n: 1,
            group: false,
            carry,
        };
        assert!(
            parsed
                .keybinds
                .iter()
                .any(|k| { k.modifiers == "Win" && k.key == "1" && k.action == grouped(None) })
        );
        assert!(parsed.keybinds.iter().any(|k| {
            k.modifiers == "Win+Alt" && k.key == "1" && k.action == grouped(Some(true))
        }));
        assert!(parsed.keybinds.iter().any(|k| {
            k.modifiers == "Win+Alt" && k.key == "Space" && k.action == BindAction::ToggleFloat
        }));
        assert!(parsed.keybinds.iter().any(|k| {
            k.modifiers == "Win+Shift"
                && k.key == "left"
                && k.action == BindAction::Swap(Direction::Left)
        }));
        assert!(parsed.keybinds.iter().any(|k| {
            k.modifiers == "Win" && k.key == "Minus" && k.action == BindAction::Resize(-10)
        }));
        assert!(parsed.keybinds.iter().any(|k| {
            k.modifiers == "Win" && k.key == "T" && k.action == BindAction::Exec("foot".into())
        }));
        // Linux-only / reserved chords must NEVER hijack keys:
        assert!(!parsed.keybinds.iter().any(|k| k.key == "L"));
        assert!(!parsed.keybinds.iter().any(|k| k.key == "Escape"));
        assert!(
            parsed
                .keybinds
                .iter()
                .any(|k| { k.key == "mouse_up" && k.action == BindAction::WorkspaceRelative(1) })
        );
        assert_eq!(parsed.rules.len(), 2);
        assert_eq!(
            parsed.rules[0].title_contains.as_deref(),
            Some("^(?:Save As)$")
        );
        assert_eq!(parsed.rules[1].process.as_deref(), Some("steam"));
    }

    fn window(process: &str, title: &str) -> crate::rules::WindowDescriptor {
        crate::rules::WindowDescriptor {
            process_name: process.into(),
            title: title.into(),
            ..Default::default()
        }
    }

    #[test]
    fn alt_tab_is_the_dotfiles_to_bind() {
        let conf = "binde = Alt, Tab, cyclenext\nbinde = Shift+Alt, Tab, cyclenext, prev\n\
                    bind = Alt, F4, killactive";
        let binds = parse_hyprland_str(conf, Default::default()).keybinds;
        let found: Vec<_> = binds
            .iter()
            .map(|k| (k.modifiers.as_str(), k.key.as_str(), &k.action))
            .collect();
        assert_eq!(
            found,
            [
                ("Alt", "Tab", &BindAction::CycleWindow(1)),
                ("Alt+Shift", "Tab", &BindAction::CycleWindow(-1)),
            ],
            "Alt+F4 stays with Windows"
        );
    }

    #[test]
    fn opacity_follows_hyprlands_rules() {
        let conf = "\
decoration:inactive_opacity = 0.8
windowrule = opacity 0.95 override, match:fullscreen false
windowrule = match:class ^(foot|gimp)$, opaque true
windowrulev2 = opacity 1.0 0.5, class:^(code)$
windowrule = match:class mpv, opacity wide
";
        let parsed = parse_hyprland_str(conf, ImportOptions::default());
        assert_eq!(parsed.window_opacity, [None, Some(204), None]);
        let alphas = |rules: &[WindowRule], process| {
            crate::rules::window_alphas(&window(process, ""), rules, [255, 204, 255])
        };
        let check = |rules: &[WindowRule]| {
            // `override` ignores the 0.8; fullscreen windows keep their own.
            assert_eq!(alphas(rules, "notepad.exe"), [242, 242, 255]);
            assert_eq!(alphas(rules, "gimp.exe"), [255; 3]);
            // Without it the values multiply, and the last rule wins.
            assert_eq!(alphas(rules, "code.exe"), [255, 102, 255]);
        };
        check(&parsed.rules);
        assert!(parsed.coverage.skipped[0].reason.contains("opacity wide"));

        let exported = export_hyprland_conf(&HyprExport {
            gaps_in: 8,
            gaps_out: 12,
            border_width: 2,
            border_radius: 10,
            layout: LayoutMode::Dwindle,
            split_ratio: 0.5,
            no_gaps_when_only: true,
            minimal_animations: true,
            animations: &Animations::default(),
            terminal: "wt.exe",
            active_colors: None,
            inactive_color: None,
            window_opacity: [255, 204, 255],
            window_blur: WindowBlur {
                enabled: false,
                size: 6,
                passes: 3,
            },
            rules: &parsed.rules,
        });
        let again = parse_hyprland_str(&exported, ImportOptions::default());
        assert_eq!(again.window_opacity, [Some(255), Some(204), Some(255)]);
        check(&again.rules);
    }

    #[test]
    fn community_rule_forms_import_and_unknown_conditions_never_widen_a_rule() {
        let conf = r#"
windowrule = match:class ^(mpv)$, float on, center on, size (monitor_w*0.7) (monitor_h*0.6)
windowrule = match:class ^([Ss]team)$ match:title negative:^([Ss]team)$, float on
windowrule = match:fullscreen true, float on
windowrule = match:fullscreen true, idle_inhibit fullscreen
windowrule = match:class ^(vlc)$, idle_inhibit always
windowrule = match:class ^(game)$, fullscreen 0
windowrule = match:fullscreen false, opacity 0.9
windowrule = match:class ^(kitty|foot)$, tag +terminal
windowrule = match:tag terminal, workspace 3
windowrule = match:tag nobody, float on
windowrule {
    name = pip
    match:title = ^(Picture-in-Picture)$
    float = on
    pin = on
}
windowrule = float, title:Save As
"#;
        let parsed = parse_hyprland_str(conf, ImportOptions::default());
        let float = |d: &crate::rules::WindowDescriptor| {
            parsed
                .rules
                .iter()
                .any(|r| r.action == Some(RuleAction::Float) && r.matches(d))
        };
        let mpv = parsed
            .rules
            .iter()
            .find(|r| r.matches(&window("mpv.exe", "video")))
            .expect("mpv rule");
        assert_eq!(mpv.size, Some((RuleLen::Percent(70), RuleLen::Percent(60))));
        assert!(mpv.center);
        // Rules on a condition Termielle can't check apply to nothing.
        assert!(float(&window("steam.exe", "Friends")));
        assert!(!float(&window("steam.exe", "Steam")));
        let idle = |d| crate::rules::idle_inhibit(&d, &parsed.rules);
        assert_eq!(idle(window("notepad.exe", "")), IdleInhibit::Fullscreen);
        assert_eq!(idle(window("vlc.exe", "")), IdleInhibit::Always);
        assert!(!float(&window("notepad.exe", "Untitled")));
        assert_eq!(
            parsed
                .notes
                .iter()
                .filter(|n| n.starts_with("skipped window rule"))
                .count(),
            2,
            "{:?}",
            parsed.notes
        );
        // A tag rule applies to the windows the tag names, and only those.
        let ws3 = |d| {
            parsed
                .rules
                .iter()
                .any(|r| r.workspace == Some(3) && r.matches(&d))
        };
        assert!(ws3(window("kitty.exe", "")));
        assert!(!ws3(window("notepad.exe", "")));
        // Block rules work, and titles must match whole, as in Hyprland.
        assert!(
            parsed
                .rules
                .iter()
                .any(|r| r.pin && r.matches(&window("firefox.exe", "Picture-in-Picture")))
        );
        assert!(float(&window("notepad.exe", "Save As")));
        assert!(!float(&window(
            "notepad.exe",
            "Save As notes.txt - Notepad"
        )));
    }

    #[test]
    fn reads_the_visualiser_settings() {
        let p = parse_caelestia_shell_str(r#"{"background":{"visualiser":{"enabled":true,"autoHide":false,"centerGap":0.3}},"services":{"visualiserBars":40}}"#).unwrap();
        assert_eq!(
            p.visualiser,
            Some(Visualiser {
                enabled: true,
                auto_hide: false,
                bars: 40,
                center_gap: 0.3
            })
        );
        assert_eq!(parse_caelestia_shell_str("{}").unwrap().visualiser, None);
    }

    #[test]
    fn caelestia_group_wheel_and_symbol_binds_are_read() {
        let conf = "\
bind = Ctrl+Super, 2, exec, ~/wsaction.fish -g workspace 2
bind = Super, 3, exec, ~/wsaction.fish movetoworkspacesilent 3
bind = Super, mouse_down, workspace, -1
bind = Ctrl+Super, mouse_up, workspace, +10
bind = Ctrl+Super+Alt, Backslash, resizeactive, exact 55% 70%
bind = Ctrl+Super+Alt, Backslash, centerwindow, 1
bind = Super, V, exec, pkill fuzzel || caelestia clipboard
bindl = , Print, exec, caelestia screenshot
bind = Super+Alt, Backslash, exec, caelestia resizer pip
bind = Super+Alt, V, exec, pkill fuzzel || caelestia clipboard -d
bind = , A, killactive
bind = Super, Q, killactive
bind = Super, W, killactive
bind = Super, Q, togglefloating
";
        let import = parse_hyprland_str(conf, ImportOptions::default());
        let binds: Vec<_> = import
            .keybinds
            .iter()
            .map(|b| (b.modifiers.as_str(), b.key.as_str(), b.action.clone()))
            .collect();
        let grouped = |n, group, carry| BindAction::GroupedWorkspace { n, group, carry };
        assert_eq!(
            binds,
            [
                ("Ctrl+Win", "2", grouped(2, true, None)),
                ("Win", "3", grouped(3, false, Some(false))),
                ("Win", "mouse_down", BindAction::WorkspaceRelative(-1)),
                ("Ctrl+Win", "mouse_up", BindAction::WorkspaceRelative(10)),
                ("Ctrl+Win+Alt", "Backslash", BindAction::ResizeExact(55, 70)),
                ("Ctrl+Win+Alt", "Backslash", BindAction::CenterWindow),
                ("Win", "V", BindAction::OpenClipboard),
                ("", "Print", BindAction::Exec(SNIP_SCREENSHOT.to_owned())),
                ("Win+Alt", "Backslash", BindAction::PictureInPicture),
                ("Win+Alt", "V", BindAction::DeleteClipboard),
                ("Win", "W", BindAction::CloseActive),
                ("Win", "Q", BindAction::ToggleFloat),
            ]
        );
    }

    #[test]
    fn forms_other_dotfiles_use_are_read() {
        let conf = "\
##
#### KEYS ####
bindd = Super, code:10, workspace 1, workspace, 1
bind = Super, code:90, workspace, 10
bind = Super, KP_End, workspace, 11
bind = Super, Y, workspace, previous
bind = Super, I, movetoworkspacesilent, empty
bind = Super, O, moveintogroup, l
bind = Super, Page_Down, workspace, r+1
bind = Ctrl+Super, Up, workspace, r-5
bind = Super+Shift, U, movetoworkspace, special
bindmd = Super, mouse:272, move window, movewindow
general:resize_on_border = true
";
        let import = parse_hyprland_str(conf, ImportOptions::default());
        assert_eq!(import.resize_on_border, Some(true));
        let binds: Vec<_> = import
            .keybinds
            .iter()
            .map(|b| (b.key.as_str(), b.action.clone()))
            .collect();
        assert_eq!(
            binds,
            [
                ("1", BindAction::Workspace(1)),
                ("kp_0", BindAction::Workspace(10)),
                ("kp_1", BindAction::Workspace(11)),
                (
                    "Y",
                    BindAction::WorkspacePlace {
                        place: WorkspacePlace::Previous,
                        carry: None,
                    }
                ),
                (
                    "I",
                    BindAction::WorkspacePlace {
                        place: WorkspacePlace::Empty,
                        carry: Some(false),
                    }
                ),
                ("O", BindAction::MoveIntoGroup(Direction::Left)),
                ("Page_Down", BindAction::WorkspaceRelative(1)),
                ("Up", BindAction::WorkspaceRelative(-5)),
                (
                    "U",
                    BindAction::MoveToSpecialWorkspace("special".to_owned())
                ),
            ]
        );
        assert!(import.coverage.skipped.is_empty(), "{:#?}", import.coverage);
    }

    #[test]
    fn chords_that_clash_after_remapping_super_never_both_run() {
        let conf = "\
bind = Super+Shift, left, movewindow, l
bind = Super+Alt, left, resizeactive, -10% 0
bind = Super+Alt, L, global, caelestia:lock
bind = Super+Shift, L, exec, systemctl suspend-then-hibernate
";
        let import = parse_hyprland_str(conf, ImportOptions::from_modifier("Win+Alt", true));
        let actions: Vec<_> = import.keybinds.iter().map(|b| b.action.clone()).collect();
        assert_eq!(actions, [BindAction::Resize(-10), BindAction::Lock]);
        assert_eq!(import.notes.len(), 1, "{:?}", import.notes);
        assert_eq!(import.coverage.skipped.len(), 1);
    }

    #[test]
    fn every_line_is_used_or_says_why_not() {
        let conf = "\
$mod = SUPER
general {
    gaps_in = 5
    gaps_in = wide
    layout = scrolling
}
input:repeat_rate = 35
misc {
    focus_on_activate = false
    disable_hyprland_logo = true
    no_such_thing = 1
}
decoration {
    blur {
        noise = 0.1
    }
}
animation = workspaces, 1, 5, default
animation = layers, 1, 5, default
bind = $mod, H, movefocus, l
bind = $mod, H, layoutmsg, orientationnext
bind = $mod, H, exec, wpctl status
bind = $mod, H, exec, ~/wsaction.fish -g workspace 1
bindm = $mod, mouse:272, movewindow
bind = , XF86AudioPlay, global, x:play
windowrule {
    name = both
    match:class = foot
    float = on
    no_dim = on
}
";
        let c = parse_hyprland_str(conf, ImportOptions::default()).coverage;
        let skipped: Vec<_> = c.skipped.iter().map(|s| (s.line, s.group)).collect();
        assert_eq!(
            skipped,
            [
                (4, Group::Unknown),
                (5, Group::Yet),
                (7, Group::Windows),
                (9, Group::Yet),
                (11, Group::Unknown),
                (15, Group::Cannot),
                (19, Group::Cannot),
                (21, Group::Yet),
                (22, Group::Cannot),
                (25, Group::Windows),
                (26, Group::Yet),
            ],
            "{:#?}",
            c.skipped
        );
        assert_eq!(c.used, 6);
        assert!(c.skipped[10].reason.contains("`no_dim`"));

        let json = r#"{"border":{"thickness":4},"lock":{"enabled":true},
            "appearance":{"font":{"body":{"family":"x"},"icon":{"family":"y"}}},"nope":{"a":1}}"#;
        let c = parse_caelestia_shell_str(json).unwrap().coverage;
        let skipped: Vec<_> = c
            .skipped
            .iter()
            .map(|s| (s.text.as_str(), s.group))
            .collect();
        assert_eq!(c.used, 2);
        assert_eq!(skipped.len(), 3);
        for want in [
            ("lock.enabled", Group::Windows),
            ("appearance.font.icon", Group::Yet),
            ("nope.a", Group::Unknown),
        ] {
            assert!(skipped.contains(&want), "{skipped:?}");
        }
    }

    #[test]
    fn reads_the_fonts_with_caelestias_defaults() {
        let none = parse_caelestia_shell_str(r#"{"appearance":{}}"#).unwrap();
        assert_eq!(none.fonts, None, "no section keeps the shell's own look");
        let fonts = parse_caelestia_shell_str(
            r#"{"appearance":{"font":{"scale":1.5,"clock":"Arial","label":{
                "family":"Inter","small":{"size":10,"vaxes":{"slnt":-4,"bad":1}},
                "medium":{"weight":650}}}}}"#,
        )
        .unwrap()
        .fonts
        .unwrap();
        assert_eq!(
            (fonts.clock.as_str(), fonts.workspaces.as_str()),
            ("Arial", "Rubik")
        );
        let caption = &fonts.caption_strong;
        assert_eq!(
            (caption.family.as_str(), caption.size, caption.weight),
            ("Inter", 15.0, 650)
        );
        assert_eq!(caption.axes, [("slnt".to_owned(), -4.0)].into());
        assert_eq!(fonts.large.size, 33.0);
        assert_eq!(fonts.large.axes, [("ROND".to_owned(), 25.0)].into());
    }

    #[test]
    fn reads_the_spacing_and_padding_scales() {
        let read = |json| parse_caelestia_shell_str(json).unwrap().space_scale;
        assert_eq!(read(r#"{"appearance":{}}"#), None);
        let scale = |spacing, padding| Some(SpaceScale { spacing, padding });
        assert_eq!(
            read(r#"{"appearance":{"spacing":{"scale":1.5}}}"#),
            scale(1.5, 1.0)
        );
        assert_eq!(
            read(r#"{"appearance":{"spacing":{"scale":-1},"padding":{"scale":9}}}"#),
            scale(0.0, 2.0)
        );
    }

    #[test]
    fn reads_the_osd_microphone_switch() {
        let on = parse_caelestia_shell_str(r#"{"osd":{"enableMicrophone":true}}"#).unwrap();
        assert_eq!(on.osd_microphone, Some(true));
        assert_eq!(
            parse_caelestia_shell_str("{}").unwrap().osd_microphone,
            None
        );
    }

    #[test]
    fn linux_desktop_daemons_from_community_configs_are_not_started() {
        let conf = "exec-once = waybar\nexec-once = swww-daemon --format xrgb\nexec-once = dbus-update-activation-environment --all\nexec-once = hyde-shell app -- waybar.py\nexec-once = /usr/lib/polkit-kde-authentication-agent-1\nexec-once = code\n";
        let parsed = parse_hyprland_str(conf, ImportOptions::default());
        assert_eq!(parsed.exec_once, vec!["code".to_owned()]);
    }

    #[test]
    fn sources_follow_home_and_wildcards_and_lua_configs_need_no_variables_file() {
        let home = std::env::temp_dir().join(format!("termielle-home-{}", std::process::id()));
        let hypr = home.join(".config/hypr");
        std::fs::create_dir_all(hypr.join("conf.d")).unwrap();
        std::fs::write(
            hypr.join("hyprland.conf"),
            "source = $HOME/.config/hypr/binds.conf\nsource = ./conf.d/*.conf\n",
        )
        .unwrap();
        std::fs::write(hypr.join("binds.conf"), "bind = SUPER, T, exec, foot\n").unwrap();
        std::fs::write(
            hypr.join("conf.d/a.conf"),
            "general {\n    gaps_in = 3\n}\n",
        )
        .unwrap();
        std::fs::write(
            hypr.join("conf.d/b.conf"),
            "general {\n    border_size = 2\n}\n",
        )
        .unwrap();
        let parsed =
            parse_hyprland_file(&hypr.join("hyprland.conf"), ImportOptions::default()).unwrap();
        assert!(parsed.notes.is_empty(), "{:?}", parsed.notes);
        assert_eq!(parsed.keybinds.len(), 1);
        assert_eq!((parsed.gaps_in, parsed.border_width), (Some(6), Some(2)));
        std::fs::remove_file(hypr.join("hyprland.conf")).unwrap();
        assert!(parse_hyprland_lua_dir(&hypr, ImportOptions::default()).is_ok());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn parses_special_workspaces_exec_once_and_caelestia_lua_vars() {
        let conf = r#"
exec-once = app2unit -- foot
exec-once = caelestia shell -d
bind = Super, M, exec, caelestia toggle music
bind = Super+Alt, S, movetoworkspace, special:special
bind = Ctrl+Super, right, workspace, +1
bind = Super, D, workspace, special:communication
bind = Super+Alt, Down, movetoworkspace, e+0
windowrule = workspace special:music, match:class Spotify
"#;
        let parsed = parse_hyprland_str(conf, ImportOptions::default());
        assert_eq!(parsed.exec_once, vec!["foot".to_owned()]);
        assert!(parsed.keybinds.iter().any(|k| {
            k.modifiers == "Win"
                && k.key == "M"
                && k.action == BindAction::ToggleSpecialWorkspace("music".into())
        }));
        assert!(parsed.keybinds.iter().any(|k| {
            k.modifiers == "Win+Alt"
                && k.key == "S"
                && k.action == BindAction::MoveToSpecialWorkspace("special".into())
        }));
        assert!(parsed.keybinds.iter().any(|k| {
            k.modifiers == "Ctrl+Win"
                && k.key == "right"
                && k.action == BindAction::WorkspaceRelative(1)
        }));
        // Caelestia's Lua toggles reach the importer as `workspace, special:x`.
        assert!(parsed.keybinds.iter().any(|k| {
            k.key == "D" && k.action == BindAction::ToggleSpecialWorkspace("communication".into())
        }));
        assert!(
            parsed
                .keybinds
                .iter()
                .any(|k| { k.key == "Down" && k.action == BindAction::MoveToWorkspaceRelative(0) })
        );
        assert_eq!(parsed.rules[0].special_workspace.as_deref(), Some("music"));

        let lua_vars = r#"
return {
    terminal = "foot",
    windowGapsIn = 5,
    windowGapsOut = 10,
    windowRounding = 15,
    windowBorderSize = 1,
    blurSize = 8,
}
"#;
        let lua_parsed = parse_caelestia_lua_vars_str(lua_vars);
        assert_eq!(lua_parsed.terminal.as_deref(), Some("foot"));
        assert_eq!(lua_parsed.gaps_in, Some(10));
        assert_eq!(lua_parsed.gaps_out, Some(10));
        assert_eq!(lua_parsed.border_radius, Some(15));
        assert_eq!(lua_parsed.border_width, Some(1));
    }

    #[test]
    fn reads_caelestias_status_icon_list_and_exports_it_back() {
        let json = r#"{"bar":{"statusIcons":[{"id":"lockStatus","enabled":true},{"id":"audio","enabled":false},{"id":"network","enabled":true},{"id":"battery"}]}}"#;
        let parsed = parse_caelestia_shell_str(json).unwrap();
        let icons = parsed.bar_status_icons.unwrap();
        assert_eq!(icons, ["lockStatus", "network", "battery"]);
        let exported = export_caelestia_shell_json(12, 20, &icons, 5, 1.0, "wt");
        let back = parse_caelestia_shell_str(&exported).unwrap();
        assert_eq!(back.bar_status_icons.as_deref(), Some(&icons[..]));
        assert_eq!(
            (back.frame_thickness, back.frame_rounding),
            (Some(12), Some(20))
        );
    }

    #[test]
    fn bind_flags_repeat_describe_and_combine() {
        let conf = r#"
binde = SUPER, minus, splitratio, -0.1
bindel = SUPER, equal, splitratio, 0.1
bindd = SUPER, T, Open a terminal, exec, foot
bindm = SUPER, mouse:272, movewindow
bindx = SUPER, X, exec, foot
"#;
        let parsed = parse_hyprland_str(conf, ImportOptions::default());
        let find = |key: &str| parsed.keybinds.iter().find(|k| k.key == key);
        assert!(find("minus").unwrap().repeat);
        assert!(find("equal").unwrap().repeat, "flags combine");
        let t = find("T").unwrap();
        assert_eq!(
            (t.action.clone(), t.repeat),
            (BindAction::Exec("foot".into()), false)
        );
        assert!(find("mouse:272").is_none() && find("X").is_none());

        let held = "bindm = SUPER, Z, movewindow\nbindm = SUPER, X, resizewindow";
        let binds = parse_hyprland_str(held, ImportOptions::default()).keybinds;
        let actions: Vec<_> = binds.into_iter().map(|b| b.action).collect();
        let hold = |resize| BindAction::HoldDrag { resize };
        assert_eq!(actions, [hold(false), hold(true)]);
    }

    #[test]
    fn moves_follow_unless_silent_and_window_binds_import() {
        let conf = r#"
bind = SUPER, 1, movetoworkspace, 1
bind = SUPER, 2, movetoworkspacesilent, 2
bind = SUPER, 3, movetoworkspace, +1
bind = SUPER, 4, movetoworkspacesilent, -1
bind = SUPER, C, centerwindow, 1
bind = SUPER, P, pin
bind = SUPER+ALT, L, global, caelestia:lock
"#;
        let parsed = parse_hyprland_str(conf, ImportOptions::default());
        let action = |key: &str| {
            parsed
                .keybinds
                .iter()
                .find(|k| k.key == key)
                .map(|k| k.action.clone())
        };
        assert_eq!(action("1"), Some(BindAction::MoveToWorkspace(1)));
        assert_eq!(action("2"), Some(BindAction::MoveToWorkspaceSilent(2)));
        assert_eq!(action("3"), Some(BindAction::MoveToWorkspaceRelative(1)));
        assert_eq!(
            action("4"),
            Some(BindAction::MoveToWorkspaceRelativeSilent(-1))
        );
        assert_eq!(action("C"), Some(BindAction::CenterWindow));
        assert_eq!(action("P"), Some(BindAction::Pin));
        assert_eq!(action("L"), Some(BindAction::Lock));
        assert_eq!(
            parse_dispatcher("movewindow", "mon:l"),
            Some(BindAction::MoveWindowToMonitor(Direction::Left))
        );
        assert_eq!(
            parse_dispatcher("movewindow", "l"),
            Some(BindAction::Swap(Direction::Left))
        );
        assert_eq!(
            parse_dispatcher("focuswindow", "address:0x1a2b"),
            Some(BindAction::FocusWindow(WindowId(0x1a2b)))
        );
        assert_eq!(parse_dispatcher("focuswindow", "class:firefox"), None);
        assert_eq!(
            parse_dispatcher("movecurrentworkspacetomonitor", "r"),
            Some(BindAction::MoveWorkspaceToMonitor(Direction::Right))
        );
        for locker in ["hyprlock", "hyprlock --immediate", "loginctl lock-session"] {
            assert_eq!(
                parse_exec_bind_action(locker),
                Some(BindAction::Lock),
                "{locker}"
            );
        }
    }

    #[test]
    fn reads_the_launcher_size_from_shell_and_tokens_json() {
        let shell = parse_caelestia_shell_str(r#"{"launcher":{"maxShown":9}}"#).unwrap();
        assert_eq!(shell.launcher_max_shown, Some(9));
        let tokens =
            parse_caelestia_tokens_str(r#"{"sizes":{"launcher":{"itemWidth":720}}}"#).unwrap();
        assert_eq!(
            tokens.launcher_item_size,
            Some((720, 57)),
            "a missing height keeps the default"
        );
        assert_eq!(
            parse_caelestia_tokens_str("{}").unwrap().launcher_item_size,
            None
        );
        let huge = LauncherSize {
            item_width: 9000,
            item_height: 1,
            max_shown: 0,
        }
        .clamped();
        assert_eq!(
            huge,
            LauncherSize {
                item_width: 1600,
                item_height: 28,
                max_shown: 1
            }
        );
    }

    #[test]
    fn reads_launcher_actions_hiding_dangerous_ones() {
        let json = r#"{"launcher":{"actions":[
            {"name":"Lock","command":["loginctl","lock-session"]},
            {"name":"Shutdown","command":["poweroff"],"dangerous":true},
            {"name":"Off","command":["x"],"enabled":false},
            {"name":"Empty","command":[]}]}}"#;
        let parsed = parse_caelestia_shell_str(json).unwrap();
        let names: Vec<_> = parsed
            .launcher_actions
            .unwrap()
            .into_iter()
            .map(|a| a.name)
            .collect();
        assert_eq!(names, ["Lock"]);
        let allowed = json.replace(
            r#"{"launcher":{"#,
            r#"{"launcher":{"enableDangerousActions":true,"#,
        );
        let names: Vec<_> = parse_caelestia_shell_str(&allowed)
            .unwrap()
            .launcher_actions
            .unwrap()
            .into_iter()
            .map(|a| a.name)
            .collect();
        assert_eq!(names, ["Lock", "Shutdown"]);
    }

    #[test]
    fn reads_workspace_window_icons() {
        let parsed =
            parse_caelestia_shell_str(r#"{"bar":{"workspaces":{"maxWindowIcons":3}}}"#).unwrap();
        assert_eq!(
            parsed.workspace_windows,
            Some(WorkspaceWindows { show: true, max: 3 })
        );
    }

    #[test]
    fn reads_status_toast_switches() {
        let parsed = parse_caelestia_shell_str(
            r#"{"utilities":{"toasts":{"numLockChanged":false,"audioOutputChanged":false}}}"#,
        )
        .unwrap();
        assert_eq!(
            parsed.status_toasts,
            Some(StatusToasts {
                num_lock: false,
                audio_output: false,
                ..StatusToasts::default()
            })
        );
    }

    #[test]
    fn reads_steps_times_and_battery_warnings() {
        let read = |text| {
            parse_caelestia_shell_str(text)
                .unwrap()
                .shell_details
                .unwrap()
        };
        assert_eq!(read("{}"), ShellDetails::default());
        let got = read(
            r#"{"services":{"audioIncrement":0.05},"osd":{"hideDelay":900},
                "notifs":{"expire":false},"general":{"battery":{"warnLevels":[
                {"level":20,"title":"Low"},{"level":5,"message":"Plug in <b>now</b>"}]}}}"#,
        );
        assert_eq!((got.volume_step, got.brightness_step), (5, 10));
        assert_eq!((got.osd_hold_ms, got.notification_ms), (900, None));
        let levels: Vec<u8> = got.battery_warnings.iter().map(|w| w.level).collect();
        assert_eq!(levels, [5, 20]);
        assert_eq!(got.battery_warnings[0].title, "Battery warning");
        assert_eq!(got.battery_warnings[0].message, "Plug in now");
    }

    #[test]
    fn reads_panel_switches_clock_format_and_app_lists() {
        let got = parse_caelestia_shell_str(
            r#"{"sidebar":{"enabled":false},"osd":{"enabled":true,"enableBrightness":false},
                "services":{"clockFormat":"TwelveHour"},
                "launcher":{"hiddenApps":["Notepad","^Visual Studio.*$"]}}"#,
        )
        .unwrap()
        .shell_details
        .unwrap();
        assert!(!got.panel_enabled("sidebar") && got.panel_enabled("osd"));
        assert!(!got.osd_brightness);
        assert_eq!(got.twelve_hour_clock, Some(true));
        let hidden = AppList::new(&got.hidden_apps);
        assert!(hidden.contains("notepad") && hidden.contains("Visual Studio Code"));
        assert!(!hidden.contains("Notepad++"));
    }

    #[test]
    fn reads_bar_scroll_actions() {
        let parsed =
            parse_caelestia_shell_str(r#"{"bar":{"scrollActions":{"brightness":false}}}"#).unwrap();
        assert_eq!(
            parsed.bar_scroll,
            Some(BarScroll {
                workspaces: true,
                volume: true,
                brightness: false
            })
        );
    }

    #[test]
    fn reads_the_bar_clock_with_caelestias_defaults() {
        let parsed = parse_caelestia_shell_str(r#"{"bar":{"clock":{"showDate":true}}}"#).unwrap();
        assert_eq!(
            parsed.bar_clock,
            Some(BarClock {
                background: false,
                show_date: true,
                show_icon: true
            })
        );
    }

    #[test]
    fn reads_show_on_hover_with_caelestias_defaults() {
        let parsed = parse_caelestia_shell_str(
            r#"{"sidebar":{"showOnHover":true},"osd":{"showOnHover":false}}"#,
        )
        .unwrap();
        assert_eq!(
            parsed.hover_panels,
            Some(HoverPanels {
                dashboard: true,
                osd: false,
                sidebar: true
            })
        );
        assert_eq!(parse_caelestia_shell_str("{}").unwrap().hover_panels, None);
    }

    #[test]
    fn reads_caelestias_desktop_clock_settings() {
        let on = parse_caelestia_shell_str(
            r#"{"background":{"desktopClock":{"enabled":true,"position":"top-left","scale":9}}}"#,
        )
        .unwrap();
        assert_eq!(
            on.desktop_clock,
            Some(DesktopClock {
                enabled: true,
                position: "top-left".to_owned(),
                scale: 4.0
            })
        );
        let unset = parse_caelestia_shell_str("{}").unwrap();
        assert_eq!(unset.desktop_clock, None, "no key leaves the setting alone");
    }

    #[test]
    fn caelestia_brightness_and_screenshot_globals_map_to_windows_actions() {
        let imp = parse_hyprland_str(
            "bind = SUPER, F2, global, caelestia:brightnessUp\n\
             bind = SUPER, F1, global, caelestia:brightnessDown\n\
             bind = SUPER SHIFT, S, global, caelestia:screenshot\n\
             bind = SUPER ALT, R, exec, caelestia record -r\n",
            ImportOptions::default(),
        );
        let actions: Vec<&BindAction> = imp.keybinds.iter().map(|k| &k.action).collect();
        assert_eq!(
            actions,
            [
                &BindAction::Brightness(10),
                &BindAction::Brightness(-10),
                &BindAction::Exec("explorer.exe ms-screenclip:".to_owned()),
                &BindAction::Exec(SNIP_RECORD.to_owned()),
            ]
        );
    }

    #[test]
    fn workspace_rules_give_single_windows_their_own_gap() {
        let read = parse_hyprland_str(
            "$gap = 20\nworkspace = w[tv1]s[false], gapsout:$gap\n\
             workspace = f[1]s[false], gapsout:5\nworkspace = 3, gapsout:9\n\
             general {\n gaps_workspaces = 30\n}\ninput {\n focus_on_close = 1\n follow_mouse = 1\n}\n",
            ImportOptions::default(),
        );
        assert_eq!(read.single_gaps_out, Some(20));
        assert_eq!(read.maximized_gaps_out, Some(5));
        assert_eq!(read.gaps_workspaces, Some(30));
        assert_eq!(read.focus_on_close_cursor, Some(true));
        assert_eq!(read.focus_follows_mouse, Some(true));
        assert_eq!(read.coverage.skipped.len(), 1, "only workspace 3's rule");
    }

    #[test]
    fn group_tabs_and_borders_follow_the_dotfiles() {
        let nested = "group {\n col.border_active = rgba(11223344) rgba(ffffffff)\n groupbar {\n \
             height = 25\n font_family = JetBrains Mono NF\n text_color = rgb(010203)\n \
             col.locked_active = rgba(aabbccd4)\n text_color_inactive = -1\n blur = true\n \
             gaps_in = wide\n }\n}\n";
        let read = parse_hyprland_str(nested, ImportOptions::default());
        let bar = read.groupbar.unwrap();
        assert_eq!((bar.height, bar.gaps_in), (25, 2));
        assert_eq!(bar.font_family, "JetBrains Mono NF");
        assert_eq!(bar.text_color(false, true), [3, 2, 1, 255]);
        assert_eq!(bar.colors.pick(true, true), [0xcc, 0xbb, 0xaa, 0xd4]);
        let borders = read.group_borders.unwrap();
        assert_eq!(borders.active, Some([0x33, 0x22, 0x11, 0x44]));
        assert_eq!(borders.inactive, None);

        let flat = parse_hyprland_str("group:groupbar:height = 30\n", ImportOptions::default());
        assert_eq!(flat.groupbar.unwrap().height, 30);
    }

    #[test]
    fn rules_on_floating_and_xwayland_windows() {
        let read = parse_hyprland_str(
            "windowrule = center true, match:float true, match:xwayland false\n\
             windowrule = opacity 0.5, match:float true\n\
             windowrule = rounding 10, match:class steam\n\
             windowrule = rounding 3, match:xwayland 1, match:title win[0-9]+\n\
             windowrule = idle_inhibit always, match:class game\n\
             windowrule = keep_aspect_ratio true, match:float true\n\
             windowrule = idle_inhibit sometimes, match:class game\n\
             misc:on_focus_under_fullscreen = 1\n",
            ImportOptions::default(),
        );
        assert_eq!(read.rules.len(), 4, "{:?}", read.rules);
        assert_eq!(read.rules[2].idle_inhibit, Some(IdleInhibit::Always));
        assert_eq!(read.rules[3].keep_aspect_ratio, Some(true));
        assert!(read.rules[0].center && read.rules[0].process.is_none());
        assert_eq!(read.rules[1].rounding, Some(10));
        assert_eq!(read.focus_ends_maximized, Some(false));
    }
}
