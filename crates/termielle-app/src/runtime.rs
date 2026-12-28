//! The entry point: command line, on/off marker, single instance and config,
//! then the Hyprland + Caelestia shell (`caelestia/`).

use std::fs::OpenOptions;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::log::{BoundedLog, LogComponent, LogEvent, LogLevel, LogRecord};
use crate::paths::RuntimePaths;
use crate::theme;
use termielle_core::{AppConfig, load_config};
use termielle_ipc::DEFAULT_PIPE_NAME;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_PATH_NOT_FOUND, GetLastError, HANDLE, SetLastError,
    WIN32_ERROR,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CreateMutexW, DETACHED_PROCESS, GetCurrentProcess,
    GetExitCodeProcess, OpenMutexW, OpenProcess, PROCESS_ACCESS_RIGHTS,
    SYNCHRONIZATION_SYNCHRONIZE, SetProcessWorkingSetSize, WaitForSingleObject,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::core::PCWSTR;

pub(crate) mod caelestia;
mod ctl;
mod dotfiles;
pub(crate) use termielle_compose::layered;
pub(crate) mod wm;
mod worker;

/// `SYNCHRONIZE` from winnt.h (0x00100000). The `windows` crate does not bind
/// the constant, and the watchdog needs nothing else from the process.
const PROCESS_SYNCHRONIZE_ACCESS: PROCESS_ACCESS_RIGHTS = PROCESS_ACCESS_RIGHTS(0x0010_0000);
/// `PROCESS_QUERY_LIMITED_INFORMATION` from winnt.h (0x1000), used by the
/// watchdog to read the parent's exit code for crash recovery.
const PROCESS_QUERY_LIMITED_ACCESS: PROCESS_ACCESS_RIGHTS = PROCESS_ACCESS_RIGHTS(0x1000);
/// Exit code returned when the shell thread catches a panic.
const PANIC_EXIT_CODE: i32 = 101;

/// `INFINITE` from winbase.h. The `windows` crate does not bind it, and a
/// watchdog that outlives its parent is exactly the wait that never times out.
const WAIT_FOREVER: u32 = u32::MAX;

#[derive(Default)]
struct Cli {
    pipe: Option<String>,
    config_path: Option<PathBuf>,
    restore_taskbar: bool,
    try_mode: bool,
    power: Option<bool>,
    power_only: bool,
    power_conflict: bool,
    watchdog_parent_pid: Option<u32>,
    watchdog_detach_pid: Option<u32>,
    ctl: Option<Vec<String>>,
    apply_preset: Option<String>,
}

impl Cli {
    /// The agent-event pipe: the `--pipe` value when given, else the default.
    fn endpoint(&self) -> String {
        self.pipe
            .clone()
            .unwrap_or_else(|| DEFAULT_PIPE_NAME.to_string())
    }

    fn has_conflict(&self) -> bool {
        self.power_conflict
            || (self.power.is_some() && self.restore_taskbar)
            || (self.try_mode && (self.power.is_some() || self.restore_taskbar))
    }

    fn parse(mut args: impl Iterator<Item = String>) -> Self {
        let mut cli = Self::default();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--enable" | "--enable-only" | "--disable" => {
                    let enabled = arg != "--disable";
                    cli.power_only |= arg == "--enable-only";
                    cli.power_conflict |= cli.power.is_some_and(|previous| previous != enabled);
                    cli.power = Some(enabled);
                }
                "--pipe" => cli.pipe = args.next(),
                "--config" => cli.config_path = args.next().map(PathBuf::from),
                "--restore-taskbar" => cli.restore_taskbar = true,
                "--try" => cli.try_mode = true,
                "--watchdog-parent-pid" => {
                    cli.watchdog_parent_pid = args.next().and_then(|value| value.parse().ok());
                }
                "--watchdog-detach" => {
                    cli.watchdog_detach_pid = args.next().and_then(|value| value.parse().ok());
                }
                "--apply-preset" => cli.apply_preset = args.next(),
                "--ctl" => {
                    cli.ctl = Some(args.collect());
                    break;
                }
                _ => {}
            }
        }
        cli
    }
}

/// Keeps `--try` safe alongside the untouched Windows desktop: never hide the
/// taskbar, never reserve work-area space, and never start the tiling WM.
pub(crate) fn apply_try_mode(config: &mut AppConfig) {
    config.island.bar.replace_taskbar = false;
    config.island.bar.reserve_space = false;
    config.island.wm.enabled = false;
}

