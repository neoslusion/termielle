//! The settings in `config.json`.
//!
//! No struct here rejects unknown fields: files written while Termielle still
//! had its macOS-style overlay hold many settings that no longer exist, and
//! they must keep loading.

use serde::{Deserialize, Serialize};

/// Everything under `"island"`, the name the section has always had on disk.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IslandConfig {
    pub bar: BarConfig,
    pub launcher: LauncherConfig,
    pub wm: WmConfig,
}

impl IslandConfig {
    pub fn clamp(&mut self) {
        self.launcher.clamp();
        self.wm.clamp();
    }
}

/// How the bar shares the screen with Windows.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BarConfig {
    /// Keep maximized windows clear of the bar.
    pub reserve_space: bool,
    /// Hide the Windows taskbar while Termielle runs.
    pub replace_taskbar: bool,
}

impl Default for BarConfig {
    fn default() -> Self {
        Self {
            reserve_space: true,
            replace_taskbar: true,
        }
    }
}

/// Which folders the launcher's file search covers.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LauncherConfig {
    /// Extra folders to index for documents, in addition to the defaults.
    pub extra_folders: Vec<String>,
    /// Folder paths never indexed (prefix match, case-insensitive).
    pub excluded_folders: Vec<String>,
}

impl LauncherConfig {
    pub fn clamp(&mut self) {
        for list in [&mut self.extra_folders, &mut self.excluded_folders] {
            for path in list.iter_mut() {
                *path = path.trim().to_string();
            }
            list.retain(|path| {
                !path.is_empty() && path.len() <= 260 && !path.chars().any(char::is_control)
            });
            list.truncate(32);
        }
    }
}

