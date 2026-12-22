//! Hides the native Windows taskbar while Termielle runs, and gives it and its
//! screen space back on exit.

use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetWindowRect, SW_HIDE, SW_SHOW, ShowWindow,
};
use windows::core::w;

/// True while this process has the native taskbar hidden.
static TASKBAR_HIDDEN: AtomicBool = AtomicBool::new(false);

/// Hides the Windows taskbars. True when this handed a taskbar's strip back
/// to the work area, so tiled windows need laying out again.
pub fn hide_taskbar() -> bool {
    let widened = hide_taskbar_windows();
    TASKBAR_HIDDEN.store(true, Ordering::Relaxed);
    widened
}

/// Restores the native taskbar, but only when this process hid it. A user who
/// keeps the taskbar on auto-hide never sees it forced open by a clean exit.
pub fn restore_taskbar() {
    if TASKBAR_HIDDEN.swap(false, Ordering::Relaxed) {
        show_taskbar_windows();
    }
}

/// Restores the taskbar unconditionally: for the watchdog process, which never
/// hid it itself.
pub fn restore_taskbar_force() {
    show_taskbar_windows();
}

fn show_taskbar_windows() {
    give_back_taskbar_space();
    if let Some(main_tray) = crate::win_util::explorer_taskbar() {
        if !main_tray.is_invalid() {
            let _ = unsafe { ShowWindow(main_tray, SW_SHOW) };
        }
    }
    if let Ok(sec_tray) = unsafe { FindWindowW(w!("Shell_SecondaryTrayWnd"), None) } {
        if !sec_tray.is_invalid() {
            let _ = unsafe { ShowWindow(sec_tray, SW_SHOW) };
        }
    }
}

fn hide_taskbar_windows() -> bool {
    let secondary = unsafe { FindWindowW(w!("Shell_SecondaryTrayWnd"), None) }.ok();
    let mut widened = false;
    for hwnd in [crate::win_util::explorer_taskbar(), secondary]
        .into_iter()
        .flatten()
    {
        if !hwnd.is_invalid() {
            let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
            widened |= reclaim_taskbar_space(hwnd);
        }
    }
    widened
}

/// Which side of a monitor's work area a hidden taskbar was holding back,
/// and where its inner edge was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Bottom(i32),
    Top(i32),
    Left(i32),
    Right(i32),
}

/// Work areas widened over hidden taskbars: the monitor and the side, so
/// the space can be handed back when the taskbar returns.
static RECLAIMED: std::sync::Mutex<Vec<(RECT, Side)>> = std::sync::Mutex::new(Vec::new());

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

/// Windows keeps a hidden taskbar's strip reserved, so maximized and tiled
/// windows would stop short of the screen edge. Hands the strip back for
/// this session (never saved; Explorer recomputes it when it next lays out
/// its bars, and the caller re-asserts this on its re-hide tick). True when
/// it changed the work area.
fn reclaim_taskbar_space(taskbar: HWND) -> bool {
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromRect,
    };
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
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromRect,
    };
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
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_SETWORKAREA, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };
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
}