/// Runs Termielle and returns the process exit code.
pub fn run() -> i32 {
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    // Before the panic hook below: a crash of the wallpaper's own process or
    // the short-lived watchdog trampoline must not disturb the taskbar.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(("--live-wallpaper", rest)) = args.split_first().map(|(a, r)| (a.as_str(), r)) {
        return crate::live_wallpaper::run(rest);
    }
    let cli = Cli::parse(std::env::args().skip(1));
    if let Some(pid) = cli.watchdog_detach_pid {
        detach_taskbar_watchdog(pid);
        return 0;
    }
    let paths = RuntimePaths::current();
    if let Some(directory) = paths.data_dir.as_ref() {
        let _ = std::fs::create_dir_all(directory);
    }

    // GUI-subsystem panics vanish silently; route them to a file so a hover
    // crash is diagnosable instead of looking like "it disappeared".
    // No data directory: panics still tear down the shell, just without a file.
    let panic_path = paths.data_dir.as_ref().map(|d| d.join("panic.log"));
    std::panic::set_hook(Box::new(move |info| {
        crate::bar::appbar::restore_taskbar();
        wm::recover_cloaked_windows();
        if let Some(path) = panic_path.as_ref() {
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                use std::io::Write;
                let _ = writeln!(f, "{} panic: {info}", now_ms());
                let _ = writeln!(
                    f,
                    "location: {}",
                    info.location().map(|l| l.to_string()).unwrap_or_default()
                );
                let _ = writeln!(f, "{}", std::backtrace::Backtrace::force_capture());
            }
        }
    }));

    if cli.has_conflict() {
        report_power_error("Use --enable, --disable, --try, and --restore-taskbar separately.");
        return 2;
    }
    // Recovery must run even when Termielle itself is deliberately off.
    if cli.restore_taskbar {
        run_taskbar_watchdog(cli.watchdog_parent_pid);
        return 0;
    }

    if let Some(preset) = cli.apply_preset.as_deref() {
        let cfg_path = cli
            .config_path
            .clone()
            .or_else(|| paths.config_path())
            .unwrap_or_else(|| PathBuf::from("config.json"));
        return ctl::apply_preset(Some(preset), &cfg_path);
    }

    if let Some(ctl_args) = cli.ctl.as_deref() {
        let cfg_path = cli
            .config_path
            .clone()
            .or_else(|| paths.config_path())
            .unwrap_or_else(|| PathBuf::from("config.json"));
        return ctl::run_ctl_cli(ctl_args, &cfg_path);
    }

    if !cli.try_mode {
        let Some(directory) = paths.power_directory() else {
            report_power_error("Termielle has no data directory in this environment.");
            return 1;
        };
        if let Some(enabled) = cli.power {
            if let Err(error) =
                crate::power::PowerStore::new(directory.clone()).set_enabled(enabled)
            {
                report_power_error(&format!(
                    "Couldn't change Termielle's on/off preference: {error}"
                ));
                return 1;
            }
            if !enabled || cli.power_only {
                return 0;
            }
        }
        match crate::power::PowerStore::new(directory).is_disabled() {
            Ok(true) => return 0,
            Ok(false) => {}
            Err(error) => {
                report_power_error(&format!(
                    "Couldn't read Termielle's on/off preference: {error}"
                ));
                return 1;
            }
        }
    }

    // One-time move of user state from the pre-0.2 location.
    migrate_legacy_data(&paths);

    // One Termielle per session: a second instance must neither appear nor
    // steal events. The claim is held for the whole process lifetime.
    // An explicit On may race the previous instance's graceful Off teardown.
    // Briefly wait for its claim; never force it out or launch a duplicate.
    let endpoint = cli.endpoint();
    let claim = if cli.power == Some(true) {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let claim = acquire_single_instance(&endpoint);
            if !matches!(claim, Err(code) if code == ERROR_ALREADY_EXISTS.0)
                || std::time::Instant::now() >= deadline
            {
                break claim;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    } else {
        acquire_single_instance(&endpoint)
    };
    let Ok(instance) = claim else {
        unsafe {
            unsafe extern "system" {
                fn AttachConsole(dw_process_id: u32) -> windows::core::BOOL;
            }
            let _ = AttachConsole(u32::MAX);
        }
        eprintln!("Another Termielle instance is already running.");
        return 0;
    };

    let log = Arc::new(Mutex::new(match paths.log_path() {
        Some(path) => BoundedLog::new(path, 1_048_576, 3),
        None => BoundedLog::disabled(),
    }));
    let _ = SHARED_LOG.set(Arc::clone(&log));

    let mut config = load_config_with_log(&log, cli.config_path.as_deref(), &paths);
    let _ = theme::wallpaper::set_named_scheme(config.island.wm.scheme.as_deref());
    if config.island.wm.dotfiles.enabled {
        if let Err(error) = dotfiles::apply_synced_dotfiles(&mut config) {
            eprintln!("dotfile sync skipped: {error}");
        }
    }

    if cli.try_mode {
        apply_try_mode(&mut config);
    } else if !config.island.bar.replace_taskbar && crate::bar::appbar::has_pending_restore() {
        // Recover any taskbar left hidden by an earlier crash.
        crate::bar::appbar::restore_taskbar_force();
    }

    config.island.clamp();
    let cfg_path = cli.config_path.or_else(|| paths.config_path());
    caelestia::agents::listen(endpoint, config.ready_hold_ms, config.busy_stall_ms);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        caelestia::run_standalone_shell(
            config,
            cfg_path,
            &paths,
            cli.try_mode,
            spawn_taskbar_watchdog,
        )
    }));
    drop(instance);
    let Ok(restart) = result else {
        crate::bar::appbar::restore_taskbar();
        wm::recover_cloaked_windows();
        return PANIC_EXIT_CODE;
    };
    if restart {
        if let Ok(exe) = std::env::current_exe() {
            let _ = Command::new(exe)
                .args(std::env::args_os().skip(1).filter(|arg| arg != "--enable"))
                .spawn();
        }
    }
    0
}