/// Native Rust Hyprland-style tiling window manager settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WmConfig {
    /// Enable automatic tiling, workspaces, and the keybinds.
    pub enabled: bool,
    /// Inner gap between adjacent tiled windows (logical pixels).
    pub gaps_in: i32,
    /// Outer gap between tiled windows and monitor work area edges (logical pixels).
    pub gaps_out: i32,
    /// Outer gap around a single tiled window; `None` is `gaps_out`.
    pub single_gaps_out: Option<i32>,
    /// Outer gap around a maximized window; `None` is `gaps_out`.
    pub maximized_gaps_out: Option<i32>,
    /// Gap between workspaces while they slide.
    pub gaps_workspaces: i32,
    /// Closing the focused window focuses the one under the pointer.
    pub focus_on_close_cursor: bool,
    /// Pointing at a window focuses it.
    pub focus_follows_mouse: bool,
    /// Another tile getting the focus ends the maximized state.
    pub focus_ends_maximized: bool,
    /// In the master layout, a new window takes the master side.
    pub new_is_master: bool,
    /// In the master layout, a new window goes on top of the stack.
    pub new_on_top: bool,
    /// New windows join the focused group.
    pub auto_group: bool,
    /// Asking for the workspace already shown goes back to the previous one.
    pub workspace_back_and_forth: bool,
    /// Dragging the edge of a tiled window resizes its tile.
    pub resize_on_border: bool,
    /// The tabs above a window group.
    pub groupbar: termielle_wm::groupbar::GroupBar,
    /// Border colours of window groups, where they differ from other windows.
    pub group_borders: termielle_wm::groupbar::GroupBorders,
    /// Active window border width in logical pixels (0 hides border).
    pub border_width: u32,
    /// Active window border corner radius in logical pixels.
    pub border_radius: u32,
    /// Draw an out-of-process Hyprland gradient border around the focused window.
    pub active_border: bool,
    /// Width of the Caelestia left vertical bar in logical pixels (36..=72).
    pub bar_width: u32,
    /// Draw Caelestia's continuous outer rounded screen frame (`border.thickness` + concave corners).
    pub outer_frame: bool,
    /// Outer screen frame border thickness in logical pixels (0..=28, from `shell.json` `border.thickness`).
    pub frame_thickness: u32,
    /// Concave inner corner radius of the outer screen frame in logical pixels (0..=40, from `border.rounding`).
    pub frame_rounding: u32,
    /// See-through, blurred panels (`shell.json` `appearance.transparency`); off by default.
    pub transparency: termielle_wm::dotfiles::Transparency,
    /// The text styles (`shell.json` `appearance.font`); Windows' own font without.
    pub fonts: Option<termielle_wm::fonts::Fonts>,
    /// Factors on the panels' gaps and padding (`shell.json` `appearance.spacing` and `padding`).
    pub space_scale: termielle_wm::dotfiles::SpaceScale,
    /// Keep the Caelestia bar/frame visible above fullscreen windows (`shell.json` `general.showOverFullscreen`).
    pub show_over_fullscreen: bool,
    /// Caelestia's desktop clock (`shell.json` `background.desktopClock`); off by default.
    pub desktop_clock: termielle_wm::dotfiles::DesktopClock,
    /// Caelestia's audio visualiser on the desktop; off by default.
    pub visualiser: termielle_wm::dotfiles::Visualiser,
    /// Panels that open when the pointer touches their screen edge.
    pub hover_panels: termielle_wm::dotfiles::HoverPanels,
    /// What the mouse wheel does over the Caelestia bar.
    pub bar_scroll: termielle_wm::dotfiles::BarScroll,
    /// The clock in the bar (`bar.clock`).
    pub bar_clock: termielle_wm::dotfiles::BarClock,
    /// Launcher actions from Caelestia's `shell.json`.
    pub launcher_actions: Vec<termielle_wm::dotfiles::LauncherActionDef>,
    /// App icons under each workspace number in the Caelestia bar.
    pub workspace_windows: termielle_wm::dotfiles::WorkspaceWindows,
    /// The Caelestia launcher's width, row height and row count.
    pub launcher_size: termielle_wm::dotfiles::LauncherSize,
    /// Which short status toasts the Caelestia shell shows.
    pub status_toasts: termielle_wm::dotfiles::StatusToasts,
    /// Steps, times and battery warnings from Caelestia's `shell.json`.
    pub shell_details: termielle_wm::dotfiles::ShellDetails,
    /// The microphone level beside the volume in the pop-up (Caelestia's
    /// `osd.enableMicrophone`, off by default there too).
    pub osd_microphone: bool,
    /// Forward Windows app notifications into the Caelestia shell. Off by
    /// default: Windows has no change event for unpackaged apps, so it means
    /// checking Action Center every 3 s, about ten times the idle CPU.
    pub forward_toasts: bool,
    /// The dynamic island at the top centre of the shell: clock, playing
    /// track, notifications and level changes. On by default; while on, it
    /// takes over the volume pill and the notification toasts.
    pub dynamic_island: bool,
    /// Status icons the Caelestia bar shows (`shell.json` `bar.statusIcons` ids).
    pub status_icons: Vec<String>,
    /// Built-in Caelestia color scheme name (`"caelestia"`, `"catppuccin-mocha"`, `"tokyonight"`,
    /// `"gruvbox"`, `"nord"`, `"rosepine"`, `"dracula"`, `"everforest"`, `"dynamic"`). `None` prefers `scheme.json` then wallpaper.
    pub scheme: Option<String>,
    /// Automatically follow Windows `AppsUseLightTheme` changes for light/dark mode.
    pub auto_light_dark: bool,
    /// Live-watch `~/.config/hypr/`, `shell.json`, and `scheme.json` for instant hot-reload on save.
    pub watch_dotfiles: bool,
    /// Enable Hyprland-style `Alt` + Left-drag move/swap and `Alt` + Right-drag resize (`bindm`).
    pub alt_mouse_drag: bool,
    /// Startup commands imported from Hyprland `exec-once = ...` (run once when WM starts).
    pub exec_once: Vec<String>,
    /// Default layout strategy for workspaces (`dwindle`, `master`, `monocle`).
    pub default_layout: termielle_wm::snapshot::LayoutMode,
    /// Default split ratio for new Dwindle/Master splits (0.2..=0.8).
    pub default_split_ratio: f32,
    /// Remove outer gaps when a workspace contains only one tiled window.
    pub no_gaps_when_only: bool,
    /// Minimum number of workspace pills shown in the bar (1..=9).
    pub workspace_count: u8,
    /// Hyprland's `animations:enabled = false`.
    pub minimal_animations: bool,
    /// Hyprland's `bezier` and `animation` settings; empty keeps our own motion.
    pub animations: termielle_wm::animation::Animations,
    /// Caelestia's `appearance.anim.durations.scale`: 2 makes the shell's
    /// animations take twice as long.
    pub motion_scale: f32,
    /// Primary WM modifier (`Alt`, `Win`, `Ctrl+Alt`).
    pub modifier: String,
    /// Terminal executable launched by `<Mod>+Enter`.
    pub terminal: String,
    /// Optional dual-tone gradient override for the active window border (BGRA pair),
    /// typically imported from Hyprland's `general:col.active_border`.
    pub active_border_colors: Option<([u8; 4], [u8; 4])>,
    /// Border of the other windows as `[B, G, R, A]`; `None` leaves Windows' own.
    pub inactive_border_color: Option<[u8; 4]>,
    /// How opaque app windows are: focused, not focused, fullscreen.
    pub window_opacity: termielle_wm::rules::WindowAlphas,
    pub window_blur: termielle_wm::rules::WindowBlur,
    /// Custom per-app tiling / floating / workspace rules.
    pub rules: Vec<termielle_wm::rules::WindowRule>,
    /// Custom keybindings imported from `hyprland.conf` (empty uses built-in defaults).
    pub keybinds: Vec<termielle_wm::dotfiles::Keybind>,
    /// Live Hyprland + Caelestia dotfile synchronization settings.
    pub dotfiles: DotfilesConfig,
}

