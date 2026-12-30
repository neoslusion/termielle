//! What the shell's surfaces show, read in one place on the shell thread.
//!
//! The loop refreshes these values on its events and passes the result to
//! every surface, together with a [`Changes`] set naming what differs since
//! the last refresh. Surfaces redraw only for changes they show.

use std::sync::atomic::{AtomicBool, Ordering};

use termielle_wm::snapshot::{MonitorId, WmSnapshot};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::SystemInformation::{
    GetLocalTime, GlobalMemoryStatusEx, MEMORYSTATUSEX,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetCursorPos, GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
};

use crate::bar::volume::VolumeSnapshot;
use crate::desktop::foreground_fullscreen;
use crate::runtime::layered::dpi_scale_for_monitor;
use crate::runtime::wm;
use crate::theme::wallpaper::CaelestiaScheme;

/// Which services changed. Combine with `|`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Changes(u16);

impl Changes {
    pub(super) const NONE: Self = Self(0);
    pub(super) const SCREEN: Self = Self(1 << 0);
    pub(super) const FULLSCREEN: Self = Self(1 << 1);
    pub(super) const SCHEME: Self = Self(1 << 2);
    pub(super) const WM: Self = Self(1 << 3);
    pub(super) const CLOCK: Self = Self(1 << 4);
    pub(super) const SYSTEM: Self = Self(1 << 5);
    pub(super) const VOLUME: Self = Self(1 << 6);
    /// The 1 s tick, for surfaces that sample something of their own.
    pub(super) const TICK: Self = Self(1 << 7);
    pub(super) const FOCUS: Self = Self(1 << 8);
    /// A bar pop-out opened, switched or got new data.
    pub(super) const POPOUT: Self = Self(1 << 9);
    /// The notification history changed.
    pub(super) const NOTIFS: Self = Self(1 << 10);
    /// Input, a command or new settings: every open surface redraws.
    pub(super) const ALL: Self = Self(u16::MAX);

    pub(super) fn any(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
}

impl std::ops::BitOr for Changes {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for Changes {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Local time as the surfaces print it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Clock {
    pub(super) hour: u16,
    pub(super) minute: u16,
    /// 0 = Sunday.
    pub(super) weekday: u16,
    /// 1 = January.
    pub(super) month: u16,
    pub(super) day: u16,
    pub(super) year: u16,
}

static TWELVE_HOUR: AtomicBool = AtomicBool::new(false);

/// `None` follows Windows' own time format.
pub(super) fn set_twelve_hour(on: Option<bool>) {
    TWELVE_HOUR.store(on.unwrap_or_else(windows_twelve_hour), Ordering::Relaxed);
}

fn windows_twelve_hour() -> bool {
    use windows::Win32::Globalization::{GetLocaleInfoEx, LOCALE_ITIME};
    let mut buf = [0u16; 4];
    let len =
        unsafe { GetLocaleInfoEx(windows::core::PCWSTR::null(), LOCALE_ITIME, Some(&mut buf)) };
    len > 0 && buf[0] == u16::from(b'0')
}

/// The hour a clock shows, in the chosen format.
pub(super) fn shown_hour(hour: u16) -> u16 {
    if TWELVE_HOUR.load(Ordering::Relaxed) {
        (hour + 11) % 12 + 1
    } else {
        hour
    }
}

/// `am` or `pm` under a 12-hour clock.
pub(super) fn half_of_day(hour: u16) -> Option<&'static str> {
    TWELVE_HOUR
        .load(Ordering::Relaxed)
        .then_some(if hour < 12 { "am" } else { "pm" })
}

impl Clock {
    pub(super) fn now() -> Self {
        let st = unsafe { GetLocalTime() };
        Self {
            hour: st.wHour,
            minute: st.wMinute,
            weekday: st.wDayOfWeek,
            month: st.wMonth,
            day: st.wDay,
            year: st.wYear,
        }
    }
}

/// The focused app window. Like Caelestia's active toplevel, the shell's own
/// windows never count: the launcher taking focus keeps the last one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ActiveWindow {
    /// `None` on the desktop.
    pub(super) hwnd: Option<isize>,
    pub(super) title: String,
}

impl ActiveWindow {
    fn read(last: &Self) -> Self {
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.is_invalid() {
            return Self::default();
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
        if pid == unsafe { GetCurrentProcessId() } {
            return last.clone();
        }
        if is_desktop_class(hwnd) {
            return Self::default();
        }
        let mut buf = [0u16; 256];
        let len = unsafe { GetWindowTextW(hwnd, &mut buf) }.max(0) as usize;
        Self {
            hwnd: Some(hwnd.0 as isize),
            title: String::from_utf16_lossy(&buf[..len]),
        }
    }
}

/// The desktop and the (hidden) taskbar stand for "no window".
fn is_desktop_class(hwnd: HWND) -> bool {
    let mut buf = [0u16; 32];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) }.max(0) as usize;
    matches!(
        String::from_utf16_lossy(&buf[..len]).as_str(),
        "Progman" | "WorkerW" | "Shell_TrayWnd"
    )
}