/// Starts the helper that hands the taskbar and cloaked windows back if this
/// process dies without getting to its own teardown. Launches a short-lived
/// trampoline (`--watchdog-detach`) that exits immediately so the real watchdog
/// is orphaned from our process tree and survives Task Manager's "End process
/// tree". Spawned at most once per process.
fn spawn_taskbar_watchdog() {
    static SPAWNED: AtomicBool = AtomicBool::new(false);
    if SPAWNED.swap(true, Ordering::Relaxed) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let pid = std::process::id().to_string();
    let _ = Command::new(exe)
        .args(["--watchdog-detach", &pid])
        .creation_flags(CREATE_NEW_PROCESS_GROUP.0 | DETACHED_PROCESS.0)
        .spawn();
}

/// Trampoline invoked with `--watchdog-detach <pid>`: spawns the detached
/// watchdog process and exits right away so the watchdog has no live parent in
/// Termielle's process tree.
fn detach_taskbar_watchdog(parent_pid: u32) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let pid = parent_pid.to_string();
    let _ = Command::new(exe)
        .args(["--restore-taskbar", "--watchdog-parent-pid", &pid])
        .creation_flags(CREATE_NEW_PROCESS_GROUP.0 | DETACHED_PROCESS.0)
        .spawn();
}

fn should_auto_restart(exit_code: Option<u32>, lived: Duration, disabled: bool) -> bool {
    !disabled
        && lived > Duration::from_secs(60)
        && exit_code.is_some_and(|code| code == PANIC_EXIT_CODE as u32 || code >= 0xC000_0000)
}

fn run_taskbar_watchdog(parent_pid: Option<u32>) {
    if let Some(pid) = parent_pid {
        // Trim idle working set so the waiting watchdog costs next to nothing.
        unsafe {
            let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
        }
        let (exit_code, lived) = wait_for_process_exit(pid);
        // Give a replacement instance time to claim the instance lock.
        std::thread::sleep(Duration::from_millis(500));
        if another_termielle_active(pid) {
            return;
        }
        wm::recover_cloaked_windows();
        let restored = crate::bar::appbar::restore_taskbar_force();
        if restored {
            std::thread::sleep(Duration::from_secs(2));
            crate::bar::appbar::settle_taskbar();
        }
        let disabled = RuntimePaths::current()
            .power_directory()
            .and_then(|dir| crate::power::is_disabled(&dir).ok())
            .unwrap_or(false);
        if should_auto_restart(exit_code, lived, disabled) && !another_termielle_active(pid) {
            std::thread::sleep(Duration::from_millis(1500));
            if !another_termielle_active(pid) {
                if let Ok(exe) = std::env::current_exe() {
                    let _ = Command::new(exe)
                        .creation_flags(CREATE_NEW_PROCESS_GROUP.0 | DETACHED_PROCESS.0)
                        .spawn();
                }
                return;
            }
        }
        if !restored {
            // Explorer may be down or restarting; retry for up to 60 seconds.
            for _ in 0..60 {
                if !crate::bar::appbar::has_pending_restore() || another_termielle_active(pid) {
                    break;
                }
                std::thread::sleep(Duration::from_secs(1));
                if crate::bar::appbar::restore_taskbar_force() {
                    break;
                }
            }
        }
        return;
    }
    wm::recover_cloaked_windows();
    let _ = crate::bar::appbar::restore_taskbar_force();
}

