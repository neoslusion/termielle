//! Hides the native Windows taskbar while Termielle runs, and gives it and its
//! screen space back on exit.
//!
//! Work-area changes are persisted to `taskbar-state.json` inside Termielle's
//! data directory so a detached crash watchdog (or a manual `--restore-taskbar`
//! run) can restore both the taskbar windows and every monitor's work area
//! even after a hard kill.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromRect,
    MonitorFromWindow, PtInRect,
};
use windows::Win32::UI::Shell::{
    ABE_LEFT, ABM_GETSTATE, ABM_NEW, ABM_REMOVE, ABM_SETPOS, ABM_SETSTATE, ABS_ALWAYSONTOP,
    ABS_AUTOHIDE, APPBARDATA, SHAppBarMessage,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetClassNameW, GetCursorPos, GetWindowRect, GetWindowThreadProcessId,
    IsWindowVisible, MSG, PM_NOREMOVE, PM_QS_SENDMESSAGE, PeekMessageW, PostMessageW,
    SPI_SETWORKAREA, SW_HIDE, SW_SHOWNA, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetForegroundWindow,
    ShowWindowAsync, SystemParametersInfoW, WM_COMMAND,
};
use windows::core::{PCWSTR, w};

const STATE_FILE: &str = "taskbar-state.json";
/// Undocumented Explorer `Shell_TrayWnd` `WM_COMMAND` identifiers (same as Smooth).
const CMD_RUN_DIALOG: usize = 401;
const CMD_SHOW_DESKTOP: usize = 407;

/// True while this process has the native taskbar hidden.
static TASKBAR_HIDDEN: AtomicBool = AtomicBool::new(false);
/// True once restore has started so late background cover requests become no-ops.
static RETURNED: AtomicBool = AtomicBool::new(false);

/// Which side of a monitor's work area a hidden taskbar was holding back,
/// and where its inner edge was.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Side {
    Bottom(i32),
    Top(i32),
    Left(i32),
    Right(i32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ReclaimedEntry {
    /// `[left, top, right, bottom]` in physical pixels.
    monitor: [i32; 4],
    side: Side,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TaskbarState {
    owner_pid: u32,
    #[serde(default)]
    original_state: Option<u32>,
    #[serde(default)]
    reclaimed: Vec<ReclaimedEntry>,
}

/// Work areas widened over hidden taskbars: the monitor and the side, so
/// the space can be handed back when the taskbar returns.
static RECLAIMED: std::sync::Mutex<Vec<(RECT, Side)>> = std::sync::Mutex::new(Vec::new());

fn state_path() -> Option<PathBuf> {
    crate::paths::RuntimePaths::current()
        .data_dir
        .map(|d| d.join(STATE_FILE))
}

fn rect_to_array(r: RECT) -> [i32; 4] {
    [r.left, r.top, r.right, r.bottom]
}

fn array_to_rect(a: [i32; 4]) -> RECT {
    RECT {
        left: a[0],
        top: a[1],
        right: a[2],
        bottom: a[3],
    }
}

fn save_state_to(path: &Path, state: &TaskbarState) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(state).map_err(std::io::Error::other)?;
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, &bytes).is_ok() && std::fs::rename(&tmp, path).is_ok() {
        return Ok(());
    }
    let _ = std::fs::remove_file(&tmp);
    std::fs::write(path, bytes)
}

fn load_state_from(path: &Path) -> Option<TaskbarState> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn remove_state_file() {
    if let Some(path) = state_path() {
        let _ = std::fs::remove_file(path);
    }
}

fn persist_current_state(original_state: Option<u32>) {
    let Some(path) = state_path() else {
        return;
    };
    let reclaimed = RECLAIMED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|&(m, side)| ReclaimedEntry {
            monitor: rect_to_array(m),
            side,
        })
        .collect();
    let state = TaskbarState {
        owner_pid: std::process::id(),
        original_state,
        reclaimed,
    };
    let _ = save_state_to(&path, &state);
}

