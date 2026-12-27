//! Hides the native Windows taskbar while Termielle runs, and gives it and its
//! screen space back on exit.
//!
//! Work-area changes are persisted to `taskbar-state.json` inside Termielle's
//! data directory so a detached crash watchdog (or a manual `--restore-taskbar`
//! run) can restore both the taskbar windows and every monitor's work area
//! even after a hard kill.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromRect,
};
use windows::Win32::UI::Shell::{ABM_GETSTATE, ABS_AUTOHIDE, APPBARDATA, SHAppBarMessage};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetWindowRect, GetWindowThreadProcessId, SPI_SETWORKAREA, SW_HIDE, SW_SHOW,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, ShowWindow, SystemParametersInfoW,
};
use windows::core::{PCWSTR, w};

const STATE_FILE: &str = "taskbar-state.json";

/// True while this process has the native taskbar hidden.
static TASKBAR_HIDDEN: AtomicBool = AtomicBool::new(false);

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

fn persist_current_state() {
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

/// Enumerates all Explorer taskbar windows (`Shell_TrayWnd` and every
/// `Shell_SecondaryTrayWnd`), skipping any owned by this process.
fn explorer_taskbars() -> Vec<HWND> {
    let me = std::process::id();
    let mut out = Vec::new();
    if let Some(main_tray) = crate::win_util::explorer_taskbar() {
        if !main_tray.is_invalid() {
            out.push(main_tray);
        }
    }
    let mut after: Option<HWND> = None;
    while let Ok(hwnd) =
        unsafe { FindWindowExW(None, after, w!("Shell_SecondaryTrayWnd"), PCWSTR::null()) }
    {
        if hwnd.is_invalid() {
            break;
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid != me && !out.contains(&hwnd) {
            out.push(hwnd);
        }
        after = Some(hwnd);
    }
    out
}

/// Hides the Windows taskbars. True when this handed a taskbar's strip back
/// to the work area, so tiled windows need laying out again.
pub fn hide_taskbar() -> bool {
    let widened = hide_taskbar_windows();
    TASKBAR_HIDDEN.store(true, Ordering::Relaxed);
    persist_current_state();
    widened
}

/// Restores the native taskbar, but only when this process hid it. A user who
/// keeps the taskbar on auto-hide never sees it forced open by a clean exit.
pub fn restore_taskbar() {
    if TASKBAR_HIDDEN.swap(false, Ordering::Relaxed) {
        merge_persisted_state();
        let bars = explorer_taskbars();
        show_taskbar_windows(&bars, false);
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
    let had_reclaimed = !RECLAIMED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty();
    show_taskbar_windows(&bars, !had_reclaimed);
    remove_state_file();
    true
}

fn show_taskbar_windows(bars: &[HWND], infer_missing_work_area: bool) {
    give_back_taskbar_space();
    if infer_missing_work_area && !taskbar_is_autohide() {
        let _dpi = crate::win_util::PhysicalDpi::enter();
        for &hwnd in bars {
            infer_and_restore_work_area(hwnd);
        }
    }
    for &hwnd in bars {
        if !hwnd.is_invalid() {
            let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };
        }
    }
}

fn hide_taskbar_windows() -> bool {
    let mut widened = false;
    for hwnd in explorer_taskbars() {
        if !hwnd.is_invalid() {
            let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
            widened |= reclaim_taskbar_space(hwnd);
        }
    }
    widened
}

fn taskbar_is_autohide() -> bool {
    let mut data = APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        ..Default::default()
    };
    let state = unsafe { SHAppBarMessage(ABM_GETSTATE, &raw mut data) } as u32;
    state & ABS_AUTOHIDE != 0
}

/// The side `taskbar` holds back from `work`, and `work` with that strip
/// given back up to the monitor edge. `None` when the work area doesn't stop
/// at the taskbar (auto-hide, or other bars in between).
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

/// Windows keeps a hidden taskbar's strip reserved, so maximized and tiled
/// windows would stop short of the screen edge. Hands the strip back for
/// this session (never saved; Explorer recomputes it when it next lays out
/// its bars, and the caller re-asserts this on its re-hide tick). True when
/// it changed the work area.
fn reclaim_taskbar_space(taskbar: HWND) -> bool {
    // Physical pixels: on a scaled monitor, other DPI modes report rounded
    // rectangles, and the taskbar no longer lines up with the work area.
    let _dpi = crate::win_util::PhysicalDpi::enter();
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(taskbar, &raw mut rect) }.is_err() {
        return false;
    }
    let monitor = unsafe { MonitorFromRect(&raw const rect, MONITOR_DEFAULTTONULL) };
    if monitor.is_invalid() {
        return false;
    }
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(monitor, &raw mut info) }.as_bool() {
        return false;
    }
    let Some((work, side)) = widened(info.rcWork, info.rcMonitor, rect) else {
        return false;
    };
    if !set_work_area(work) {
        return false;
    }
    let mut reclaimed = RECLAIMED.lock().unwrap_or_else(|e| e.into_inner());
    reclaimed.retain(|(m, _)| *m != info.rcMonitor);
    reclaimed.push((info.rcMonitor, side));
    true
}

/// Puts the taskbars' strips back out of the work areas widened above.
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
}