/// Memory and battery.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct SystemStats {
    pub(super) mem_pct: u32,
    pub(super) mem_used_gb: f32,
    pub(super) mem_total_gb: f32,
    /// `None` without a battery.
    pub(super) battery: Option<u8>,
    pub(super) charging: bool,
}

impl SystemStats {
    pub(super) fn read() -> Self {
        let mut stats = Self::default();
        let mut mem = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        if unsafe { GlobalMemoryStatusEx(&raw mut mem) }.is_ok() {
            let gib = 1024.0 * 1024.0 * 1024.0;
            let total = mem.ullTotalPhys as f32 / gib;
            let avail = mem.ullAvailPhys as f32 / gib;
            stats.mem_pct = mem.dwMemoryLoad;
            // Rounded to the tenth the surfaces print, so the stats only
            // count as changed (and redraw) when what they show changes.
            let tenth = |gb: f32| (gb * 10.0).round() / 10.0;
            stats.mem_used_gb = tenth((total - avail).max(0.0));
            stats.mem_total_gb = tenth(total);
        }
        let mut pwr = SYSTEM_POWER_STATUS::default();
        if unsafe { GetSystemPowerStatus(&raw mut pwr) }.is_ok()
            && pwr.BatteryFlag != 128
            && pwr.BatteryLifePercent <= 100
        {
            stats.battery = Some(pwr.BatteryLifePercent);
            stats.charging = pwr.ACLineStatus == 1;
        }
        stats
    }
}

pub(super) struct Services {
    /// Primary monitor rectangle, in physical pixels.
    pub(super) monitor: RECT,
    pub(super) scale: f32,
    /// The foreground window covers the primary monitor.
    pub(super) fullscreen: bool,
    /// The monitor panels open on, and its scale: the one under the pointer
    /// when they open.
    pub(super) panel: (RECT, f32),
    /// The other monitors, each with its own bar and frame.
    pub(super) others: Vec<OtherMonitor>,
    pub(super) scheme: CaelestiaScheme,
    pub(super) wm: WmSnapshot,
    pub(super) clock: Clock,
    pub(super) system: SystemStats,
    pub(super) active: ActiveWindow,
    /// Revision of the notification history.
    pub(super) notif_rev: u64,
    /// `None` while no output device can be read. The first reading is the
    /// baseline: only later changes open the volume pill.
    pub(super) volume: Option<VolumeSnapshot>,
}

impl Services {
    pub(super) fn new() -> Self {
        let (monitor, scale) = primary_monitor_geometry();
        Self {
            monitor,
            scale,
            fullscreen: foreground_fullscreen(monitor),
            others: other_monitors(),
            panel: pointer_monitor_geometry(),
            scheme: super::backdrop::styled(crate::theme::wallpaper::current_scheme(false)),
            wm: wm::latest_snapshot(),
            clock: Clock::now(),
            system: SystemStats::read(),
            active: ActiveWindow::read(&ActiveWindow::default()),
            notif_rev: super::notifications::history_rev(),
            volume: crate::bar::volume::try_query_volume().ok(),
        }
    }