fn merge_reclaimed(dst: &mut Vec<(RECT, Side)>, entries: &[ReclaimedEntry]) {
    for entry in entries {
        let monitor = array_to_rect(entry.monitor);
        if !dst.iter().any(|(m, _)| *m == monitor) {
            dst.push((monitor, entry.side));
        }
    }
}

fn merge_persisted_state() {
    let Some(state) = state_path().and_then(|p| load_state_from(&p)) else {
        return;
    };
    let mut reclaimed = RECLAIMED.lock().unwrap_or_else(|e| e.into_inner());
    merge_reclaimed(&mut reclaimed, &state.reclaimed);
}

/// Whether a persisted taskbar-restore marker exists from a live or crashed run.
pub fn has_pending_restore() -> bool {
    state_path().is_some_and(|p| p.is_file())
}

/// The PID that wrote `taskbar-state.json`, if present and readable.
pub fn pending_owner_pid() -> Option<u32> {
    state_path()
        .and_then(|p| load_state_from(&p))
        .map(|s| s.owner_pid)
}

fn process_is_explorer(pid: u32) -> bool {
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    crate::win_util::process_basename(pid)
        .is_some_and(|name| name.eq_ignore_ascii_case("explorer.exe"))
}

const SHELL_TRAY_WND_UTF16: &[u16] = &[
    b'S' as u16,
    b'h' as u16,
    b'e' as u16,
    b'l' as u16,
    b'l' as u16,
    b'_' as u16,
    b'T' as u16,
    b'r' as u16,
    b'a' as u16,
    b'y' as u16,
    b'W' as u16,
    b'n' as u16,
    b'd' as u16,
];
const SHELL_SECONDARY_TRAY_WND_UTF16: &[u16] = &[
    b'S' as u16,
    b'h' as u16,
    b'e' as u16,
    b'l' as u16,
    b'l' as u16,
    b'_' as u16,
    b'S' as u16,
    b'e' as u16,
    b'c' as u16,
    b'o' as u16,
    b'n' as u16,
    b'd' as u16,
    b'a' as u16,
    b'r' as u16,
    b'y' as u16,
    b'T' as u16,
    b'r' as u16,
    b'a' as u16,
    b'y' as u16,
    b'W' as u16,
    b'n' as u16,
    b'd' as u16,
];

fn is_taskbar_class_utf16(cls: &[u16]) -> bool {
    cls == SHELL_TRAY_WND_UTF16 || cls == SHELL_SECONDARY_TRAY_WND_UTF16
}

/// Fast zero-allocation check used by `EVENT_OBJECT_SHOW` to catch Explorer revealing a taskbar.
pub fn is_explorer_taskbar_window(hwnd: HWND) -> bool {
    if hwnd.is_invalid() {
        return false;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    let mut cls = [0u16; 32];
    let len = unsafe { GetClassNameW(hwnd, &mut cls) }.max(0) as usize;
    len > 0 && is_taskbar_class_utf16(&cls[..len])
}

/// Enumerates all Explorer-owned taskbar windows (`Shell_TrayWnd` and every
/// `Shell_SecondaryTrayWnd`), skipping our own tray host window.
fn explorer_taskbars() -> Vec<HWND> {
    let mut out = Vec::new();
    for class in [w!("Shell_TrayWnd"), w!("Shell_SecondaryTrayWnd")] {
        let mut after: Option<HWND> = None;
        while let Ok(hwnd) = unsafe { FindWindowExW(None, after, class, PCWSTR::null()) } {
            if hwnd.is_invalid() {
                break;
            }
            let mut pid = 0u32;
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
            if process_is_explorer(pid) && !out.contains(&hwnd) {
                out.push(hwnd);
            }
            after = Some(hwnd);
        }
    }
    out
}

/// Off-thread Explorer IPC worker so `SHAppBarMessage` never stalls the UI thread.
fn ask(job: impl FnOnce() + Send + 'static) {
    type Job = Box<dyn FnOnce() + Send>;
    static WORKER: OnceLock<Sender<Job>> = OnceLock::new();
    let tx = WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Job>();
        let _ = std::thread::Builder::new()
            .name("termielle-appbar".into())
            .spawn(move || {
                for job in rx {
                    job();
                }
            });
        tx
    });
    let _ = tx.send(Box::new(job));
}