fn another_termielle_active(exited_pid: u32) -> bool {
    is_another_instance_running(DEFAULT_PIPE_NAME)
        || crate::bar::appbar::pending_owner_pid()
            .is_some_and(|owner| owner != exited_pid && process_alive(owner))
}

fn is_another_instance_running(pipe: &str) -> bool {
    let (label, mutex_name) = instance_names(pipe);
    let wide: Vec<u16> = mutex_name.encode_utf16().chain(Some(0)).collect();
    if let Ok(handle) =
        unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(wide.as_ptr())) }
    {
        let _ = unsafe { CloseHandle(handle) };
        return true;
    }
    let Some(path) = lock_file_path(&label, &RuntimePaths::current()) else {
        return false;
    };
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .is_some_and(|pid| pid != std::process::id() && process_alive(pid))
}

/// Blocks until `pid` exits without polling, returning its exit code (when
/// readable) and how long the watchdog observed it running.
///
/// `WaitForSingleObject` on a `SYNCHRONIZE` handle parks the watchdog in the
/// kernel, so it costs nothing while Termielle runs. A parent that cannot be
/// opened with that right falls back to the process snapshot, which keeps its
/// conservative "assume alive" behavior.
fn wait_for_process_exit(pid: u32) -> (Option<u32>, Duration) {
    let started = std::time::Instant::now();
    let handle = unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE_ACCESS | PROCESS_QUERY_LIMITED_ACCESS,
            false,
            pid,
        )
    }
    .or_else(|_| unsafe { OpenProcess(PROCESS_SYNCHRONIZE_ACCESS, false, pid) });
    let Ok(handle) = handle else {
        while process_alive(pid) {
            std::thread::sleep(Duration::from_millis(200));
        }
        return (None, started.elapsed());
    };
    let mut exit_code = 0u32;
    // SAFETY: `handle` is a process-owned kernel handle valid for this call.
    let code = unsafe {
        let _ = WaitForSingleObject(handle, WAIT_FOREVER);
        let ok = GetExitCodeProcess(handle, &raw mut exit_code).is_ok();
        let _ = CloseHandle(handle);
        ok.then_some(exit_code)
    };
    (code, started.elapsed())
}

fn power_wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn report_power_error(message: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    let message = power_wide(message);
    let title = power_wide("Termielle on/off");
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(message.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONERROR,
        )
    };
}

/// Copies user-facing state from the legacy `%LOCALAPPDATA%\Termielle`
/// location into `~/.termielle`, once. The installed binaries stay where the
/// installer put them; config, the user asset folder, and the logs move.
fn migrate_legacy_data(paths: &RuntimePaths) {
    let (Some(legacy), Some(current)) = (paths.legacy_data_dir.clone(), paths.data_dir.clone())
    else {
        return;
    };
    if !legacy.join("config.json").is_file() {
        return;
    }
    if current.join("config.json").is_file() {
        return;
    }
    let _ = std::fs::create_dir_all(&current);
    for name in ["config.json", "assets", "termielle.log", "events.log"] {
        let from = legacy.join(name);
        let to = current.join(name);
        if from.is_dir() {
            let _ = copy_tree(&from, &to);
        } else if from.is_file() {
            let _ = std::fs::copy(&from, &to);
        }
    }
}

/// Recursively copies a directory tree.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Reads the config, falling back to defaults and one bounded record when the
/// file cannot be used.
fn load_config_with_log(
    log: &Arc<Mutex<BoundedLog>>,
    override_path: Option<&Path>,
    paths: &RuntimePaths,
) -> AppConfig {
    let path = override_path
        .map(Path::to_path_buf)
        .or_else(|| paths.config_path());
    let Some(path) = path else {
        return AppConfig::default();
    };
    match load_config(&path) {
        Ok(config) => config,
        Err(error) => {
            log_error(
                log,
                LogComponent::Config,
                LogEvent::ReadFailed,
                config_error_code(&error),
            );
            AppConfig::default()
        }
    }
}

