use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::island::IslandConfig;
use crate::reducer::VisualState;

/// Ready-state hold bounds, in milliseconds.
const MIN_READY_HOLD_MS: u64 = 1_000;
const MAX_READY_HOLD_MS: u64 = 30_000;
const DEFAULT_READY_HOLD_MS: u64 = 5_000;

/// Busy-state stall bounds: how long a Thinking or Working session may stay
/// silent before the notch returns to idle, in milliseconds. The lower bound
/// keeps a briefly paused agent from flickering out; the upper bound stays
/// well under the four-hour stale window that drops session records.
const MIN_BUSY_STALL_MS: u64 = 60_000;
const MAX_BUSY_STALL_MS: u64 = 3_600_000;
const DEFAULT_BUSY_STALL_MS: u64 = 300_000;

/// Version 1 persisted settings.
///
/// Missing fields take their default; out-of-range numbers clamp to the nearer
/// bound, so one bad value never discards the rest of the file.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// How long the notch shows a finished agent turn, in milliseconds.
    pub ready_hold_ms: u64,
    /// How long a thinking or working agent may stay silent before the notch
    /// goes back to idle, in milliseconds.
    pub busy_stall_ms: u64,
    /// The shell's settings.
    pub island: IslandConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            ready_hold_ms: DEFAULT_READY_HOLD_MS,
            busy_stall_ms: DEFAULT_BUSY_STALL_MS,
            island: IslandConfig::default(),
        }
    }
}

impl AppConfig {
    /// Puts the look and layout back to the shell's defaults, keeping the
    /// launcher folders, keybinds, rules, startup commands and dotfile paths.
    pub fn apply_caelestia_preset(&mut self) {
        let wm = std::mem::take(&mut self.island.wm);
        self.island.bar = Default::default();
        self.island.wm = crate::WmConfig {
            keybinds: wm.keybinds,
            rules: wm.rules,
            exec_once: wm.exec_once,
            dotfiles: wm.dotfiles,
            ..Default::default()
        };
    }