/// Waits up to `timeout` for queued AppBar IPC operations to complete while
/// pumping sent messages so Explorer cannot deadlock waiting on our windows.
pub fn finish_appbar_ops(timeout: Duration) -> bool {
    let (tx, rx) = mpsc::channel();
    ask(move || {
        let _ = tx.send(());
    });
    let start = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(5)) {
            Ok(()) => return true,
            Err(RecvTimeoutError::Timeout) if start.elapsed() < timeout => unsafe {
                let mut msg = MSG::default();
                let _ = PeekMessageW(&raw mut msg, None, 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE);
            },
            Err(_) => return false,
        }
    }
}

/// Registers and positions a left-edge AppBar strip on the off-thread worker.
pub fn register_left_strip(hwnd: HWND, monitor: RECT, width_px: u32) {
    let raw = hwnd.0 as isize;
    ask(move || {
        let mut data = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: HWND(raw as *mut _),
            uCallbackMessage: 0,
            uEdge: ABE_LEFT,
            rc: RECT {
                left: monitor.left,
                top: monitor.top,
                right: monitor.left + width_px as i32,
                bottom: monitor.bottom,
            },
            lParam: LPARAM(0),
        };
        unsafe {
            let _ = SHAppBarMessage(ABM_NEW, &raw mut data);
            let _ = SHAppBarMessage(ABM_SETPOS, &raw mut data);
        }
    });
}

/// Unregisters an AppBar strip on the off-thread worker.
pub fn unregister_strip(hwnd: HWND) {
    let raw = hwnd.0 as isize;
    ask(move || {
        let mut data = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: HWND(raw as *mut _),
            ..Default::default()
        };
        unsafe {
            let _ = SHAppBarMessage(ABM_REMOVE, &raw mut data);
        }
    });
}

fn appbar_state_data(hwnd: HWND) -> APPBARDATA {
    APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        hWnd: hwnd,
        ..Default::default()
    }
}

fn get_taskbar_state() -> u32 {
    let mut data = appbar_state_data(HWND::default());
    unsafe { SHAppBarMessage(ABM_GETSTATE, &raw mut data) as u32 }
}

fn set_taskbar_state(state: u32) {
    if let Some(&bar) = explorer_taskbars().first() {
        let mut data = appbar_state_data(bar);
        data.lParam = LPARAM(state as isize);
        unsafe {
            let _ = SHAppBarMessage(ABM_SETSTATE, &raw mut data);
        }
    }
}

/// Hides Explorer's taskbars using Smooth's `ABM_SETSTATE(ABS_AUTOHIDE)` +
/// non-blocking `ShowWindowAsync(SW_HIDE)` architecture so Explorer itself
/// releases screen space instead of fighting `SPI_SETWORKAREA`.
pub fn hide_taskbar() -> bool {
    let was_hidden = TASKBAR_HIDDEN.swap(true, Ordering::SeqCst);
    RETURNED.store(false, Ordering::SeqCst);
    if !was_hidden {
        let orig = state_path()
            .and_then(|p| load_state_from(&p))
            .and_then(|s| s.original_state)
            .unwrap_or_else(get_taskbar_state);
        persist_current_state(Some(orig));
    }
    let covered = cover_taskbar();
    ask(|| {
        if !RETURNED.load(Ordering::SeqCst) {
            set_taskbar_state(ABS_AUTOHIDE);
            cover_taskbar();
        }
    });
    !was_hidden || covered
}

