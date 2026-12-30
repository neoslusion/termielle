//! Live Hyprland (`hyprland.conf`) and Caelestia (`shell.json`, `scheme.json`)
//! dotfile loader, auto-discoverer, and exporter.

use std::path::{Path, PathBuf};

use crate::theme::wallpaper::CaelestiaScheme;
use termielle_core::{AppConfig, DotfilesConfig};
use termielle_wm::dotfiles::{
    DotfileImport, HyprExport, ImportOptions, export_caelestia_shell_json, export_hyprland_conf,
    merge_imports, parse_caelestia_scheme_str, parse_caelestia_shell_str,
    parse_caelestia_tokens_str, parse_hyprland_file, parse_hyprland_lua_dir,
};

/// Result of importing/syncing dotfiles from disk.
#[derive(Debug, Default)]
pub(crate) struct SyncReport {
    pub hyprland_loaded: Option<PathBuf>,
    pub shell_loaded: Option<PathBuf>,
    pub scheme_loaded: Option<PathBuf>,
    pub scheme: Option<CaelestiaScheme>,
    pub import: DotfileImport,
}

impl SyncReport {
    pub(crate) fn loaded_any(&self) -> bool {
        self.hyprland_loaded.is_some()
            || self.shell_loaded.is_some()
            || self.scheme_loaded.is_some()
    }
}

fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(trimmed)
}

fn default_path(rel: &str) -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    let candidate = PathBuf::from(home).join(rel);
    candidate.is_file().then_some(candidate)
}

fn resolve_candidate(configured: Option<&str>, fallback_rel: &str) -> Option<PathBuf> {
    if let Some(raw) = configured {
        let path = expand_tilde(raw);
        if path.is_file() {
            return Some(path);
        }
        return None;
    }
    default_path(fallback_rel)
}

/// Loads Hyprland (`hyprland.conf`), Caelestia (`shell.json`), and Caelestia
/// (`scheme.json`) from explicit paths or standard Linux dotfile locations under `~`.
pub(crate) fn load_dotfiles(cfg: &DotfilesConfig) -> Result<SyncReport, String> {
    let opts = ImportOptions::from_modifier(&cfg.super_modifier, cfg.map_super_to_alt);
    let mut report = SyncReport::default();

    if let Some(path) =
        resolve_candidate(cfg.hyprland_conf.as_deref(), r".config\hypr\hyprland.conf")
    {
        let parsed = if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lua"))
        {
            parse_hyprland_lua_dir(path.parent().unwrap_or_else(|| Path::new(".")), opts)?
        } else {
            parse_hyprland_file(&path, opts)?
        };
        report.import = merge_imports(report.import, parsed);
        report.hyprland_loaded = Some(path);
    } else if let Some(lua_path) = default_path(r".config\hypr\hyprland.lua") {
        let parsed =
            parse_hyprland_lua_dir(lua_path.parent().unwrap_or_else(|| Path::new(".")), opts)?;
        report.import = merge_imports(report.import, parsed);
        report.hyprland_loaded = Some(lua_path);
    }

    if let Some(path) = resolve_candidate(
        cfg.caelestia_shell_json.as_deref(),
        r".config\caelestia\shell.json",
    ) {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        let parsed = parse_caelestia_shell_str(&text)?;
        report.import = merge_imports(report.import, parsed);
        // Caelestia keeps sizes in `shell-tokens.json` beside it.
        let tokens = path.with_file_name("shell-tokens.json");
        if let Ok(text) = std::fs::read_to_string(&tokens) {
            report.import = merge_imports(report.import, parse_caelestia_tokens_str(&text)?);
        }
        report.shell_loaded = Some(path);
    }

    if let Some(path) = resolve_candidate(
        cfg.caelestia_scheme_json.as_deref(),
        r".local\state\caelestia\scheme.json",
    ) {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        report.import.scheme = Some(parse_caelestia_scheme_str(&text)?);
        report.scheme = Some(crate::runtime::caelestia::theming::scheme_from_json(&text)?);
        report.scheme_loaded = Some(path);
    }

    Ok(report)
}

/// Applies loaded dotfiles onto `config` and installs any `scheme.json` color override.
pub(crate) fn apply_synced_dotfiles(config: &mut AppConfig) -> Result<SyncReport, String> {
    let report = load_dotfiles(&config.island.wm.dotfiles)?;
    if report.loaded_any() {
        config.apply_dotfile_import(&report.import);
    }
    crate::theme::wallpaper::set_scheme_override(report.scheme);
    Ok(report)
}

/// Exports current Termielle Hyprland + Caelestia configuration into Linux-compatible
/// `hyprland.conf` and `shell.json` files inside `dir`.
pub(crate) fn export_dotfiles(
    config: &AppConfig,
    dir: &Path,
) -> Result<(PathBuf, PathBuf), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
    let wm = &config.island.wm;
    let hypr_text = export_hyprland_conf(&HyprExport {
        gaps_in: wm.gaps_in,
        gaps_out: wm.gaps_out,
        border_width: wm.border_width,
        border_radius: wm.border_radius,
        layout: wm.default_layout,
        split_ratio: wm.default_split_ratio,
        no_gaps_when_only: wm.no_gaps_when_only,
        minimal_animations: wm.minimal_animations,
        animations: &wm.animations,
        terminal: &wm.terminal,
        active_colors: wm.active_border_colors,
        inactive_color: wm.inactive_border_color,
        window_opacity: wm.window_opacity,
        window_blur: wm.window_blur,
        rules: &wm.rules,
    });
    let shell_text = export_caelestia_shell_json(
        wm.frame_thickness,
        wm.frame_rounding,
        &wm.status_icons,
        wm.workspace_count,
        wm.motion_scale,
        &wm.terminal,
    );
    let hypr_path = dir.join("hyprland.conf");
    let shell_path = dir.join("shell.json");
    std::fs::write(&hypr_path, hypr_text)
        .map_err(|e| format!("failed to write {}: {e}", hypr_path.display()))?;
    std::fs::write(&shell_path, shell_text)
        .map_err(|e| format!("failed to write {}: {e}", shell_path.display()))?;
    Ok((hypr_path, shell_path))
}
