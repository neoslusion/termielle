//! Theme and wallpaper state, kept in the files Caelestia keeps it in:
//! `scheme.json` holds the current theme and `wallpaper/path.txt` the
//! wallpaper, both under `~/.local/state/caelestia`.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use termielle_core::{load_config, save_config_atomic};
use termielle_wm::dotfiles::parse_caelestia_scheme_str;
use termielle_wm::schemes::{SchemePreset, find_preset};

use super::{notify_wm_or_theme_changed, push_notification, watcher};
use crate::runtime::wm::{self, WmCommand};
use crate::theme::wallpaper::{self, CaelestiaScheme};

pub(super) const SCHEME_FILE: &str = r".local\state\caelestia\scheme.json";
pub(super) const WALLPAPER_FILE: &str = r".local\state\caelestia\wallpaper\path.txt";

pub(crate) fn is_dynamic(name: &str) -> bool {
    name.eq_ignore_ascii_case("dynamic") || name.eq_ignore_ascii_case("auto")
}

/// Makes a built-in theme, or the wallpaper's colours for `dynamic`, the
/// current theme. Decodes the wallpaper for `dynamic`, which is slow.
pub(crate) fn choose_scheme(name: &str) -> Result<PathBuf, String> {
    let path = scheme_path()?;
    if is_dynamic(name) {
        write_dynamic(&path)?;
    } else {
        let preset = find_preset(name).ok_or_else(|| format!("unknown scheme {name:?}"))?;
        write_if_changed(&path, &preset_json(preset))?;
    }
    adopt_scheme_file()?;
    Ok(path)
}

/// Applies `scheme.json` and drops a theme saved in `config.json`, which would
/// otherwise win over the file.
pub(super) fn adopt_scheme_file() -> Result<(), String> {
    load_scheme_file()?;
    if let Some(cfg_path) = crate::paths::RuntimePaths::current().config_path() {
        if let Ok(mut cfg) = load_config(&cfg_path) {
            if cfg.island.wm.scheme.take().is_some() {
                save_config_atomic(&cfg_path, &cfg)
                    .map_err(|e| format!("failed to save {}: {e}", cfg_path.display()))?;
            }
        }
    }
    let _ = wallpaper::set_named_scheme(None);
    repaint();
    Ok(())
}

/// Switches between light and dark mode to match Windows `AppsUseLightTheme`
/// when `auto_light_dark` is enabled.
pub(super) fn sync_system_light_dark(light: bool) {
    let Ok(path) = scheme_path() else {
        return;
    };
    let current_text = std::fs::read_to_string(&path).ok();
    let name = current_text
        .as_deref()
        .and_then(|t| scheme_field(t, "name"));
    let updated = if name.as_deref().is_some_and(is_dynamic) {
        if let Ok(scheme) = wallpaper::wallpaper_scheme(light) {
            write_if_changed(&path, &dynamic_json(scheme, light)).is_ok()
        } else {
            false
        }
    } else if light {
        find_preset("caelestia-light")
            .is_some_and(|p| write_if_changed(&path, &preset_json(p)).is_ok())
    } else {
        find_preset("caelestia").is_some_and(|p| write_if_changed(&path, &preset_json(p)).is_ok())
    };
    if updated {
        let _ = adopt_scheme_file();
    }
}

/// Installs the colours of `scheme.json` without touching a saved theme.
pub(super) fn load_scheme_file() -> Result<(), String> {
    let path = scheme_path()?;
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    wallpaper::set_scheme_override(Some(scheme_from_json(&text)?));
    Ok(())
}

/// Colours of a `scheme.json`. One written from a built-in theme gives that
/// theme exactly: the file has no opacity, the built-in themes do.
pub(crate) fn scheme_from_json(text: &str) -> Result<CaelestiaScheme, String> {
    let parsed = parse_caelestia_scheme_str(text)?;
    if let Some(preset) = scheme_field(text, "name").as_deref().and_then(find_preset) {
        let mut own = parse_caelestia_scheme_str(&preset_json(preset))?;
        // Reds are compared apart: older files name none, and Caelestia's own
        // file may name others. Either way it is still this theme.
        (own.danger, own.on_danger) = (parsed.danger, parsed.on_danger);
        if own == parsed {
            let mut scheme = preset.scheme;
            if scheme_colour(text, "error").is_some() {
                (scheme.danger, scheme.on_danger) = (parsed.danger, parsed.on_danger);
            }
            return Ok(scheme.into());
        }
    }
    Ok(parsed.into())
}