/// Non-blocking hide of any visible Explorer taskbar window.
pub fn cover_taskbar() -> bool {
    if RETURNED.load(Ordering::SeqCst)
        || (!TASKBAR_HIDDEN.load(Ordering::SeqCst) && !has_pending_restore())
    {
        return false;
    }
    let mut any = false;
    for hwnd in explorer_taskbars() {
        unsafe {
            if IsWindowVisible(hwnd).as_bool() {
                let _ = ShowWindowAsync(hwnd, SW_HIDE);
                any = true;
            }
        }
    }
    any
}

/// Re-asserts `ABS_AUTOHIDE` + `SW_HIDE` on the Explorer worker (after
/// Explorer restarts or flashes a taskbar back into view).
pub fn cover_taskbar_again() {
    cover_taskbar();
    ask(|| {
        if !RETURNED.load(Ordering::SeqCst)
            && (TASKBAR_HIDDEN.load(Ordering::SeqCst) || has_pending_restore())
        {
            set_taskbar_state(ABS_AUTOHIDE);
            cover_taskbar();
        }
    });
}

/// Restores the native taskbar, but only when this process hid it.
pub fn restore_taskbar() {
    if TASKBAR_HIDDEN.swap(false, Ordering::SeqCst) {
        RETURNED.store(true, Ordering::SeqCst);
        let orig = state_path()
            .and_then(|p| load_state_from(&p))
            .and_then(|s| s.original_state);
        merge_persisted_state();
        let bars = explorer_taskbars();
        show_taskbar_windows(&bars, orig, false);
        remove_state_file();
    }
}

/// Restores the taskbar unconditionally: for the watchdog process, which never
/// hid it itself. Returns `false` if Explorer has no taskbar windows yet so the
/// watchdog can keep `taskbar-state.json` and retry once Explorer returns.
pub fn restore_taskbar_force() -> bool {
    merge_persisted_state();
    let bars = explorer_taskbars();
    if bars.is_empty() {
        return false;
    }
    RETURNED.store(true, Ordering::SeqCst);
    let saved = state_path().and_then(|p| load_state_from(&p));
    let orig = saved.as_ref().and_then(|s| s.original_state);
    let had_reclaimed = !RECLAIMED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty();
    show_taskbar_windows(&bars, orig, !had_reclaimed && orig.is_none());
    remove_state_file();
    true
}

fn show_taskbar_windows(bars: &[HWND], original_state: Option<u32>, infer_missing_work_area: bool) {
    for &hwnd in bars {
        if !hwnd.is_invalid() {
            let _ = unsafe { ShowWindowAsync(hwnd, SW_SHOWNA) };
        }
    }
    if let Some(state) = original_state {
        set_taskbar_state(state);
    } else {
        set_taskbar_state(ABS_ALWAYSONTOP);
    }
    give_back_taskbar_space();
    if infer_missing_work_area && !taskbar_is_autohide() {
        let _dpi = crate::win_util::PhysicalDpi::enter();
        for &hwnd in bars {
            infer_and_restore_work_area(hwnd);
        }
    }
    for &hwnd in bars {
        if !hwnd.is_invalid() {
            let _ = unsafe { ShowWindowAsync(hwnd, SW_SHOWNA) };
        }
    }
}

/// Fixes the Windows bug where an auto-hidden taskbar stays stuck visible
/// after restore until the pointer passes over it (ported from Smooth).
pub fn settle_taskbar() {
    if has_pending_restore() {
        return;
    }
    let state = get_taskbar_state();
    if state & ABS_AUTOHIDE == 0 {
        return;
    }
    let mut pt = POINT::default();
    let _ = unsafe { GetCursorPos(&raw mut pt) };
    let stuck = explorer_taskbars().into_iter().any(|h| unsafe {
        let mut r = RECT::default();
        let mut m = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let ok = IsWindowVisible(h).as_bool()
            && GetWindowRect(h, &raw mut r).is_ok()
            && GetMonitorInfoW(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), &raw mut m)
                .as_bool();
        if !ok {
            return false;
        }
        let s = m.rcMonitor;
        let inside = (r.right.min(s.right) - r.left.max(s.left)).max(0)
            * (r.bottom.min(s.bottom) - r.top.max(s.top)).max(0);
        let area = (r.right - r.left).max(1) * (r.bottom - r.top).max(1);
        inside * 2 > area && !PtInRect(&raw const r, pt).as_bool()
    });
    if stuck {
        set_taskbar_state(ABS_ALWAYSONTOP);
        set_taskbar_state(state);
    }
}