    /// Applies settings extracted from Linux Hyprland (`hyprland.conf`) and/or
    /// Caelestia (`shell.json`, `scheme.json`) dotfiles onto this config.
    pub fn apply_dotfile_import(&mut self, import: &termielle_wm::dotfiles::DotfileImport) {
        if let Some(v) = import.gaps_in {
            self.island.wm.gaps_in = v;
        }
        if let Some(v) = import.gaps_out {
            self.island.wm.gaps_out = v;
        }
        if let Some(v) = import.single_gaps_out {
            self.island.wm.single_gaps_out = Some(v);
        }
        if let Some(v) = import.maximized_gaps_out {
            self.island.wm.maximized_gaps_out = Some(v);
        }
        if let Some(v) = import.gaps_workspaces {
            self.island.wm.gaps_workspaces = v;
        }
        if let Some(v) = import.focus_follows_mouse {
            self.island.wm.focus_follows_mouse = v;
        }
        if let Some(v) = import.focus_on_close_cursor {
            self.island.wm.focus_on_close_cursor = v;
        }
        if let Some(v) = import.focus_ends_maximized {
            self.island.wm.focus_ends_maximized = v;
        }
        if let Some(v) = import.new_is_master {
            self.island.wm.new_is_master = v;
        }
        if let Some(v) = import.new_on_top {
            self.island.wm.new_on_top = v;
        }
        if let Some(v) = import.auto_group {
            self.island.wm.auto_group = v;
        }
        if let Some(v) = import.workspace_back_and_forth {
            self.island.wm.workspace_back_and_forth = v;
        }
        if let Some(v) = import.resize_on_border {
            self.island.wm.resize_on_border = v;
        }
        if let Some(bar) = &import.groupbar {
            self.island.wm.groupbar = bar.clone();
        }
        if let Some(borders) = import.group_borders {
            self.island.wm.group_borders = borders;
        }
        if let Some(v) = import.border_width {
            self.island.wm.border_width = v;
        }
        if let Some(v) = import.border_radius {
            self.island.wm.border_radius = v;
        }
        if let Some(v) = import.frame_thickness {
            self.island.wm.frame_thickness = v;
        }
        if let Some(v) = import.frame_rounding {
            self.island.wm.frame_rounding = v;
        }
        if let Some(v) = import.transparency {
            self.island.wm.transparency = v;
        }
        if let Some(v) = &import.fonts {
            self.island.wm.fonts = Some(v.clone());
        }
        if let Some(v) = import.space_scale {
            self.island.wm.space_scale = v;
        }
        if let Some(v) = import.show_over_fullscreen {
            self.island.wm.show_over_fullscreen = v;
        }
        if let Some(colors) = import.active_border_colors {
            self.island.wm.active_border_colors = Some(colors);
        }
        if let Some(color) = import.inactive_border_color {
            self.island.wm.inactive_border_color = Some(color);
        }
        for (own, alpha) in self
            .island
            .wm
            .window_opacity
            .iter_mut()
            .zip(import.window_opacity)
        {
            *own = alpha.unwrap_or(*own);
        }
        let blur = &mut self.island.wm.window_blur;
        blur.enabled = import.blur_enabled.unwrap_or(blur.enabled);
        blur.size = import.blur_size.unwrap_or(blur.size);
        blur.passes = import.blur_passes.unwrap_or(blur.passes);
        if let Some(layout) = import.default_layout {
            self.island.wm.default_layout = layout;
        }
        if let Some(ratio) = import.default_split_ratio {
            self.island.wm.default_split_ratio = ratio;
        }
        if let Some(v) = import.no_gaps_when_only {
            self.island.wm.no_gaps_when_only = v;
        }
        if let Some(v) = import.minimal_animations {
            self.island.wm.minimal_animations = v;
        }
        if let Some(scale) = import.motion_scale {
            self.island.wm.motion_scale = scale;
            if import.minimal_animations.is_none() {
                self.island.wm.minimal_animations = scale <= 0.0;
            }
        }
        if !import.animations.is_empty() {
            self.island.wm.animations = import.animations.clone();
        }
        if let Some(count) = import.workspace_count {
            self.island.wm.workspace_count = count;
        }
        if let Some(ref clock) = import.desktop_clock {
            self.island.wm.desktop_clock = clock.clone();
        }
        if let Some(vis) = import.visualiser {
            self.island.wm.visualiser = vis;
        }
        if let Some(actions) = import.launcher_actions.clone() {
            self.island.wm.launcher_actions = actions;
        }
        if let Some(ws) = import.workspace_windows {
            self.island.wm.workspace_windows = ws;
        }
        if let Some(rows) = import.launcher_max_shown {
            self.island.wm.launcher_size.max_shown = rows;
        }
        if let Some((width, height)) = import.launcher_item_size {
            self.island.wm.launcher_size.item_width = width;
            self.island.wm.launcher_size.item_height = height;
        }
        if let Some(toasts) = import.status_toasts {
            self.island.wm.status_toasts = toasts;
        }
        if let Some(mic) = import.osd_microphone {
            self.island.wm.osd_microphone = mic;
        }
        if let Some(ref details) = import.shell_details {
            self.island.wm.shell_details = details.clone();
        }
        if let Some(scroll) = import.bar_scroll {
            self.island.wm.bar_scroll = scroll;
        }
        if let Some(clock) = import.bar_clock {
            self.island.wm.bar_clock = clock;
        }
        if let Some(hover) = import.hover_panels {
            self.island.wm.hover_panels = hover;
        }
        if let Some(ref icons) = import.bar_status_icons {
            self.island.wm.status_icons = icons.clone();
        }
        if let Some(ref term) = import.terminal {
            let (mapped, _) = termielle_wm::dotfiles::resolve_cross_env_command(term);
            self.island.wm.terminal = mapped;
        }
        if let Some(ref modifier) = import.modifier {
            self.island.wm.modifier = modifier.clone();
        }
        if !import.rules.is_empty() {
            self.island.wm.rules = import.rules.clone();
        }
        if !import.keybinds.is_empty() {
            self.island.wm.keybinds = import.keybinds.clone();
            if let Some(details) = &import.shell_details {
                let step = details.brightness_step.min(100) as i8;
                for bind in &mut self.island.wm.keybinds {
                    if let termielle_wm::dotfiles::BindAction::Brightness(delta) = &mut bind.action
                    {
                        *delta = delta.signum() * step;
                    }
                }
            }
        }
        if !import.exec_once.is_empty() {
            self.island.wm.exec_once = import.exec_once.clone();
        }
        self.clamp_fields();
    }

    /// Parses configuration bytes, clamping out-of-range values.
    ///
    /// Returns [`ConfigError::Malformed`] when the bytes are not a configuration
    /// object at all; individual values never fail, they clamp.
    pub fn from_json(input: &[u8]) -> Result<Self, ConfigError> {
        let mut config: Self = serde_json::from_slice(input)
            .map_err(|error| ConfigError::Malformed(error.to_string()))?;
        config.clamp_fields();
        Ok(config)
    }

    fn clamp_fields(&mut self) {
        self.ready_hold_ms = self
            .ready_hold_ms
            .clamp(MIN_READY_HOLD_MS, MAX_READY_HOLD_MS);
        self.busy_stall_ms = self
            .busy_stall_ms
            .clamp(MIN_BUSY_STALL_MS, MAX_BUSY_STALL_MS);
        self.island.clamp();
    }
}