/// Recolours the shell when its theme follows the wallpaper. Slow: decodes
/// the image.
pub(super) fn wallpaper_changed() -> Result<(), String> {
    let path = scheme_path()?;
    match std::fs::read_to_string(&path) {
        Ok(text) if scheme_field(&text, "name").is_some_and(|n| is_dynamic(&n)) => {
            write_dynamic(&path)?;
            adopt_scheme_file()
        }
        Ok(_) => Ok(()),
        // Without a theme file the wallpaper's palette is the theme.
        Err(_) => {
            let _ = wallpaper::refresh_scheme(false);
            repaint();
            Ok(())
        }
    }
}

/// Runs [`wallpaper_changed`] off the shell thread.
pub(super) fn spawn_wallpaper_changed() {
    std::thread::spawn(|| {
        if let Err(error) = wallpaper_changed() {
            push_notification("Could not recolour from the wallpaper", error);
        }
    });
}

/// Switches to the wallpaper's colours off the shell thread and reports it.
pub(super) fn spawn_sync_wallpaper() {
    std::thread::spawn(|| match choose_scheme("dynamic") {
        Ok(path) => {
            push_notification(
                "Wallpaper Palette Synced",
                format!("Wrote {}", path.display()),
            );
        }
        Err(error) => push_notification("Wallpaper Sync Failed", error),
    });
}

/// Sets the image named in `path.txt`, off the shell thread.
pub(super) fn spawn_apply_wallpaper_file() {
    std::thread::spawn(|| {
        let Some(file) = watcher::candidate_path(None, WALLPAPER_FILE) else {
            return;
        };
        let Ok(text) = std::fs::read_to_string(&file) else {
            return;
        };
        if text.trim().is_empty() {
            return;
        }
        let image = wallpaper_from_text(&text);
        let current = wallpaper::current_wallpaper_path();
        if current.is_some_and(|c| c.as_os_str().eq_ignore_ascii_case(image.as_os_str())) {
            return;
        }
        if !(image.is_absolute() && image.is_file()) {
            push_notification("Wallpaper Not Found", text.trim().to_owned());
            return;
        }
        set_wallpaper(&image, true);
    });
}

/// Sets the time-of-day picture `image`, without a notification or a record
/// in `path.txt`: the picked wallpaper stays the picked one.
pub(super) fn spawn_set_still(image: PathBuf) {
    std::thread::spawn(move || {
        if wallpaper::current_wallpaper_path().as_ref() != Some(&image) {
            set_wallpaper(&image, false);
        }
    });
}

/// Sets a picked image as the wallpaper and records it in `path.txt`, off the
/// shell thread: Windows tells every app, which can take a moment.
pub(super) fn spawn_pick_wallpaper(image: PathBuf) {
    std::thread::spawn(move || {
        if !set_wallpaper(&image, true) {
            return;
        }
        if let Some(file) = watcher::candidate_path(None, WALLPAPER_FILE) {
            if let Err(error) = write_if_changed(&file, &image.to_string_lossy()) {
                push_notification("Could not record the wallpaper", error);
            }
        }
    });
}

fn set_wallpaper(image: &Path, announce: bool) -> bool {
    let name = image
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Err(error) = wallpaper::set_desktop_wallpaper(image) {
        push_notification("Wallpaper Failed", format!("{name}: {error}"));
        return false;
    }
    if announce {
        push_notification("Wallpaper Set", name);
    }
    if let Err(error) = wallpaper_changed() {
        push_notification("Could not recolour from the wallpaper", error);
    }
    true
}

fn wallpaper_from_text(text: &str) -> PathBuf {
    let path = watcher::expand_tilde(text);
    PathBuf::from(path.to_string_lossy().replace('/', "\\"))
}

