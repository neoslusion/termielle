//! `hyprctl`-style local IPC control server and CLI client (`--ctl`).
//!
//! Exposes a dedicated owner-only Windows named pipe (`\\.\pipe\termielle-ctl-v1`)
//! so scripts, external keybind daemons, or the user can drive tiling, workspaces,
//! layouts, wallpaper theme reloads, and live JSON status queries without touching
//! the strict agent-event pipe (`termielle-v1`).

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use termielle_core::{load_config, save_config_atomic};
use termielle_wm::coverage::{Group, SkippedLine};
use termielle_wm::dotfiles::DotfileImport;
use termielle_wm::geometry::Direction;
use termielle_wm::snapshot::LayoutMode;
use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_NONE,
    OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_WAIT,
};
use windows::core::{PCWSTR, w};

use super::dotfiles;
use super::wm::{self, WmCommand};

const CTL_PIPE_NAME: PCWSTR = w!(r"\\.\pipe\termielle-ctl-v1");

/// Background control pipe server owned by `run_gui`.
pub(crate) struct CtlServer {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl CtlServer {
    pub(crate) fn spawn_with_callback(on_wake: impl Fn() + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let on_wake: Box<dyn Fn() + Send> = Box::new(on_wake);
        let handle = std::thread::Builder::new()
            .name("termielle-ctl".into())
            .spawn(move || serve_loop(stop_flag, on_wake))
            .ok();
        Self { stop, handle }
    }
}

impl Drop for CtlServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Poke the blocking ConnectNamedPipe once so the listener exits cleanly.
        let _ = send_raw_request("ping");
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve_loop(stop: Arc<AtomicBool>, on_wake: Box<dyn Fn() + Send>) {
    while !stop.load(Ordering::Acquire) {
        let pipe = unsafe {
            CreateNamedPipeW(
                CTL_PIPE_NAME,
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                4,
                4096,
                4096,
                0,
                None,
            )
        };
        if pipe == INVALID_HANDLE_VALUE {
            std::thread::sleep(std::time::Duration::from_millis(250));
            continue;
        }
        let connected = match unsafe { ConnectNamedPipe(pipe, None) } {
            Ok(()) => true,
            Err(err) => err.code() == ERROR_PIPE_CONNECTED.to_hresult(),
        };
        if connected && !stop.load(Ordering::Acquire) {
            if let Some(req) = read_line_from_pipe(pipe) {
                let response = handle_ctl_line(req.trim(), on_wake.as_ref());
                write_all_pipe(pipe, format!("{response}\n").as_bytes());
            }
        }
        unsafe {
            let _ = DisconnectNamedPipe(pipe);
            let _ = CloseHandle(pipe);
        }
    }
}

fn read_line_from_pipe(pipe: HANDLE) -> Option<String> {
    let mut buf = [0u8; 2048];
    let mut read = 0u32;
    let ok = unsafe { ReadFile(pipe, Some(&mut buf), Some(&mut read), None) }.is_ok();
    if !ok || read == 0 {
        return None;
    }
    let slice = &buf[..read as usize];
    let end = slice
        .iter()
        .position(|&b| b == b'\n')
        .unwrap_or(slice.len());
    Some(String::from_utf8_lossy(&slice[..end]).into_owned())
}

fn write_all_pipe(pipe: HANDLE, data: &[u8]) {
    let mut written = 0u32;
    let _ = unsafe { WriteFile(pipe, Some(data), Some(&mut written), None) };
}

fn handle_ctl_line(line: &str, on_wake: &dyn Fn()) -> String {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.is_empty() {
        return r#"{"ok":false,"error":"empty command"}"#.into();
    }
    match parts[0] {
        "ping" => r#"{"ok":true,"pong":true}"#.into(),
        "status" => {
            let snap = wm::latest_snapshot();
            serde_json::to_string(&snap).unwrap_or_else(|_| r#"{"ok":false}"#.into())
        }
        "reload-theme" => {
            crate::theme::wallpaper::invalidate_cache();
            let _ = crate::theme::wallpaper::refresh_scheme(false);
            let _ = wm::dispatch(WmCommand::RefreshTheme);
            crate::runtime::caelestia::notify_wm_or_theme_changed();
            on_wake();
            r#"{"ok":true,"action":"reload-theme"}"#.into()
        }
        "schemes" => {
            let mut names: Vec<&str> = termielle_wm::schemes::PRESETS
                .iter()
                .map(|p| p.id)
                .collect();
            names.push("dynamic");
            serde_json::json!({ "ok": true, "schemes": names }).to_string()
        }
        "scheme" => {
            let Some(raw) = parts.get(1) else {
                return r#"{"ok":false,"error":"expected scheme name (try --ctl schemes)"}"#.into();
            };
            let is_dynamic = crate::runtime::caelestia::theming::is_dynamic(raw);
            if !is_dynamic && termielle_wm::schemes::find_preset(raw).is_none() {
                return format!(
                    r#"{{"ok":false,"error":"unknown scheme {:?}; run --ctl schemes"}}"#,
                    raw
                );
            }
            if let Err(error) = crate::runtime::caelestia::theming::choose_scheme(raw) {
                return serde_json::json!({ "ok": false, "error": error }).to_string();
            }
            on_wake();
            format!(r#"{{"ok":true,"scheme":{}}}"#, serde_json::json!(raw))
        }
        "sync-dotfiles" => {
            let paths = crate::paths::RuntimePaths::current();
            let cfg_path = paths
                .config_path()
                .unwrap_or_else(|| std::path::PathBuf::from("config.json"));
            let mut cfg = load_config(&cfg_path).unwrap_or_default();
            match dotfiles::apply_synced_dotfiles(&mut cfg) {
                Ok(report) => {
                    let _ = save_config_atomic(&cfg_path, &cfg);
                    let _ = wm::dispatch(WmCommand::Reconfigure(Box::new(cfg.island.wm.clone())));
                    let _ = wm::dispatch(WmCommand::RefreshTheme);
                    crate::runtime::caelestia::notify_wm_or_theme_changed();
                    on_wake();
                    format!(
                        r#"{{"ok":true,"hyprland":{},"shell":{},"scheme":{},"rules":{},"keybinds":{}}}"#,
                        report.hyprland_loaded.is_some(),
                        report.shell_loaded.is_some(),
                        report.scheme_loaded.is_some(),
                        report.import.rules.len(),
                        report.import.keybinds.len(),
                    )
                }
                Err(error) => format!(r#"{{"ok":false,"error":{}}}"#, serde_json::json!(error)),
            }
        }
        "workspace" => match parts.get(1).and_then(|s| s.parse::<u8>().ok()) {
            Some(ws) if (1..=termielle_wm::MAX_WORKSPACES).contains(&ws) => {
                let ok = wm::dispatch(WmCommand::SwitchWorkspace(ws));
                format!(r#"{{"ok":{ok},"workspace":{ws}}}"#)
            }
            _ => r#"{"ok":false,"error":"expected workspace 1..100"}"#.into(),
        },
        "move-to-workspace" => match parts.get(1).and_then(|s| s.parse::<u8>().ok()) {
            Some(ws) if (1..=termielle_wm::MAX_WORKSPACES).contains(&ws) => {
                let follow = parts.get(2).is_some_and(|s| *s == "follow");
                let ok = wm::dispatch(WmCommand::MoveToWorkspace { target: ws, follow });
                format!(r#"{{"ok":{ok},"workspace":{ws},"follow":{follow}}}"#)
            }
            _ => r#"{"ok":false,"error":"expected workspace 1..100"}"#.into(),
        },
        "focus" => match parts.get(1).and_then(|s| Direction::parse(s)) {
            Some(dir) => {
                let ok = wm::dispatch(WmCommand::Focus(dir));
                format!(r#"{{"ok":{ok}}}"#)
            }
            None => r#"{"ok":false,"error":"expected left|right|up|down"}"#.into(),
        },
        "swap" => match parts.get(1).and_then(|s| Direction::parse(s)) {
            Some(dir) => {
                let ok = wm::dispatch(WmCommand::Swap(dir));
                format!(r#"{{"ok":{ok}}}"#)
            }
            None => r#"{"ok":false,"error":"expected left|right|up|down"}"#.into(),
        },
        "toggle-float" => format!(r#"{{"ok":{}}}"#, wm::dispatch(WmCommand::ToggleFloat)),
        "toggle-monocle" => format!(r#"{{"ok":{}}}"#, wm::dispatch(WmCommand::ToggleMonocle)),
        "toggle-split" => format!(r#"{{"ok":{}}}"#, wm::dispatch(WmCommand::ToggleSplit)),
        "lock-group" => format!(r#"{{"ok":{}}}"#, wm::dispatch(WmCommand::LockGroup(None))),
        "toggle-group" => format!(r#"{{"ok":{}}}"#, wm::dispatch(WmCommand::ToggleGroup)),
        "ungroup" => format!(r#"{{"ok":{}}}"#, wm::dispatch(WmCommand::Ungroup)),
        "cycle-group" => {
            let delta = if parts
                .get(1)
                .is_some_and(|s| *s == "b" || *s == "prev" || *s == "-1")
            {
                -1
            } else {
                1
            };
            format!(r#"{{"ok":{}}}"#, wm::dispatch(WmCommand::CycleGroup(delta)))
        }
        "cycle-window" => {
            let delta = if parts.get(1).is_some_and(|s| *s == "prev" || *s == "-1") {
                -1
            } else {
                1
            };
            format!(
                r#"{{"ok":{}}}"#,
                wm::dispatch(WmCommand::CycleWindow(delta))
            )
        }
        "cycle-layout" => format!(r#"{{"ok":{}}}"#, wm::dispatch(WmCommand::CycleLayout)),
        "layout" => match parts.get(1).and_then(|s| LayoutMode::parse(s)) {
            Some(mode) => format!(r#"{{"ok":{}}}"#, wm::dispatch(WmCommand::SetLayout(mode))),
            None => r#"{"ok":false,"error":"expected dwindle|master|monocle"}"#.into(),
        },
        "resize" => match parts.get(1).and_then(|s| s.parse::<f32>().ok()) {
            Some(delta) if delta.is_finite() => {
                format!(r#"{{"ok":{}}}"#, wm::dispatch(WmCommand::Resize(delta)))
            }
            _ => r#"{"ok":false,"error":"expected numeric delta (e.g. 0.05 or -0.05)"}"#.into(),
        },
        "close" => format!(r#"{{"ok":{}}}"#, wm::dispatch(WmCommand::CloseFocused)),
        "retile" => format!(r#"{{"ok":{}}}"#, wm::dispatch(WmCommand::Retile)),
        "toggle-launcher" => format!(
            r#"{{"ok":{}}}"#,
            crate::runtime::caelestia::toggle_launcher()
        ),
        "toggle-dashboard" => format!(
            r#"{{"ok":{}}}"#,
            crate::runtime::caelestia::toggle_dashboard()
        ),
        "toggle-quick-settings" => format!(
            r#"{{"ok":{}}}"#,
            crate::runtime::caelestia::toggle_quick_settings()
        ),
        "clear-notifs" => {
            crate::runtime::caelestia::clear_notifications();
            r#"{"ok":true,"action":"clear-notifs"}"#.into()
        }
        "notify" => {
            let rest = line.strip_prefix("notify").unwrap_or("").trim();
            let (title, body) = match rest.split_once('|') {
                Some((t, b)) => (t.trim(), b.trim()),
                None => match rest.split_once(' ') {
                    Some((t, b)) => (t.trim(), b.trim()),
                    None => (rest, ""),
                },
            };
            if title.is_empty() {
                r#"{"ok":false,"error":"usage: --ctl notify <title> [| body]"}"#.into()
            } else {
                crate::runtime::caelestia::push_notification(title, body);
                r#"{"ok":true,"action":"notify"}"#.into()
            }
        }
        "sync-wallpaper" => match crate::runtime::caelestia::theming::choose_scheme("dynamic") {
            Ok(path) => {
                crate::runtime::caelestia::push_notification(
                    "Wallpaper Palette Synced",
                    path.display().to_string(),
                );
                on_wake();
                serde_json::json!({ "ok": true, "path": path.display().to_string() }).to_string()
            }
            Err(err) => serde_json::json!({ "ok": false, "error": err }).to_string(),
        },
        "toggle-session" => format!(
            r#"{{"ok":{}}}"#,
            crate::runtime::caelestia::toggle_session()
        ),
        "toggle-settings" => format!(
            r#"{{"ok":{}}}"#,
            crate::runtime::caelestia::toggle_settings()
        ),
        "toggle-sidebar" => format!(
            r#"{{"ok":{}}}"#,
            crate::runtime::caelestia::toggle_sidebar()
        ),
        "toggle-window-info" => format!(
            r#"{{"ok":{}}}"#,
            crate::runtime::caelestia::toggle_window_info()
        ),
        "toggle-special" => {
            let name = parts.get(1).copied().unwrap_or("special").to_owned();
            let ok = wm::dispatch(WmCommand::ToggleSpecialWorkspace(name.clone()));
            format!(r#"{{"ok":{ok},"special":{}}}"#, serde_json::json!(name))
        }
        "move-to-special" => {
            let name = parts.get(1).copied().unwrap_or("special").to_owned();
            let ok = wm::dispatch(WmCommand::MoveToSpecialWorkspace(name.clone()));
            format!(r#"{{"ok":{ok},"special":{}}}"#, serde_json::json!(name))
        }
        "focus-monitor" => match parts.get(1).and_then(|s| Direction::parse(s)) {
            Some(dir) => format!(r#"{{"ok":{}}}"#, wm::dispatch(WmCommand::FocusMonitor(dir))),
            None => r#"{"ok":false,"error":"expected left|right|up|down"}"#.into(),
        },
        // ---- hyprctl-compatible JSON queries & dispatcher -----------------
        "clients" => {
            let clients = wm::latest_clients();
            serde_json::to_string(&clients).unwrap_or_else(|_| "[]".into())
        }
        "activewindow" => {
            let active = wm::latest_clients().into_iter().find(|c| c.focused);
            match active {
                Some(client) => serde_json::to_string(&client).unwrap_or_else(|_| "{}".into()),
                None => "{}".into(),
            }
        }
        "workspaces" => {
            let snap = wm::latest_snapshot();
            serde_json::to_string(&snap.workspaces).unwrap_or_else(|_| "[]".into())
        }
        "monitors" => {
            let monitors = wm::latest_monitors();
            serde_json::to_string(&monitors).unwrap_or_else(|_| "[]".into())
        }
        "dispatch" => handle_hypr_dispatch(&parts[1..]),
        other => format!(r#"{{"ok":false,"error":"unknown ctl command: {other}"}}"#),
    }
}

fn handle_hypr_dispatch(args: &[&str]) -> String {
    let Some(&verb) = args.first() else {
        return r#"{"ok":false,"error":"expected hyprctl dispatcher name"}"#.into();
    };
    let rest = if args.len() > 1 {
        args[1..].join(" ")
    } else {
        String::new()
    };
    let cmd =
        termielle_wm::dotfiles::parse_dispatcher(verb, &rest).map(|a| wm::bind_action_to_cmd(&a));
    match cmd {
        Some(c) => format!(r#"{{"ok":{}}}"#, wm::dispatch(c)),
        None => format!(r#"{{"ok":false,"error":"unsupported hyprctl dispatch: {verb}"}}"#),
    }
}

/// Executes `--ctl <args...>` from CLI and returns process exit code.
pub(crate) fn run_ctl_cli(args: &[String], config_path: &Path) -> i32 {
    // Allow hyprctl-style `-j` / `--json` prefix transparently (all responses are JSON).
    let args: &[String] = if args.first().is_some_and(|a| a == "-j" || a == "--json") {
        &args[1..]
    } else {
        args
    };
    if args.is_empty() {
        eprintln!(
            "Usage: termielle-app --ctl [-j] <status|clients|activewindow|workspaces|monitors|dispatch <verb> [arg]|workspace N|move-to-workspace N [follow]|toggle-special [name]|move-to-special [name]|focus-monitor DIR|focus DIR|swap DIR|toggle-float|toggle-monocle|toggle-split|cycle-layout|layout MODE|resize DELTA|close|retile|scheme NAME|schemes|reload-theme|apply-preset caelestia|import-dotfiles|dotfiles-report|sync-dotfiles|export-dotfiles DIR>"
        );
        return 2;
    }
    if args[0] == "apply-preset" {
        return apply_preset(args.get(1).map(String::as_str), config_path);
    }
    if args[0] == "import-dotfiles" {
        return import_dotfiles_cli(&args[1..], config_path);
    }
    if args[0] == "dotfiles-report" {
        return dotfiles_report_cli(config_path);
    }
    if args[0] == "export-dotfiles" {
        return export_dotfiles_cli(args.get(1).map(String::as_str), config_path);
    }
    let command = args.join(" ");
    match send_raw_request(&command) {
        Ok(reply) => {
            println!("{reply}");
            if reply.contains(r#""ok":false"#) {
                1
            } else {
                0
            }
        }
        Err(error) => {
            if args[0] == "sync-dotfiles" {
                // Offline fallback: sync config on disk even if Termielle isn't running yet.
                return import_dotfiles_cli(&[], config_path);
            }
            eprintln!("termielle ctl failed: {error}");
            1
        }
    }
}

fn import_dotfiles_cli(args: &[String], config_path: &Path) -> i32 {
    let mut config = load_config(config_path).unwrap_or_default();
    if !config.island.wm.enabled {
        config.apply_caelestia_preset();
    }
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--hypr" | "--hyprland" => {
                if let Some(val) = args.get(i + 1) {
                    config.island.wm.dotfiles.hyprland_conf = Some(val.clone());
                    i += 1;
                }
            }
            "--shell" => {
                if let Some(val) = args.get(i + 1) {
                    config.island.wm.dotfiles.caelestia_shell_json = Some(val.clone());
                    i += 1;
                }
            }
            "--scheme" => {
                if let Some(val) = args.get(i + 1) {
                    config.island.wm.dotfiles.caelestia_scheme_json = Some(val.clone());
                    i += 1;
                }
            }
            "--keep-super" => {
                config.island.wm.dotfiles.map_super_to_alt = false;
            }
            other if !other.starts_with('-') => {
                if other.ends_with(".conf") {
                    config.island.wm.dotfiles.hyprland_conf = Some(other.to_owned());
                } else if other.ends_with("scheme.json") {
                    config.island.wm.dotfiles.caelestia_scheme_json = Some(other.to_owned());
                } else if other.ends_with(".json") {
                    config.island.wm.dotfiles.caelestia_shell_json = Some(other.to_owned());
                }
            }
            _ => {}
        }
        i += 1;
    }
    config.island.wm.dotfiles.enabled = true;

    match dotfiles::apply_synced_dotfiles(&mut config) {
        Ok(report) => {
            if let Err(error) = save_config_atomic(config_path, &config) {
                eprintln!("Failed to save config: {error}");
                return 1;
            }
            println!("Synced dotfiles into {}:", config_path.display());
            if let Some(p) = &report.hyprland_loaded {
                println!("  hyprland.conf : {}", p.display());
            }
            if let Some(p) = &report.shell_loaded {
                println!("  shell.json    : {}", p.display());
            }
            if let Some(p) = &report.scheme_loaded {
                println!("  scheme.json   : {}", p.display());
            }
            if !report.loaded_any() {
                println!(
                    "  (no dotfiles found yet; place files at ~/.config/hypr/hyprland.conf, ~/.config/caelestia/shell.json, or pass paths explicitly)"
                );
            } else {
                println!(
                    "  applied: gaps={}/{}, border={}px (r={}), layout={:?}, rules={}, keybinds={}",
                    config.island.wm.gaps_in,
                    config.island.wm.gaps_out,
                    config.island.wm.border_width,
                    config.island.wm.border_radius,
                    config.island.wm.default_layout,
                    config.island.wm.rules.len(),
                    config.island.wm.keybinds.len(),
                );
                let skipped = report.import.coverage.skipped.len();
                if skipped > 0 {
                    println!(
                        "  {skipped} settings not used; `termielle-app --ctl dotfiles-report` says why"
                    );
                }
            }
            // Only poke the live GUI instance when editing the active user config.
            let is_live_cfg = crate::paths::RuntimePaths::current()
                .config_path()
                .is_some_and(|p| p == config_path);
            if is_live_cfg {
                let _ = send_raw_request("sync-dotfiles");
            }
            0
        }
        Err(error) => {
            eprintln!("Dotfile import failed: {error}");
            1
        }
    }
}

/// Lists the dotfile lines Termielle doesn't use and why. Changes nothing.
fn dotfiles_report_cli(config_path: &Path) -> i32 {
    let config = match load_config(config_path) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("Failed to read {}: {error}", config_path.display());
            return 1;
        }
    };
    let report = match dotfiles::load_dotfiles(&config.island.wm.dotfiles) {
        Ok(report) => report,
        Err(error) => {
            eprintln!("Failed to read the dotfiles: {error}");
            return 1;
        }
    };
    if !report.loaded_any() {
        println!("No dotfiles found.");
        return 0;
    }
    let DotfileImport {
        coverage, notes, ..
    } = &report.import;
    println!(
        "{} settings used, {} not used.",
        coverage.used,
        coverage.skipped.len()
    );
    if let Some(note) = notes
        .iter()
        .find(|n| n.starts_with(termielle_wm::dotfiles::LUA_STOPPED))
    {
        println!("WARNING: the settings after this error were not read, nor counted above.");
        println!("  {}", note.lines().next().unwrap_or(note));
    }
    if let Some(fonts) = &report.import.fonts {
        match crate::animation::dwrite::missing(fonts) {
            Ok(missing) if missing.is_empty() => {}
            Ok(missing) => println!(
                "WARNING: these fonts are not installed, so all text keeps Windows' own font: {}",
                missing.join(", ")
            ),
            Err(error) => println!("WARNING: could not look up the fonts: {error}"),
        }
    }
    let mut groups: BTreeMap<Group, BTreeMap<&str, Vec<&SkippedLine>>> = BTreeMap::new();
    for skipped in &coverage.skipped {
        groups
            .entry(skipped.group)
            .or_default()
            .entry(&skipped.reason)
            .or_default()
            .push(skipped);
    }
    for (group, reasons) in &groups {
        let title = match group {
            Group::Yet => "Could work, but isn't built yet",
            Group::Windows => "Left to Windows",
            Group::Cannot => "Can't work on Windows",
            Group::Unknown => "Not understood",
        };
        let count: usize = reasons.values().map(Vec::len).sum();
        println!("\n== {title} ({count})");
        for (reason, lines) in reasons {
            if !reason.is_empty() {
                println!("  {reason}:");
            }
            for l in lines {
                let place = match l.line {
                    0 => l.file.clone(),
                    n => format!("{}:{n}", l.file),
                };
                println!("    {place:<20} {}", l.text);
            }
        }
    }
    // Notes on a single line are already listed with that line.
    let mut others = notes
        .iter()
        .filter(|n| {
            !coverage
                .skipped
                .iter()
                .any(|s| !s.reason.is_empty() && n.starts_with(&s.reason))
        })
        .peekable();
    if others.peek().is_some() {
        println!("\n== Other notes");
        for note in others {
            println!("  {note}");
        }
    }
    0
}

fn export_dotfiles_cli(dir: Option<&str>, config_path: &Path) -> i32 {
    let Some(dir) = dir else {
        eprintln!("Usage: termielle-app --ctl export-dotfiles <output-directory>");
        return 2;
    };
    let config = load_config(config_path).unwrap_or_default();
    match dotfiles::export_dotfiles(&config, Path::new(dir)) {
        Ok((hypr, shell)) => {
            println!("Exported Linux-compatible dotfiles:");
            println!("  {}", hypr.display());
            println!("  {}", shell.display());
            0
        }
        Err(error) => {
            eprintln!("Export failed: {error}");
            1
        }
    }
}

/// Applies a named shell preset (`caelestia`) to `config_path` atomically.
pub(crate) fn apply_preset(name: Option<&str>, config_path: &Path) -> i32 {
    match name {
        Some("caelestia") => {
            let mut config = load_config(config_path).unwrap_or_default();
            config.apply_caelestia_preset();
            match save_config_atomic(config_path, &config) {
                Ok(()) => {
                    println!(
                        "Applied Hyprland + Caelestia preset to {}",
                        config_path.display()
                    );
                    0
                }
                Err(error) => {
                    eprintln!("Failed to save config: {error}");
                    1
                }
            }
        }
        other => {
            eprintln!("Unknown preset {:?}. Supported presets: caelestia", other);
            2
        }
    }
}

fn send_raw_request(request: &str) -> Result<String, String> {
    let pipe = unsafe {
        CreateFileW(
            CTL_PIPE_NAME,
            (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }
    .map_err(|e| format!("could not connect to Termielle control pipe: {e}"))?;

    let payload = format!("{request}\n");
    write_all_pipe(pipe, payload.as_bytes());

    let mut file = unsafe {
        use std::os::windows::io::FromRawHandle;
        std::fs::File::from_raw_handle(pipe.0)
    };
    let _ = file.flush();
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("read failed: {e}"))?;
    Ok(line.trim().to_owned())
}
