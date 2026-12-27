//! Lightweight, lock-free dotfile change detector for `~/.config/hypr/`,
//! `~/.config/caelestia/shell.json`, and Caelestia's theme and wallpaper files
//! in `~/.local/state/caelestia`.
//!
//! Uses metadata mtime + byte-size fingerprinting instead of holding open
//! directory handles so Windows editors never hit sharing violations on save.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::SystemTime;

use termielle_core::DotfilesConfig;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
    FILE_NOTIFY_CHANGE_SIZE, FindCloseChangeNotification, FindFirstChangeNotificationW,
    FindNextChangeNotification,
};
use windows::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::{HSTRING, PCWSTR};

use super::theming::{SCHEME_FILE, WALLPAPER_FILE};

type Files = BTreeMap<PathBuf, (Option<SystemTime>, u64)>;

#[derive(Default)]
struct Fingerprint {
    config: Files,
    scheme: Files,
    wallpaper: Files,
}

/// Which files changed since the last look.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Changed {
    pub config: bool,
    pub scheme: bool,
    pub wallpaper: bool,
}

/// Tracks Hyprland + Caelestia dotfile modifications and signals when to hot-reload.
#[derive(Default)]
pub(crate) struct DotfileWatcher {
    last: Option<Fingerprint>,
}

impl DotfileWatcher {
    /// Captures the current dotfile state; returns what changed since the
    /// previous poll (nothing on the initial baseline).
    pub(crate) fn poll_changed(&mut self, cfg: &DotfilesConfig) -> Changed {
        let snap = compute_fingerprint(cfg);
        let changed = self
            .last
            .as_ref()
            .map_or_else(Changed::default, |prev| Changed {
                config: prev.config != snap.config,
                scheme: prev.scheme != snap.scheme,
                wallpaper: prev.wallpaper != snap.wallpaper,
            });
        self.last = Some(snap);
        changed
    }

    pub(crate) fn reset(&mut self) {
        self.last = None;
    }
}

pub(super) fn expand_tilde(raw: &str) -> PathBuf {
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

pub(super) fn candidate_path(configured: Option<&str>, fallback_rel: &str) -> Option<PathBuf> {
    if let Some(raw) = configured {
        return Some(expand_tilde(raw));
    }
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(PathBuf::from(home).join(fallback_rel))
}

fn record_file(map: &mut Files, path: &Path) {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.is_file() {
            map.insert(path.to_path_buf(), (meta.modified().ok(), meta.len()));
        }
    }
}

fn record_dir_shallow(map: &mut Files, dir: &Path, depth: u8) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                if path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    e.eq_ignore_ascii_case("conf") || e.eq_ignore_ascii_case("json")
                }) {
                    map.insert(path, (meta.modified().ok(), meta.len()));
                }
            } else if meta.is_dir() && depth > 0 {
                record_dir_shallow(map, &path, depth - 1);
            }
        }
    }
}

/// User overrides that Caelestia's hyprland.conf or hyprland.lua loads.
fn record_user_overrides(map: &mut Files, dir: &Path) {
    for name in [
        "hypr-vars.conf",
        "hypr-user.conf",
        "hypr-vars.lua",
        "hypr-user.lua",
    ] {
        record_file(map, &dir.join(name));
    }
}

fn compute_fingerprint(cfg: &DotfilesConfig) -> Fingerprint {
    let mut snap = Fingerprint::default();
    let entries = &mut snap.config;
    if let Some(hypr) = candidate_path(cfg.hyprland_conf.as_deref(), r".config\hypr\hyprland.conf")
    {
        record_file(entries, &hypr);
        if let Some(parent) = hypr.parent() {
            record_dir_shallow(entries, parent, 2);
        }
    }
    if let Some(shell) = candidate_path(
        cfg.caelestia_shell_json.as_deref(),
        r".config\caelestia\shell.json",
    ) {
        record_file(entries, &shell);
        record_file(entries, &shell.with_file_name("shell-tokens.json"));
    }
    if let Some(dir) = candidate_path(None, r".config\caelestia") {
        record_user_overrides(entries, &dir);
    }
    if let Some(scheme) = candidate_path(cfg.caelestia_scheme_json.as_deref(), SCHEME_FILE) {
        record_file(&mut snap.scheme, &scheme);
    }
    if let Some(wallpaper) = candidate_path(None, WALLPAPER_FILE) {
        record_file(&mut snap.wallpaper, &wallpaper);
    }
    snap
}

/// Existing directories that hold the dotfiles watched by [`DotfileWatcher`].
pub(crate) fn watched_dirs(cfg: &DotfilesConfig) -> Vec<(PathBuf, bool)> {
    let mut out: Vec<(PathBuf, bool)> = Vec::new();
    let mut push = |dir: PathBuf, subtree: bool| {
        if !dir.is_dir() {
            return;
        }
        if let Some(existing) = out.iter_mut().find(|(d, _)| *d == dir) {
            existing.1 |= subtree;
        } else {
            out.push((dir, subtree));
        }
    };
    if let Some(hypr) = candidate_path(cfg.hyprland_conf.as_deref(), r".config\hypr\hyprland.conf")
        && let Some(parent) = hypr.parent()
    {
        push(parent.to_path_buf(), true);
    }
    if let Some(shell) = candidate_path(
        cfg.caelestia_shell_json.as_deref(),
        r".config\caelestia\shell.json",
    ) && let Some(parent) = shell.parent()
    {
        push(parent.to_path_buf(), false);
    }
    if let Some(dir) = candidate_path(None, r".config\caelestia") {
        push(dir, false);
    }
    if let Some(scheme) = candidate_path(cfg.caelestia_scheme_json.as_deref(), SCHEME_FILE)
        && let Some(parent) = scheme.parent()
    {
        push(parent.to_path_buf(), true);
    }
    if let Some(wall) = candidate_path(None, WALLPAPER_FILE)
        && let Some(parent) = wall.parent()
    {
        push(parent.to_path_buf(), false);
    }
    out
}