/// Paths and translation flags for syncing Linux Hyprland + Caelestia dotfiles.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DotfilesConfig {
    /// Automatically sync configured dotfiles on startup and `--ctl sync-dotfiles`.
    pub enabled: bool,
    /// Path to `hyprland.conf` (auto-discovers `~/.config/hypr/hyprland.conf` if `None`).
    pub hyprland_conf: Option<String>,
    /// Path to Caelestia `shell.json` (auto-discovers `~/.config/caelestia/shell.json` if `None`).
    pub caelestia_shell_json: Option<String>,
    /// Path to Caelestia `scheme.json` (auto-discovers `~/.local/state/caelestia/scheme.json` if `None`).
    pub caelestia_scheme_json: Option<String>,
    /// Translate Hyprland `SUPER` bindings on Windows so they don't fight Windows' built-in Win shortcuts.
    pub map_super_to_alt: bool,
    /// Target Windows modifier when translating Hyprland `SUPER` (default: `"Win"`, intercepted via `WH_KEYBOARD_LL` so `Alt+*` stays free for terminals like `herdr`).
    pub super_modifier: String,
}

impl Default for DotfilesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            hyprland_conf: None,
            caelestia_shell_json: None,
            caelestia_scheme_json: None,
            map_super_to_alt: true,
            super_modifier: "Win".to_string(),
        }
    }
}

impl Default for WmConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            gaps_in: 6,
            gaps_out: 10,
            single_gaps_out: None,
            maximized_gaps_out: None,
            gaps_workspaces: 0,
            focus_on_close_cursor: false,
            focus_follows_mouse: false,
            focus_ends_maximized: true,
            new_is_master: false,
            new_on_top: false,
            auto_group: true,
            workspace_back_and_forth: false,
            resize_on_border: false,
            groupbar: termielle_wm::groupbar::GroupBar::default(),
            group_borders: termielle_wm::groupbar::GroupBorders::default(),
            border_width: 2,
            border_radius: 15,
            active_border: true,
            bar_width: 48,
            outer_frame: true,
            frame_thickness: 10,
            frame_rounding: 25,
            transparency: termielle_wm::dotfiles::Transparency::default(),
            fonts: None,
            space_scale: termielle_wm::dotfiles::SpaceScale::default(),
            show_over_fullscreen: false,
            desktop_clock: termielle_wm::dotfiles::DesktopClock::default(),
            visualiser: termielle_wm::dotfiles::Visualiser::default(),
            status_icons: ["lockStatus", "audio", "network", "battery"]
                .map(str::to_owned)
                .to_vec(),
            hover_panels: termielle_wm::dotfiles::HoverPanels::default(),
            bar_scroll: termielle_wm::dotfiles::BarScroll::default(),
            bar_clock: termielle_wm::dotfiles::BarClock::default(),
            status_toasts: termielle_wm::dotfiles::StatusToasts::default(),
            shell_details: termielle_wm::dotfiles::ShellDetails::default(),
            osd_microphone: false,
            workspace_windows: termielle_wm::dotfiles::WorkspaceWindows::default(),
            launcher_size: termielle_wm::dotfiles::LauncherSize::default(),
            launcher_actions: Vec::new(),
            forward_toasts: false,
            dynamic_island: true,
            scheme: None,
            auto_light_dark: false,
            watch_dotfiles: true,
            alt_mouse_drag: true,
            exec_once: Vec::new(),
            default_layout: termielle_wm::snapshot::LayoutMode::Dwindle,
            default_split_ratio: 0.5,
            no_gaps_when_only: false,
            workspace_count: 5,
            minimal_animations: true,
            animations: termielle_wm::animation::Animations::default(),
            motion_scale: 1.0,
            modifier: "Win".to_string(),
            terminal: "wt.exe".to_string(),
            active_border_colors: None,
            inactive_border_color: None,
            window_opacity: [255; 3],
            window_blur: termielle_wm::rules::WindowBlur::default(),
            rules: Vec::new(),
            keybinds: Vec::new(),
            dotfiles: DotfilesConfig::default(),
        }
    }
}