/// Why a configuration read or write could not be completed.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("malformed configuration: {0}")]
    Malformed(String),
    #[error("configuration I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

/// Reads configuration from `path`.
///
/// A missing or malformed file yields [`AppConfig::default`]; any other read
/// failure is reported as [`ConfigError::Io`].
pub fn load_config(path: &Path) -> Result<AppConfig, ConfigError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(AppConfig::default());
        }
        Err(error) => return Err(ConfigError::Io(error)),
    };

    match AppConfig::from_json(&bytes) {
        Ok(config) => Ok(config),
        Err(ConfigError::Malformed(_)) => Ok(AppConfig::default()),
        Err(error) => Err(error),
    }
}

/// Writes configuration to `path` so readers never observe a partial file.
///
/// The bytes land in a same-directory temporary file that is flushed to disk
/// before it replaces `path`. The temporary file is removed if anything fails.
/// Values are clamped on the way out, so a saved file always reloads unchanged.
pub fn save_config_atomic(path: &Path, config: &AppConfig) -> Result<(), ConfigError> {
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(directory)?;

    let mut clamped = config.clone();
    clamped.clamp_fields();

    let temporary = temporary_path(path);
    match write_and_replace(&temporary, path, &clamped) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            Err(error)
        }
    }
}

fn write_and_replace(
    temporary: &Path,
    destination: &Path,
    config: &AppConfig,
) -> Result<(), ConfigError> {
    let mut bytes = serde_json::to_vec_pretty(config)
        .map_err(|error| ConfigError::Malformed(error.to_string()))?;
    bytes.push(b'\n');

    let mut file = fs::File::create(temporary)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);

    replace_atomically(temporary, destination)?;
    Ok(())
}

/// A unique same-directory scratch name, so concurrent saves cannot collide.
fn temporary_path(path: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let ticket = COUNTER.fetch_add(1, Ordering::Relaxed);

    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.{ticket}.tmp", std::process::id()));
    path.with_file_name(name)
}

fn replace_atomically(temporary: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    use windows::core::PCWSTR;

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    let source = wide(temporary);
    let target = wide(destination);

    // SAFETY: both buffers are NUL-terminated and outlive the call.
    unsafe {
        MoveFileExW(
            PCWSTR(source.as_ptr()),
            PCWSTR(target.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(std::io::Error::from)
}

/// Where the app looks for the approved animation files.
///
/// Roots are searched in order, so a per-installation directory can shadow a
/// user directory without copying files.
#[derive(Clone, Debug)]
pub struct AssetCatalog {
    roots: Vec<PathBuf>,
}

impl AssetCatalog {
    pub fn new(roots: Vec<PathBuf>) -> Self {
        Self { roots }
    }

    /// The first existing approved animation for `state`, or `None` so the
    /// renderer falls back to its procedural frame.
    pub fn resolve(&self, state: VisualState) -> Option<PathBuf> {
        let name = asset_file_name(state)?;
        self.roots
            .iter()
            .map(|root| root.join(name))
            .find(|candidate| candidate.is_file())
    }
}

/// The approved file name for each visual state.
///
/// `Failed` has no dedicated artwork yet and is rendered procedurally.
fn asset_file_name(state: VisualState) -> Option<&'static str> {
    match state {
        VisualState::Idle => Some("standby.gif"),
        VisualState::Thinking => Some("ai_thingking.gif"),
        VisualState::Working => Some("ai_working.gif"),
        VisualState::NeedsInput => Some("user_typing.gif"),
        VisualState::Ready => Some("ai_complete_answer.gif"),
        VisualState::Failed => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_config_from_the_overlay_days_keeps_its_shell_settings() {
        let old = br#"{"scale":1.0,"render":"composition","position":null,"ready_hold_ms":9000,
            "island":{"layout":"bar","mac_titlebars":true,"glass":{"lens":false},
                "bar":{"style":"caelestia","height":38,"replace_taskbar":true},
                "launcher":{"hotkey":"Alt+Space","extra_folders":["D:\\Docs"]},
                "wm":{"enabled":true,"vertical_bar":true,"gaps_in":3,"dotfiles":{"enabled":false}}}}"#;
        let config = AppConfig::from_json(old).unwrap();
        assert_eq!(config.ready_hold_ms, 9000);
        assert_eq!(config.island.wm.gaps_in, 3);
        assert!(!config.island.wm.dotfiles.enabled);
        assert_eq!(config.island.launcher.extra_folders, ["D:\\Docs"]);

        let saved = serde_json::to_vec(&config).unwrap();
        assert_eq!(AppConfig::from_json(&saved).unwrap(), config);
    }
}