/// Holds the single-instance claim for the process lifetime.
///
/// The claim has two layers. The named mutex is the primary, session-scoped
/// gate. A lock file in the data directory backs it up, because named-object
/// creation is unreliable in sandboxed sessions: the kernel's `Local`
/// namespace subdirectory can be absent for a whole process lifetime, and
/// even root names fail randomly once Win32 UI libraries are loaded. The
/// mutex name therefore lives directly in the `\BaseNamedObjects` root (for
/// session processes the plain root name is redirected per session anyway),
/// and every claim also takes the lock file so a fallback claim stays
/// visible to a healthy mutex-owning instance. The file records the owner
/// PID so a crashed owner's stale lock is stealable.
struct InstanceGuard {
    mutex: Option<HANDLE>,
    lock_file: Option<PathBuf>,
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.mutex.take() {
            // SAFETY: a kernel handle this process created and owns.
            unsafe {
                let _ = CloseHandle(handle);
            };
        }
        if let Some(path) = self.lock_file.take() {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn instance_names(pipe: &str) -> (String, String) {
    // The pipe name keeps its `\\.\pipe\` prefix; the mutex name must not,
    // or CreateMutexW fails on the embedded device-path components.
    let label = pipe.strip_prefix(r"\\.\pipe\").unwrap_or(pipe).to_string();
    let mut name = if pipe == DEFAULT_PIPE_NAME {
        String::from("Termielle")
    } else {
        format!("Termielle-{label}")
    };
    name.truncate(250);
    (label, name)
}

fn lock_file_path(label: &str, paths: &RuntimePaths) -> Option<PathBuf> {
    let mut path = paths.data_dir.clone()?;
    let mut file_name = String::from("instance-");
    for ch in label.chars() {
        file_name.push(if ch.is_ascii_alphanumeric() || ch == '-' || ch == '.' {
            ch
        } else {
            '-'
        });
    }
    path.push(file_name);
    path.set_extension("lock");
    Some(path)
}

/// Claims the single-instance claim; the first process wins, later ones get
/// `ERROR_ALREADY_EXISTS`. A custom pipe gets its own claim.
fn acquire_single_instance(pipe: &str) -> Result<InstanceGuard, u32> {
    let (label, name) = instance_names(pipe);
    let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();

    // SAFETY: kernel object creation with an in-bounds name; a returned
    // handle is a process-owned kernel handle kept for the claim lifetime.
    // The last-error slot is cleared first because CreateMutexW reports an
    // already-held mutex through GetLastError without failing the call, and
    // the call itself never touches the slot on success.
    unsafe { SetLastError(WIN32_ERROR(0)) };
    let mutex = match unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) } {
        Ok(handle) => {
            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                // An On retry must not keep a leaked reference to the old claim.
                let _ = unsafe { CloseHandle(handle) };
                return Err(ERROR_ALREADY_EXISTS.0);
            }
            Some(handle)
        }
        Err(error) => {
            let code = error.code().0 as u32;
            if code & 0xFFFF != ERROR_PATH_NOT_FOUND.0 {
                return Err(code);
            }
            None
        }
    };

    let mut guard = InstanceGuard {
        mutex,
        lock_file: None,
    };
    guard.lock_file = acquire_lock_file(&label, &RuntimePaths::current())?;
    Ok(guard)
}

/// Takes the exclusive lock file for `label`, stealing it when the recorded
/// owner PID is no longer running. Returns `ERROR_ALREADY_EXISTS` when a
/// live process holds the claim.
fn acquire_lock_file(label: &str, paths: &RuntimePaths) -> Result<Option<PathBuf>, u32> {
    let Some(path) = lock_file_path(label, paths) else {
        return Ok(None);
    };

    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    for _ in 0..4 {
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                let _ = writeln!(file, "{}", std::process::id());
                return Ok(Some(path));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let owner = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|text| text.trim().parse::<u32>().ok());
                match owner {
                    Some(pid) if !process_alive(pid) => {
                        let _ = std::fs::remove_file(&path);
                    }
                    _ => return Err(ERROR_ALREADY_EXISTS.0),
                }
            }
            Err(_) => return Err(ERROR_ALREADY_EXISTS.0),
        }
    }
    Err(ERROR_ALREADY_EXISTS.0)
}