impl WmConfig {
    pub fn clamp(&mut self) {
        self.gaps_in = self.gaps_in.clamp(0, 64);
        self.gaps_out = self.gaps_out.clamp(0, 96);
        self.gaps_workspaces = self.gaps_workspaces.clamp(0, 100);
        self.border_width = self.border_width.min(8);
        self.border_radius = self.border_radius.min(24);
        self.bar_width = self.bar_width.clamp(36, 72);
        self.frame_thickness = self.frame_thickness.min(28);
        self.frame_rounding = self.frame_rounding.min(40);
        self.space_scale = self.space_scale.clamped();
        self.default_split_ratio = if self.default_split_ratio.is_finite() {
            self.default_split_ratio.clamp(0.2, 0.8)
        } else {
            0.5
        };
        self.motion_scale = if self.motion_scale.is_finite() {
            self.motion_scale.clamp(0.1, 4.0)
        } else {
            1.0
        };
        self.workspace_count = self.workspace_count.clamp(1, termielle_wm::WORKSPACE_GROUP);
        if self.modifier.trim().is_empty() {
            self.modifier = "Win".to_string();
        }
        if self.dotfiles.super_modifier.trim().is_empty() {
            self.dotfiles.super_modifier = "Win".to_string();
        }
        if self.terminal.trim().is_empty() {
            self.terminal = "wt.exe".to_string();
        }
    }

    pub fn to_tiling_settings(&self) -> termielle_wm::TilingSettings {
        let mut settings = termielle_wm::TilingSettings {
            enabled: self.enabled,
            gaps_in: self.gaps_in,
            gaps_out: self.gaps_out,
            single_gaps_out: self.single_gaps_out,
            maximized_gaps_out: self.maximized_gaps_out,
            auto_group: self.auto_group,
            workspace_back_and_forth: self.workspace_back_and_forth,
            focus_ends_maximized: self.focus_ends_maximized,
            new_is_master: self.new_is_master,
            new_on_top: self.new_on_top,
            groupbar: self.groupbar.clone(),
            default_layout: self.default_layout,
            default_split_ratio: self.default_split_ratio,
            no_gaps_when_only: self.no_gaps_when_only,
            workspace_count: self.workspace_count,
            rules: self.rules.clone(),
        };
        settings.clamp();
        settings
    }
}

/// Apple's spring model (WWDC23 "Animate with springs"): converts a
/// perceptual duration + bounce into physical stiffness/damping/mass so the
/// pill morphs with the same organic overshoot as the iOS Dynamic Island.
///
/// - `stiffness = (2π / duration)²`
/// - `damping = (1 - bounce) · 4π / duration` (bounce >= 0)
#[derive(Clone, Copy, Debug)]
pub struct SpringParams {
    pub stiffness: f32,
    pub damping: f32,
}

/// Derives spring parameters; `duration_ms` is the perceptual duration.
pub fn spring_params(duration_ms: u32, bounce: f32) -> SpringParams {
    let duration = (duration_ms.max(1) as f32) / 1000.0;
    let bounce = bounce.clamp(0.0, 0.5);
    SpringParams {
        stiffness: (std::f32::consts::TAU / duration).powi(2),
        damping: (1.0 - bounce) * 4.0 * std::f32::consts::PI / duration,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_wm_config_defaults_auto_light_dark_to_false() {
        let legacy = br#"{"enabled": true, "gaps_in": 4, "bar_width": 48}"#;
        let parsed: WmConfig = serde_json::from_slice(legacy).unwrap();
        assert!(parsed.enabled);
        assert_eq!(parsed.gaps_in, 4);
        assert!(!parsed.auto_light_dark);
    }
}