fn repaint() {
    let _ = wm::dispatch(WmCommand::RefreshTheme);
    notify_wm_or_theme_changed();
}

fn scheme_path() -> Result<PathBuf, String> {
    let configured = crate::paths::RuntimePaths::current()
        .config_path()
        .and_then(|p| load_config(&p).ok())
        .and_then(|cfg| cfg.island.wm.dotfiles.caelestia_scheme_json);
    watcher::candidate_path(configured.as_deref(), SCHEME_FILE)
        .ok_or_else(|| "USERPROFILE not set".to_owned())
}

fn scheme_field(text: &str, key: &str) -> Option<String> {
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    Some(root.get(key)?.as_str()?.to_owned())
}

fn scheme_colour(text: &str, key: &str) -> Option<String> {
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    Some(root.get("colours")?.get(key)?.as_str()?.to_owned())
}

fn preset_json(preset: &SchemePreset) -> String {
    wallpaper::export_caelestia_scheme_json(preset.scheme.into(), preset.id, preset.scheme.light)
}

fn write_dynamic(path: &Path) -> Result<(), String> {
    let light = is_light(path);
    write_if_changed(
        path,
        &dynamic_json(wallpaper::wallpaper_scheme(light)?, light),
    )
}

/// The file's light or dark mode, which a recolour keeps.
fn is_light(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| scheme_field(&text, "mode"))
        .is_some_and(|mode| mode.eq_ignore_ascii_case("light"))
}

fn dynamic_json(scheme: CaelestiaScheme, light: bool) -> String {
    wallpaper::export_caelestia_scheme_json(scheme, "dynamic", light)
}

/// Replaces the file in one step, so a reader never sees half of it.
fn write_if_changed(path: &Path, text: &str) -> Result<(), String> {
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    if std::fs::read_to_string(path).is_ok_and(|old| old == text) {
        return Ok(());
    }
    let fail = |e: std::io::Error| format!("failed to write {}: {e}", path.display());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(fail)?;
    }
    let temp = path.with_extension("tmp");
    std::fs::write(&temp, text).map_err(fail)?;
    std::fs::rename(&temp, path).map_err(fail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_built_in_theme_survives_the_file_unchanged() {
        for preset in termielle_wm::schemes::PRESETS {
            let read = scheme_from_json(&preset_json(preset)).unwrap();
            assert_eq!(read, preset.scheme.into(), "{}", preset.id);
            let mut old: serde_json::Value = serde_json::from_str(&preset_json(preset)).unwrap();
            let mut other = old.clone();
            other["colours"]["error"] = "123456".into();
            let read = scheme_from_json(&other.to_string()).unwrap();
            assert_eq!(read.danger, [0x56, 0x34, 0x12, 255]);
            assert_eq!(read.bar_tint, preset.scheme.bar_tint, "{}", preset.id);
            let colours = old["colours"].as_object_mut().unwrap();
            colours.remove("error");
            colours.remove("onError");
            let read = scheme_from_json(&old.to_string()).unwrap();
            assert_eq!(read, preset.scheme.into(), "{} without reds", preset.id);
        }
    }

    #[test]
    fn recolouring_keeps_light_mode() {
        let dir = std::env::temp_dir().join(format!("termielle-theming-{}", std::process::id()));
        let path = dir.join("caelestia").join("scheme.json");
        write_if_changed(&path, &preset_json(find_preset("caelestia-light").unwrap())).unwrap();
        let light = is_light(&path);
        write_if_changed(
            &path,
            &dynamic_json(wallpaper::scheme_from_hue(200.0, light), light),
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(scheme_field(&text, "name").as_deref(), Some("dynamic"));
        assert_eq!(scheme_field(&text, "mode").as_deref(), Some("light"));
    }

    #[test]
    fn a_linux_path_is_not_taken_for_a_windows_one() {
        assert!(!wallpaper_from_text("/home/me/wall.png\n").is_absolute());
        assert_eq!(
            wallpaper_from_text("C:/Pictures/wall.png\n"),
            Path::new(r"C:\Pictures\wall.png")
        );
    }
}