    /// Re-reads everything but the volume, which has its own change event.
    pub(super) fn refresh(&mut self) -> Changes {
        let mut changes = Changes::NONE;
        let (monitor, scale) = primary_monitor_geometry();
        update(&mut self.monitor, monitor, Changes::SCREEN, &mut changes);
        update(&mut self.scale, scale, Changes::SCREEN, &mut changes);
        let fullscreen = foreground_fullscreen(self.monitor);
        update(
            &mut self.fullscreen,
            fullscreen,
            Changes::FULLSCREEN,
            &mut changes,
        );
        let others = other_monitors();
        update(
            &mut self.others,
            others,
            Changes::SCREEN | Changes::FULLSCREEN,
            &mut changes,
        );
        let scheme = super::backdrop::styled(crate::theme::wallpaper::current_scheme(false));
        update(&mut self.scheme, scheme, Changes::SCHEME, &mut changes);
        let snap = wm::latest_snapshot();
        update(&mut self.wm, snap, Changes::WM, &mut changes);
        update(&mut self.clock, Clock::now(), Changes::CLOCK, &mut changes);
        update(
            &mut self.system,
            SystemStats::read(),
            Changes::SYSTEM,
            &mut changes,
        );
        let active = ActiveWindow::read(&self.active);
        update(&mut self.active, active, Changes::FOCUS, &mut changes);
        let rev = super::notifications::history_rev();
        update(&mut self.notif_rev, rev, Changes::NOTIFS, &mut changes);
        changes
    }

    /// Moves the panels' monitor to the one under the pointer.
    pub(super) fn follow_pointer(&mut self) -> Changes {
        let mut changes = Changes::NONE;
        update(
            &mut self.panel,
            pointer_monitor_geometry(),
            Changes::SCREEN,
            &mut changes,
        );
        changes
    }

    /// Re-reads the volume after its change event.
    pub(super) fn refresh_volume(&mut self) -> Changes {
        let mut changes = Changes::NONE;
        let volume = crate::bar::volume::try_query_volume().ok();
        update(&mut self.volume, volume, Changes::VOLUME, &mut changes);
        changes
    }
}

fn update<T: PartialEq>(slot: &mut T, value: T, flag: Changes, changes: &mut Changes) {
    if *slot != value {
        *slot = value;
        *changes |= flag;
    }
}

/// A monitor besides the primary one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct OtherMonitor {
    /// The id the tiling uses for it.
    pub(super) id: MonitorId,
    /// In physical pixels.
    pub(super) rect: RECT,
    pub(super) scale: f32,
    /// The foreground window covers this monitor.
    pub(super) fullscreen: bool,
}

fn other_monitors() -> Vec<OtherMonitor> {
    crate::desktop::displays()
        .into_iter()
        .filter(|d| !d.primary)
        .map(|d| {
            let (left, top, right, bottom) = d.bounds;
            let rect = RECT {
                left,
                top,
                right,
                bottom,
            };
            OtherMonitor {
                id: MonitorId(d.handle.0 as isize),
                rect,
                scale: dpi_scale_for_monitor(d.handle),
                fullscreen: foreground_fullscreen(rect),
            }
        })
        .collect()
}

fn primary_monitor_geometry() -> (RECT, f32) {
    monitor_geometry(unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) })
}

fn pointer_monitor_geometry() -> (RECT, f32) {
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&raw mut pt) }.is_err() {
        return primary_monitor_geometry();
    }
    monitor_geometry(unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTOPRIMARY) })
}

fn monitor_geometry(mon: HMONITOR) -> (RECT, f32) {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let rect = if unsafe { GetMonitorInfoW(mon, &raw mut info) }.as_bool() {
        info.rcMonitor
    } else {
        RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        }
    };
    let scale = dpi_scale_for_monitor(mon);
    (rect, scale)
}