/// Whether a process with the given PID is in the live process table.
///
/// PID liveness is decided from a process snapshot rather than `OpenProcess`:
/// some systems answer an open of a dead PID with `ERROR_ACCESS_DENIED` or
/// `ERROR_PATH_NOT_FOUND` instead of `ERROR_INVALID_PARAMETER`, which would
/// keep a stale lock alive forever. A snapshot that cannot be taken reports
/// the process as alive, so a stale lock is never stolen speculatively.
fn process_alive(pid: u32) -> bool {
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return true;
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut alive = false;
    if unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok() {
        loop {
            if entry.th32ProcessID == pid {
                alive = true;
                break;
            }
            if !unsafe { Process32NextW(snapshot, &mut entry) }.is_ok() {
                break;
            }
        }
    }
    // SAFETY: the snapshot handle, when returned, lives only for this call.
    let _ = unsafe { CloseHandle(snapshot) };
    alive
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |elapsed| elapsed.as_millis() as u64)
}

/// The app's log, for parts that were not handed it.
static SHARED_LOG: OnceLock<Arc<Mutex<BoundedLog>>> = OnceLock::new();

pub(crate) fn log_window_error(event: LogEvent, code: i32) {
    if let Some(log) = SHARED_LOG.get() {
        log_error(log, LogComponent::Window, event, code);
    }
}

/// Logs a failed panel draw. Panels redraw often, so the same error in a row
/// is logged once.
pub(crate) fn log_draw_result(result: windows::core::Result<()>) {
    static LAST: AtomicI32 = AtomicI32::new(0);
    if let Err(error) = result {
        let code = error.code().0;
        if LAST.swap(code, Ordering::Relaxed) != code {
            log_window_error(LogEvent::DrawFailed, code);
        }
    }
}

/// One bounded error record.
fn log_error(log: &Arc<Mutex<BoundedLog>>, component: LogComponent, event: LogEvent, code: i32) {
    let record = LogRecord {
        timestamp_ms: now_ms(),
        level: LogLevel::Error,
        component,
        event,
        error_code: code,
    };
    let _ = log.lock().unwrap_or_else(|e| e.into_inner()).write(&record);
}

fn config_error_code(error: &termielle_core::ConfigError) -> i32 {
    match error {
        termielle_core::ConfigError::Malformed(_) => 1,
        termielle_core::ConfigError::Io(error) => error.raw_os_error().unwrap_or(2),
    }
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::parse(args.iter().map(|s| (*s).to_string()))
    }

    #[test]
    fn parses_try_and_watchdog_detach_flags() {
        let cli = parse(&["--try"]);
        assert!(cli.try_mode);
        assert!(!cli.has_conflict());

        let detached = parse(&["--watchdog-detach", "12345"]);
        assert_eq!(detached.watchdog_detach_pid, Some(12345));
        assert!(!detached.has_conflict());

        let bad = parse(&["--watchdog-detach", "nope"]);
        assert_eq!(bad.watchdog_detach_pid, None);
    }

    #[test]
    fn rejects_try_conflicts_with_power_and_recovery_flags() {
        assert!(parse(&["--try", "--enable"]).has_conflict());
        assert!(parse(&["--try", "--enable-only"]).has_conflict());
        assert!(parse(&["--try", "--disable"]).has_conflict());
        assert!(parse(&["--try", "--restore-taskbar"]).has_conflict());
        assert!(parse(&["--enable", "--restore-taskbar"]).has_conflict());
    }

    #[test]
    fn apply_try_mode_disables_desktop_takeover() {
        let mut cfg = AppConfig::default();
        cfg.island.bar.replace_taskbar = true;
        cfg.island.bar.reserve_space = true;
        cfg.island.wm.enabled = true;

        apply_try_mode(&mut cfg);

        assert!(!cfg.island.bar.replace_taskbar);
        assert!(!cfg.island.bar.reserve_space);
        assert!(!cfg.island.wm.enabled);
    }

    #[test]
    fn should_auto_restart_only_on_crash_after_uptime() {
        let short = Duration::from_secs(10);
        let long = Duration::from_secs(61);
        assert!(!should_auto_restart(Some(0), long, false));
        assert!(!should_auto_restart(
            Some(PANIC_EXIT_CODE as u32),
            short,
            false
        ));
        assert!(should_auto_restart(
            Some(PANIC_EXIT_CODE as u32),
            long,
            false
        ));
        assert!(should_auto_restart(Some(0xC000_0005), long, false));
        assert!(!should_auto_restart(
            Some(PANIC_EXIT_CODE as u32),
            long,
            true
        ));
        assert!(!should_auto_restart(None, long, false));
    }
}