/// Toggles showing the desktop via Explorer's real `Shell_TrayWnd` `WM_COMMAND`.
pub fn toggle_desktop() -> bool {
    explorer_taskbars().first().is_some_and(|&bar| unsafe {
        PostMessageW(Some(bar), WM_COMMAND, WPARAM(CMD_SHOW_DESKTOP), LPARAM(0)).is_ok()
    })
}

/// Opens the Windows Run dialog (`Win+R`) via Explorer's real `Shell_TrayWnd`.
/// Polls briefly for the dialog and focuses it — call off the UI thread.
pub fn run_dialog() -> bool {
    let Some(&bar) = explorer_taskbars().first() else {
        return false;
    };
    let mut explorer_pid = 0u32;
    unsafe { GetWindowThreadProcessId(bar, Some(&mut explorer_pid)) };
    let list_dialogs = || {
        let mut out = Vec::new();
        let mut after: Option<HWND> = None;
        while let Ok(h) = unsafe { FindWindowExW(None, after, w!("#32770"), PCWSTR::null()) } {
            if h.is_invalid() {
                break;
            }
            let mut pid = 0u32;
            unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
            if pid == explorer_pid && unsafe { IsWindowVisible(h).as_bool() } {
                out.push(h);
            }
            after = Some(h);
        }
        out
    };
    let before = list_dialogs();
    if unsafe { PostMessageW(Some(bar), WM_COMMAND, WPARAM(CMD_RUN_DIALOG), LPARAM(0)) }.is_err() {
        return false;
    }
    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(20));
        if let Some(dialog) = list_dialogs().into_iter().find(|h| !before.contains(h)) {
            let _ = unsafe { SetForegroundWindow(dialog) };
            return true;
        }
    }
    false
}

fn taskbar_is_autohide() -> bool {
    get_taskbar_state() & ABS_AUTOHIDE != 0
}

/// The side `taskbar` holds back from `work`, and `work` with that strip
/// given back up to the monitor edge. `None` when the work area doesn't stop
/// at the taskbar (auto-hide, or other bars in between).
#[cfg(test)]
fn widened(work: RECT, monitor: RECT, taskbar: RECT) -> Option<(RECT, Side)> {
    let mut out = work;
    let side = if work.bottom == taskbar.top && taskbar.bottom >= monitor.bottom {
        out.bottom = monitor.bottom;
        Side::Bottom(work.bottom)
    } else if work.top == taskbar.bottom && taskbar.top <= monitor.top {
        out.top = monitor.top;
        Side::Top(work.top)
    } else if work.left == taskbar.right && taskbar.left <= monitor.left {
        out.left = monitor.left;
        Side::Left(work.left)
    } else if work.right == taskbar.left && taskbar.right >= monitor.right {
        out.right = monitor.right;
        Side::Right(work.right)
    } else {
        return None;
    };
    Some((out, side))
}