struct StopEvent(HANDLE);
// Kernel event handles have no thread affinity; `Drop` runs only after the
// watcher thread has joined.
unsafe impl Send for StopEvent {}
unsafe impl Sync for StopEvent {}

impl Drop for StopEvent {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct ChangeHandles(Vec<HANDLE>);
// Change-notification handles can be waited on and closed from the watcher
// thread that owns this wrapper.
unsafe impl Send for ChangeHandles {}

impl Drop for ChangeHandles {
    fn drop(&mut self) {
        for &h in &self.0 {
            let _ = unsafe { FindCloseChangeNotification(h) };
        }
    }
}

/// Kernel-blocked directory change watcher (`FindFirstChangeNotificationW`).
/// Sleeps at 0% CPU until a watched directory changes; stops cleanly on drop.
pub(crate) struct DirChangeWatcher {
    stop: Arc<StopEvent>,
    thread: Option<JoinHandle<()>>,
}

impl DirChangeWatcher {
    pub(crate) fn start(
        dirs: Vec<(PathBuf, bool)>,
        wake: impl Fn() + Send + 'static,
    ) -> Option<Self> {
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_SIZE
            | FILE_NOTIFY_CHANGE_LAST_WRITE;
        let mut owned = ChangeHandles(Vec::new());
        for (dir, subtree) in dirs {
            if !dir.is_dir() {
                continue;
            }
            let wide = HSTRING::from(dir.as_os_str());
            if let Ok(handle) = unsafe { FindFirstChangeNotificationW(&wide, subtree, filter) }
                && !handle.is_invalid()
            {
                owned.0.push(handle);
            }
        }
        if owned.0.is_empty() {
            return None;
        }
        let stop_raw = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.ok()?;
        let stop = Arc::new(StopEvent(stop_raw));
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("termielle-dir-watch".into())
            .spawn(move || {
                let mut handles = Vec::with_capacity(owned.0.len() + 1);
                handles.push(thread_stop.0);
                handles.extend_from_slice(&owned.0);
                loop {
                    let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                    let idx = wait.0.saturating_sub(WAIT_OBJECT_0.0) as usize;
                    if idx == 0 || idx >= handles.len() {
                        break;
                    }
                    // Rearm the signaled handle before debouncing so writes
                    // arriving during the debounce window are not missed.
                    if unsafe { FindNextChangeNotification(handles[idx]) }.is_err() {
                        break;
                    }
                    // Coalesce multi-step atomic saves (write temp + rename).
                    if unsafe { WaitForSingleObject(thread_stop.0, 100) } == WAIT_OBJECT_0 {
                        break;
                    }
                    wake();
                }
                drop(owned);
            })
            .ok()?;
        Some(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for DirChangeWatcher {
    fn drop(&mut self) {
        let _ = unsafe { SetEvent(self.stop.0) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_overrides_are_watched_in_conf_and_lua_form() {
        let dir = std::env::temp_dir().join(format!("termielle-overrides-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let names = [
            "hypr-user.conf",
            "hypr-user.lua",
            "hypr-vars.conf",
            "hypr-vars.lua",
        ];
        for name in names {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        let mut files = Files::default();
        record_user_overrides(&mut files, &dir);
        let _ = std::fs::remove_dir_all(&dir);
        let watched: Vec<_> = files.keys().filter_map(|p| p.file_name()).collect();
        assert_eq!(watched, names);
    }

    #[test]
    fn a_theme_change_is_told_apart_from_a_config_change() {
        let dir = std::env::temp_dir().join(format!("termielle-watcher-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("hypr")).unwrap();
        let file = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let cfg = DotfilesConfig {
            hyprland_conf: Some(file("hypr/hyprland.conf")),
            caelestia_shell_json: Some(file("shell.json")),
            caelestia_scheme_json: Some(file("scheme.json")),
            ..Default::default()
        };
        let mut watcher = DotfileWatcher::default();
        let first = watcher.poll_changed(&cfg);
        std::fs::write(dir.join("scheme.json"), "{}").unwrap();
        let theme = watcher.poll_changed(&cfg);
        std::fs::write(dir.join("hypr/hyprland.conf"), "x").unwrap();
        let config = watcher.poll_changed(&cfg);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(first, Changed::default());
        assert_eq!(
            theme,
            Changed {
                scheme: true,
                ..Default::default()
            }
        );
        assert_eq!(
            config,
            Changed {
                config: true,
                ..Default::default()
            }
        );
    }

    #[test]
    fn dir_change_watcher_wakes_on_file_write() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!("termielle-dirwatch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, rx) = mpsc::channel();
        let watcher = DirChangeWatcher::start(vec![(dir.clone(), false)], move || {
            let _ = tx.send(());
        })
        .expect("watcher starts on existing dir");
        std::fs::write(dir.join("config.json"), "{}").unwrap();
        assert!(
            rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "kernel directory watcher should fire after file write"
        );
        drop(watcher);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