/// When no persisted `RECLAIMED` entry exists (for example, a manual
/// `--restore-taskbar` run without a state file) and the taskbar is not on
/// auto-hide, infers the work area with the taskbar's strip excluded.
/// Returns `None` if the work area is already inset or the taskbar looks
/// auto-hidden.
fn inferred_restored_work(work: RECT, monitor: RECT, taskbar: RECT) -> Option<RECT> {
    if work != monitor {
        return None;
    }
    let mon_w = monitor.right - monitor.left;
    let mon_h = monitor.bottom - monitor.top;
    let tb_w = taskbar.right - taskbar.left;
    let tb_h = taskbar.bottom - taskbar.top;
    if mon_w <= 0 || mon_h <= 0 || tb_w <= 0 || tb_h <= 0 {
        return None;
    }
    // Auto-hidden or collapsed taskbars leave only a few pixels on screen.
    let min_thickness = 12;
    let mut out = work;
    if tb_w > tb_h {
        if tb_h < min_thickness || tb_h >= mon_h / 2 {
            return None;
        }
        if taskbar.bottom >= monitor.bottom && taskbar.top > monitor.top {
            out.bottom = taskbar.top;
        } else if taskbar.top <= monitor.top && taskbar.bottom < monitor.bottom {
            out.top = taskbar.bottom;
        } else {
            return None;
        }
    } else {
        if tb_w < min_thickness || tb_w >= mon_w / 2 {
            return None;
        }
        if taskbar.left <= monitor.left && taskbar.right < monitor.right {
            out.left = taskbar.right;
        } else if taskbar.right >= monitor.right && taskbar.left > monitor.left {
            out.right = taskbar.left;
        } else {
            return None;
        }
    }
    (out != work).then_some(out)
}

fn infer_and_restore_work_area(taskbar: HWND) {
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(taskbar, &raw mut rect) }.is_err() {
        return;
    }
    let monitor = unsafe { MonitorFromRect(&raw const rect, MONITOR_DEFAULTTONULL) };
    if monitor.is_invalid() {
        return;
    }
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(monitor, &raw mut info) }.as_bool() {
        return;
    }
    if let Some(work) = inferred_restored_work(info.rcWork, info.rcMonitor, rect) {
        set_work_area(work);
    }
}

/// Puts the taskbars' strips back out of any legacy work areas widened by older versions.
fn give_back_taskbar_space() {
    let _dpi = crate::win_util::PhysicalDpi::enter();
    let reclaimed = std::mem::take(&mut *RECLAIMED.lock().unwrap_or_else(|e| e.into_inner()));
    for (monitor_rect, side) in reclaimed {
        let monitor = unsafe { MonitorFromRect(&raw const monitor_rect, MONITOR_DEFAULTTONULL) };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if monitor.is_invalid() || !unsafe { GetMonitorInfoW(monitor, &raw mut info) }.as_bool() {
            continue;
        }
        let mut work = info.rcWork;
        match side {
            Side::Bottom(edge) => work.bottom = work.bottom.min(edge),
            Side::Top(edge) => work.top = work.top.max(edge),
            Side::Left(edge) => work.left = work.left.max(edge),
            Side::Right(edge) => work.right = work.right.min(edge),
        }
        if work != info.rcWork {
            set_work_area(work);
        }
    }
}

/// Sets the work area of the monitor holding `work`, for this session only.
/// No change broadcast: Explorer answers one by reserving its hidden
/// taskbar's strip again, so callers lay out their own windows instead.
fn set_work_area(work: RECT) -> bool {
    let mut work = work;
    unsafe {
        SystemParametersInfoW(
            SPI_SETWORKAREA,
            0,
            Some((&raw mut work).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok()
}

#[cfg(test)]
mod taskbar_space_tests {
    use super::*;

    fn r(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn only_the_taskbars_own_strip_is_given_back() {
        let monitor = r(0, 0, 1920, 1200);
        // Bottom taskbar, with a left bar of our own keeping its space.
        let (work, side) = widened(r(48, 0, 1920, 1140), monitor, r(0, 1140, 1920, 1200)).unwrap();
        assert_eq!((work, side), (r(48, 0, 1920, 1200), Side::Bottom(1140)));
        assert_eq!(
            widened(r(0, 48, 1920, 1200), monitor, r(0, 0, 1920, 48))
                .unwrap()
                .1,
            Side::Top(48)
        );
        // An auto-hidden taskbar holds nothing back.
        assert_eq!(widened(monitor, monitor, r(0, 1198, 1920, 1200)), None);
        // Another bar between the taskbar and the work area keeps its space.
        assert_eq!(
            widened(r(0, 0, 1920, 1100), monitor, r(0, 1140, 1920, 1200)),
            None
        );
    }

    #[test]
    fn taskbar_state_round_trips_and_merges_without_duplicates() {
        let dir =
            std::env::temp_dir().join(format!("termielle-appbar-test-{}", std::process::id()));
        let path = dir.join(STATE_FILE);
        let state = TaskbarState {
            owner_pid: 4242,
            original_state: Some(ABS_ALWAYSONTOP),
            reclaimed: vec![
                ReclaimedEntry {
                    monitor: [0, 0, 1920, 1080],
                    side: Side::Bottom(1032),
                },
                ReclaimedEntry {
                    monitor: [1920, 0, 3840, 1080],
                    side: Side::Top(48),
                },
            ],
        };
        save_state_to(&path, &state).unwrap();
        let loaded = load_state_from(&path).unwrap();
        assert_eq!(loaded, state);

        // Legacy state file without `original_state` continues to parse cleanly.
        let legacy: TaskbarState = serde_json::from_str(
            r#"{"owner_pid":99,"reclaimed":[{"monitor":[0,0,1920,1080],"side":{"Bottom":1032}}]}"#,
        )
        .unwrap();
        assert_eq!(legacy.original_state, None);
        assert_eq!(legacy.reclaimed.len(), 1);

        let mut dst = vec![(r(0, 0, 1920, 1080), Side::Bottom(1020))];
        merge_reclaimed(&mut dst, &loaded.reclaimed);
        assert_eq!(dst.len(), 2);
        assert_eq!(
            dst[0].1,
            Side::Bottom(1020),
            "existing in-memory entry wins"
        );
        assert_eq!(dst[1], (r(1920, 0, 3840, 1080), Side::Top(48)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inferred_restored_work_handles_all_edges_and_skips_autohide() {
        let monitor = r(0, 0, 1920, 1080);
        // Bottom, top, left, right.
        assert_eq!(
            inferred_restored_work(monitor, monitor, r(0, 1032, 1920, 1080)),
            Some(r(0, 0, 1920, 1032))
        );
        assert_eq!(
            inferred_restored_work(monitor, monitor, r(0, 0, 1920, 48)),
            Some(r(0, 48, 1920, 1080))
        );
        assert_eq!(
            inferred_restored_work(monitor, monitor, r(0, 0, 64, 1080)),
            Some(r(64, 0, 1920, 1080))
        );
        assert_eq!(
            inferred_restored_work(monitor, monitor, r(1856, 0, 1920, 1080)),
            Some(r(0, 0, 1856, 1080))
        );
        // Auto-hidden taskbar (2 px sliver) is left alone.
        assert_eq!(
            inferred_restored_work(monitor, monitor, r(0, 1078, 1920, 1080)),
            None
        );
        // Already-inset work area is left alone.
        assert_eq!(
            inferred_restored_work(r(0, 0, 1920, 1032), monitor, r(0, 1032, 1920, 1080)),
            None
        );
    }

    #[test]
    fn taskbar_class_utf16_match_avoids_allocation_and_is_exact() {
        let main: Vec<u16> = "Shell_TrayWnd".encode_utf16().collect();
        let secondary: Vec<u16> = "Shell_SecondaryTrayWnd".encode_utf16().collect();
        let other: Vec<u16> = "Shell_TrayWnd2".encode_utf16().collect();
        assert!(is_taskbar_class_utf16(&main));
        assert!(is_taskbar_class_utf16(&secondary));
        assert!(!is_taskbar_class_utf16(&other));
        assert!(!is_taskbar_class_utf16(&[]));
    }
}
