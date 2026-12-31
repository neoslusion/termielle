//! Caelestia's dashboard, which slides down from the top edge
//! (`TermielleCaelestiaDash`), with four tabs:
//! - **Dashboard**: clock, weather, now playing, system gauges and a calendar.
//! - **Media**: cover, seek bar, synced lyrics, shuffle and repeat.
//! - **Performance**: CPU, memory and power, plus window manager actions.
//! - **Weather**: now and the coming days.
//!
//! Themes are switched in the launcher (`>scheme`), as in Caelestia.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::input::InputQueue;
use super::services::{Clock, SystemStats};
use crate::animation::FrameBuffer;
use crate::animation::notch::blit_rounded_pixels;
use crate::runtime::wm::{self, WmCommand};
use crate::tasks::MediaInfo;
use crate::tasks::transport::{self, Command as MediaCommand, Request as MediaRequest};
use crate::theme::wallpaper::CaelestiaScheme;
use termielle_wm::snapshot::WmSnapshot;
use windows::Win32::Foundation::{FILETIME, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::GetSystemTimes;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, IDC_HAND, LoadCursorW, MA_NOACTIVATE, SetCursor, WM_APP, WM_KEYDOWN,
    WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_SETCURSOR,
};
use windows::core::{PCWSTR, w};

use super::drawer::Drawer;
use super::space;
use super::truncate_chars;
use super::ui::{self, icon};

const DASH_CLASS: PCWSTR = w!("TermielleCaelestiaDash");
const WM_MOUSELEAVE: u32 = 0x02A3;
pub(crate) const MSG_DASH_INPUT: u32 = WM_APP + 43;

/// Widths of the dash tab's cards, in dp.
const CLOCK_W_DP: u32 = 248;
const MEDIA_W_DP: u32 = 288;
const CAL_W_DP: u32 = 204;
/// Heights of the tab strip and of the dash tab's two rows, in dp.
const STRIP_H_DP: u32 = 32;
const CARD_H_DP: u32 = 132;
const GAUGE_H_DP: u32 = 64;
const DASH_SLIDE_DP: f32 = 18.0;
const MEDIA_REFRESH_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug)]
pub(crate) enum DashEvent {
    Hover(i32, i32),
    Leave,
    Click(i32, i32),
    /// Screen position and wheel delta.
    Wheel(i32, i32, i16),
    Dismiss,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum DashTab {
    #[default]
    Dash,
    Media,
    Perf,
    Weather,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DashTarget {
    Tab(DashTab),
    MediaPrev,
    MediaToggle,
    MediaNext,
    MediaShuffle,
    MediaRepeat,
    /// The media timeline; a click seeks to that point.
    MediaSeek,
    Retile,
    CycleLayout,
    SyncDotfiles,
    Weather,
    /// The month grid; the wheel over it turns the month.
    Calendar,
    Close,
}

/// Whether Windows' Weather app is installed (its `msnweather:` link is
/// registered); checked once.
fn weather_app_installed() -> bool {
    static INSTALLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *INSTALLED.get_or_init(|| {
        let mut key = windows::Win32::System::Registry::HKEY::default();
        let found = unsafe {
            windows::Win32::System::Registry::RegOpenKeyExW(
                windows::Win32::System::Registry::HKEY_CLASSES_ROOT,
                windows::core::w!("msnweather"),
                None,
                windows::Win32::System::Registry::KEY_READ,
                &raw mut key,
            )
        }
        .is_ok();
        if found {
            unsafe {
                let _ = windows::Win32::System::Registry::RegCloseKey(key);
            }
        }
        found
    })
}

#[derive(Clone, Copy, Debug)]
struct DashHit {
    target: DashTarget,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}

impl DashHit {
    fn new(target: DashTarget, (x, y, w, h): ui::Rect) -> Self {
        Self { target, x, y, w, h }
    }
}

impl DashHit {
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && py >= self.y && px < self.x + self.w as i32 && py < self.y + self.h as i32
    }
}

thread_local! {
    static INPUT: InputQueue<DashEvent> = const { InputQueue::new(MSG_DASH_INPUT) };
}

pub(crate) fn drain_dash_events() -> Vec<DashEvent> {
    INPUT.with(InputQueue::drain)
}

fn push_dash_event(ev: DashEvent) {
    INPUT.with(|q| q.push(ev));
}

#[inline]
fn signed_lo(v: usize) -> i32 {
    (v as u16) as i16 as i32
}

#[inline]
fn signed_hi(v: usize) -> i32 {
    ((v >> 16) as u16) as i16 as i32
}

unsafe extern "system" fn dash_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => {
            if let Some(hit) = super::compose::hit_test_shadow(hwnd, lparam) {
                return hit;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR => {
            if let Ok(cursor) = unsafe { LoadCursorW(None, IDC_HAND) } {
                unsafe {
                    SetCursor(Some(cursor));
                }
            }
            LRESULT(1)
        }
        WM_KEYDOWN if wparam.0 as u16 == VK_ESCAPE.0 => {
            push_dash_event(DashEvent::Dismiss);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            INPUT.with(|q| q.track_leave(hwnd));
            let (x, y) = super::compose::content_xy(hwnd, lparam);
            push_dash_event(DashEvent::Hover(x, y));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            INPUT.with(|q| q.left(DashEvent::Leave));
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as u16) as i16;
            push_dash_event(DashEvent::Wheel(
                signed_lo(lparam.0 as usize),
                signed_hi(lparam.0 as usize),
                delta,
            ));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = super::compose::content_xy(hwnd, lparam);
            push_dash_event(DashEvent::Click(x, y));
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct CpuSample {
    idle: u64,
    total: u64,
}

/// Shortest time between two readings; a little under the shell's one-second
/// tick, so a tick that comes early still counts.
const CPU_SAMPLE_INTERVAL: Duration = Duration::from_millis(900);
/// Readings kept: the shown number is the average over the seconds between them.
const CPU_SAMPLES: usize = 4;

/// Whole-PC CPU use, averaged over the last few seconds. Readings are spaced
/// out however often the dashboard redraws: over a few milliseconds, one short
/// burst of work would show as a huge number.
#[derive(Default)]
pub(super) struct CpuMeter {
    samples: VecDeque<(Instant, CpuSample)>,
    /// `None` until two readings exist, about a second after opening.
    pub(super) pct: Option<u32>,
}

impl CpuMeter {
    fn update(&mut self, now: Instant, read: impl FnOnce() -> Option<CpuSample>) {
        if self
            .samples
            .back()
            .is_some_and(|(at, _)| now.duration_since(*at) < CPU_SAMPLE_INTERVAL)
        {
            return;
        }
        let Some(sample) = read() else {
            return;
        };
        if self.samples.len() == CPU_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back((now, sample));
        let (_, first) = self.samples[0];
        let total = sample.total.saturating_sub(first.total);
        if total > 0 {
            let busy = total.saturating_sub(sample.idle.saturating_sub(first.idle));
            self.pct = Some(((busy * 100) / total).min(100) as u32);
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct TelemetrySnapshot {
    cpu_pct: Option<u32>,
    mem_pct: u32,
    mem_used_gb: f32,
    mem_total_gb: f32,
    bat_pct: Option<u8>,
    charging: bool,
    uptime_secs: u64,
    clock: Clock,
}

/// Between the dashboard's cards, in dp.
fn gap() -> u32 {
    space::gap(space::M) as u32
}

/// The width of the dash tab's columns left of the calendar, in dp.
fn left_w() -> u32 {
    CLOCK_W_DP + gap() + MEDIA_W_DP
}

/// The area under the tab strip that each tab fills, in dp.
fn content() -> ui::Rect {
    (
        space::panel(),
        space::pad(space::M) + (STRIP_H_DP + gap()) as i32,
        left_w() + gap() + CAL_W_DP,
        CARD_H_DP + gap() + GAUGE_H_DP,
    )
}

/// The whole panel's width and height, in dp.
fn size() -> (u32, u32) {
    let (x, y, w, h) = content();
    (w + 2 * x as u32, y as u32 + h + x as u32)
}

/// Where the open dashboard sits: centred along the top edge.
pub(crate) fn placement(monitor: RECT, scale: f32, left_inset_dp: u32, top_offset_dp: u32) -> RECT {
    let (w_dp, h_dp) = size();
    let w_px = (w_dp as f32 * scale).round() as i32;
    let h_px = (h_dp as f32 * scale).round() as i32;
    let left_px = (left_inset_dp as f32 * scale).round() as i32;
    let edge_px = (top_offset_dp as f32 * scale).round() as i32;
    let avail_w = (monitor.right - monitor.left - left_px - edge_px).max(w_px);
    let left = monitor.left + left_px + (avail_w - w_px) / 2;
    let top = monitor.top + edge_px + (space::frame() * scale).round() as i32;
    RECT {
        left,
        top,
        right: left + w_px,
        bottom: top + h_px,
    }
}

pub(crate) struct DashboardDrawer {
    pub(super) win: Drawer,
    pub(super) active_tab: DashTab,
    hits: Vec<DashHit>,
    hovered: Option<DashTarget>,
    pub(super) user_host: String,
    pub(super) media_slot: Arc<Mutex<Option<MediaInfo>>>,
    media_fetch_inflight: Arc<Mutex<bool>>,
    /// Months the calendar is turned from now; reset when the dashboard opens.
    month_offset: i32,
    last_media_poll: Option<Instant>,
    pub(super) cpu: CpuMeter,
}

impl DashboardDrawer {
    pub(crate) fn new() -> windows::core::Result<Self> {
        let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".to_owned());
        let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "windows".to_owned());
        Ok(Self {
            win: Drawer::new(DASH_CLASS, Some(dash_wndproc), (0.0, -DASH_SLIDE_DP))?
                .slide_from_frame(),
            active_tab: DashTab::Dash,
            hits: Vec::new(),
            hovered: None,
            user_host: format!("{user}@{}", host.to_ascii_lowercase()),
            media_slot: Arc::new(Mutex::new(None)),
            media_fetch_inflight: Arc::new(Mutex::new(false)),
            last_media_poll: None,
            month_offset: 0,
            cpu: CpuMeter::default(),
        })
    }

    pub(crate) fn is_open(&self) -> bool {
        self.win.anim.is_open_intent()
    }

    pub(crate) fn hwnd(&self) -> HWND {
        self.win.hwnd
    }

    pub(crate) fn is_animating(&self) -> bool {
        self.win.is_animating()
    }

    pub(crate) fn toggle(&mut self) -> bool {
        if self.win.anim.is_open_intent() {
            self.win.anim.close();
            self.hovered = None;
            false
        } else {
            self.win.anim.open();
            self.month_offset = 0;
            self.cpu = CpuMeter::default();
            self.trigger_media_refresh(true);
            true
        }
    }

    pub(crate) fn hide(&mut self) {
        self.win.hide();
        self.hovered = None;
    }

    /// Lightweight 16ms slide+fade tick (zero bitmap re-rasterization).
    pub(crate) fn step_anim(&mut self) -> bool {
        self.win.step()
    }

    fn trigger_media_refresh(&mut self, force: bool) {
        if !force
            && self
                .last_media_poll
                .is_some_and(|t| t.elapsed() < MEDIA_REFRESH_INTERVAL)
        {
            return;
        }
        let Ok(mut inflight) = self.media_fetch_inflight.lock() else {
            return;
        };
        if *inflight {
            return;
        }
        *inflight = true;
        drop(inflight);
        self.last_media_poll = Some(Instant::now());

        let slot = Arc::clone(&self.media_slot);
        let flag = Arc::clone(&self.media_fetch_inflight);
        std::thread::spawn(move || {
            let fresh = crate::tasks::current_media();
            if let Ok(mut g) = slot.lock() {
                *g = fresh;
            }
            if let Ok(mut f) = flag.lock() {
                *f = false;
            }
            super::notify_wm_or_theme_changed();
        });
    }

    fn send_media_command(&mut self, cmd: MediaCommand) {
        let app = self
            .media_slot
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|m| m.app.clone()))
            .unwrap_or_default();
        if app.is_empty() {
            return;
        }
        let slot = Arc::clone(&self.media_slot);
        let flag = Arc::clone(&self.media_fetch_inflight);
        std::thread::spawn(move || {
            let _ = transport::execute(&MediaRequest { app, command: cmd });
            std::thread::sleep(Duration::from_millis(120));
            let fresh = crate::tasks::current_media();
            if let Ok(mut g) = slot.lock() {
                *g = fresh;
            }
            if let Ok(mut f) = flag.lock() {
                *f = false;
            }
            super::notify_wm_or_theme_changed();
        });
    }

    /// Handles a mouse/key event; returns whether the panel needs a repaint.
    pub(crate) fn handle_event(&mut self, ev: DashEvent) -> bool {
        let scale = self.win.scale.max(0.5);
        match ev {
            DashEvent::Dismiss => {
                self.win.anim.close();
                self.hovered = None;
                true
            }
            DashEvent::Leave => self.hovered.take().is_some(),
            DashEvent::Wheel(sx, sy, delta) => {
                // Wheel messages carry screen coordinates.
                let mut pt = windows::Win32::Foundation::POINT { x: sx, y: sy };
                unsafe {
                    let _ =
                        windows::Win32::Graphics::Gdi::ScreenToClient(self.win.hwnd, &raw mut pt);
                }
                let (lx, ly) = (
                    (pt.x as f32 / scale).round() as i32,
                    (pt.y as f32 / scale).round() as i32,
                );
                let on_calendar = self
                    .hits
                    .iter()
                    .any(|h| h.target == DashTarget::Calendar && h.contains(lx, ly));
                if on_calendar && delta != 0 {
                    self.month_offset += if delta > 0 { -1 } else { 1 };
                }
                on_calendar
            }
            DashEvent::Hover(dx, dy) => {
                let lx = (dx as f32 / scale).round() as i32;
                let ly = (dy as f32 / scale).round() as i32;
                let next = self
                    .hits
                    .iter()
                    .find(|h| h.contains(lx, ly))
                    .map(|h| h.target);
                if next != self.hovered {
                    self.hovered = next;
                    return true;
                }
                false
            }
            DashEvent::Click(dx, dy) => {
                let lx = (dx as f32 / scale).round() as i32;
                let ly = (dy as f32 / scale).round() as i32;
                let hit = self.hits.iter().find(|h| h.contains(lx, ly)).copied();
                let target = hit.map(|h| h.target);
                match target {
                    Some(DashTarget::MediaShuffle) => {
                        self.send_media_command(MediaCommand::Shuffle);
                        true
                    }
                    Some(DashTarget::MediaRepeat) => {
                        self.send_media_command(MediaCommand::Repeat);
                        true
                    }
                    Some(DashTarget::MediaSeek) => {
                        let duration = self.media_slot.lock().ok().and_then(|g| {
                            g.as_ref()
                                .and_then(|m| m.timeline.as_ref().map(|t| t.duration_ms))
                        });
                        if let (Some(h), Some(duration)) = (hit, duration) {
                            let ratio = ((lx - h.x) as f32 / h.w.max(1) as f32).clamp(0.0, 1.0);
                            self.send_media_command(MediaCommand::Seek(
                                (duration as f32 * ratio) as u64,
                            ));
                        }
                        true
                    }
                    Some(DashTarget::Close) => {
                        self.hide();
                        false
                    }
                    Some(DashTarget::Tab(tab)) => {
                        if self.active_tab != tab {
                            self.active_tab = tab;
                            if matches!(tab, DashTab::Dash | DashTab::Media) {
                                self.trigger_media_refresh(false);
                            }
                            true
                        } else {
                            false
                        }
                    }
                    Some(DashTarget::MediaPrev) => {
                        self.send_media_command(MediaCommand::Previous);
                        true
                    }
                    Some(DashTarget::MediaToggle) => {
                        self.send_media_command(MediaCommand::Toggle);
                        true
                    }
                    Some(DashTarget::MediaNext) => {
                        self.send_media_command(MediaCommand::Next);
                        true
                    }
                    Some(DashTarget::Retile) => {
                        wm::dispatch(WmCommand::Retile);
                        true
                    }
                    Some(DashTarget::CycleLayout) => {
                        wm::dispatch(WmCommand::CycleLayout);
                        true
                    }
                    Some(DashTarget::SyncDotfiles) => {
                        super::hot_reload_dotfiles();
                        true
                    }
                    // Windows' own Weather app: the shell sends nothing out.
                    Some(DashTarget::Weather) => {
                        let _ = std::process::Command::new("explorer.exe")
                            .arg("msnweather:")
                            .spawn();
                        self.win.anim.close();
                        true
                    }
                    Some(DashTarget::Calendar) | None => false,
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render(
        &mut self,
        monitor: RECT,
        scale: f32,
        left_inset_dp: u32,
        top_offset_dp: u32,
        wm_snap: &WmSnapshot,
        scheme: CaelestiaScheme,
        clock: Clock,
        system: SystemStats,
    ) {
        if !self.win.anim.is_active() {
            return;
        }
        self.trigger_media_refresh(false);

        let telemetry = self.sample_telemetry(clock, system);
        let media = self.media_slot.lock().ok().and_then(|g| g.clone());
        let clients_count = wm::client_count();
        let monitors_count = wm::monitor_count().max(1);

        let (w_dp, h_dp) = size();
        self.win.begin(w_dp, h_dp, scale);

        self.hits.clear();

        ui::panel(&mut self.win.frame, w_dp, h_dp, scheme);

        self.paint_tab_bar(scheme);

        match self.active_tab {
            DashTab::Dash => {
                self.paint_dash_tab(wm_snap, telemetry, media.as_ref(), clients_count, scheme);
                self.paint_calendar(telemetry.clock, scheme);
            }
            DashTab::Media => {
                self.paint_media_tab(media.as_ref(), scheme);
            }
            DashTab::Perf => {
                self.paint_perf_tab(wm_snap, telemetry, clients_count, monitors_count, scheme);
            }
            DashTab::Weather => self.paint_weather_tab(scheme),
        }

        let place = placement(monitor, scale, left_inset_dp, top_offset_dp);
        self.win.present((place.left, place.top));
    }

    fn paint_tab_bar(&mut self, scheme: CaelestiaScheme) {
        let (strip_w, strip_h, tab_w) = (432u32, STRIP_H_DP, 106u32);
        let (w_dp, pad) = (size().0, space::panel());
        let (strip_x, strip_y) = ((w_dp - strip_w) as i32 / 2, space::pad(space::M));
        let f = &mut self.win.frame;
        ui::fill(
            f,
            (strip_x, strip_y, strip_w, strip_h),
            strip_h / 2,
            scheme.surface,
        );
        let tabs = [
            (DashTab::Dash, "Dashboard"),
            (DashTab::Media, "Media"),
            (DashTab::Perf, "Performance"),
            (DashTab::Weather, "Weather"),
        ];
        for (i, (tab, label)) in tabs.into_iter().enumerate() {
            let target = DashTarget::Tab(tab);
            let rect = (
                strip_x + 4 + i as i32 * tab_w as i32,
                strip_y + 4,
                tab_w,
                strip_h - 8,
            );
            let (on, hovered) = (self.active_tab == tab, self.hovered == Some(target));
            if on || hovered {
                ui::button(f, label, rect, on, hovered, scheme);
            } else {
                ui::centred(f, label, rect, ui::CAPTION, true, scheme.secondary);
            }
            self.hits.push(DashHit::new(target, rect));
        }
        ui::text(
            f,
            &self.user_host,
            (pad, strip_y, 150, strip_h),
            ui::CAPTION,
            false,
            scheme.secondary,
        );

        let close = (w_dp as i32 - pad - 28, strip_y + 2, 28, 28);
        ui::icon_button(
            f,
            icon::CLOSE,
            close,
            ui::ICON_TINY,
            self.hovered == Some(DashTarget::Close),
            scheme,
        );
        self.hits.push(DashHit::new(DashTarget::Close, close));
    }

    /// This month, today marked, as Caelestia's dash calendar.
    fn paint_calendar(&mut self, today: Clock, scheme: CaelestiaScheme) {
        let (left, y, _, h) = content();
        let (x, w) = (left + (left_w() + gap()) as i32, CAL_W_DP);
        let f = &mut self.win.frame;
        ui::card(f, (x, y, w, h), scheme);
        self.hits
            .push(DashHit::new(DashTarget::Calendar, (x, y, w, h)));
        let c = shift_month(today, self.month_offset);
        ui::centred(
            f,
            &format!("{} {}", month_long(c.month), c.year),
            (x, y + 10, w, 20),
            ui::TITLE,
            true,
            scheme.primary,
        );
        let first = first_day_of_week();
        let cell_w = (w - 12) / 7;
        let grid_x = x + 6 + ((w - 12) - cell_w * 7) as i32 / 2;
        const NAMES: [&str; 7] = ["S", "M", "T", "W", "T", "F", "S"];
        for col in 0..7u16 {
            let cx = grid_x + i32::from(col) * cell_w as i32;
            ui::centred(
                f,
                NAMES[usize::from((first + col) % 7)],
                (cx, y + 34, cell_w, 18),
                ui::CAPTION,
                false,
                scheme.secondary,
            );
        }
        let (lead, days) = month_layout(c, first);
        let weeks = (u32::from(lead) + u32::from(days)).div_ceil(7);
        let row_h = (h - 60) / weeks.max(5);
        for day in 1..=days {
            let slot = u32::from(lead) + u32::from(day) - 1;
            let cx = grid_x + (slot % 7) as i32 * cell_w as i32;
            let cy = y + 54 + (slot / 7 * row_h) as i32;
            let today = self.month_offset == 0 && day == c.day;
            if today {
                let side = cell_w.min(row_h) - 1;
                let at = (
                    cx + (cell_w - side) as i32 / 2,
                    cy + (row_h - side) as i32 / 2,
                    side,
                    side,
                );
                ui::fill(f, at, side / 2, scheme.accent);
            }
            let ink = if today {
                scheme.on_accent
            } else {
                scheme.primary
            };
            ui::centred(
                f,
                &day.to_string(),
                (cx, cy, cell_w, row_h),
                ui::CAPTION,
                today,
                ink,
            );
        }
    }

    /// Now and the coming days, as Caelestia's weather tab.
    fn paint_weather_tab(&mut self, scheme: CaelestiaScheme) {
        let (x, y, w, h) = content();
        let f = &mut self.win.frame;
        let Some(now) = super::weather::latest() else {
            ui::card(f, (x, y, w, h), scheme);
            empty_state(
                f,
                (x, y, w, h),
                icon::CLOUD,
                "No weather yet",
                "Set services.weatherLocation in shell.json, or turn on Windows location",
                scheme,
            );
            return;
        };
        ui::card(f, (x, y, w, 84), scheme);
        ui::centred(
            f,
            weather_icon(now.code),
            (x + 18, y + 18, 48, 48),
            ui::ICON_HERO,
            false,
            scheme.accent,
        );
        ui::text(
            f,
            &now.temperature_text(),
            (x + 80, y + 18, 110, 48),
            ui::HERO,
            true,
            scheme.primary,
        );
        ui::text(
            f,
            now.description(),
            (x + 200, y + 20, w - 220, 24),
            ui::TITLE,
            true,
            scheme.primary,
        );
        let unit = if now.fahrenheit { 'F' } else { 'C' };
        let mut details = Vec::new();
        if let Some(t) = now.feels_like {
            details.push(format!("Feels like {t:.0}\u{00B0}{unit}"));
        }
        if let Some(h) = now.humidity {
            details.push(format!("Humidity {h}%"));
        }
        if let Some(wind) = now.wind {
            details.push(format!(
                "Wind {wind:.0} {}",
                if now.fahrenheit { "mph" } else { "km/h" }
            ));
        }
        ui::text(
            f,
            &details.join("   "),
            (x + 200, y + 44, w - 220, 20),
            ui::BODY,
            false,
            scheme.secondary,
        );

        let days = now.days.len().min(7);
        if days == 0 {
            return;
        }
        let card_y = y + 84 + gap() as i32;
        let card_h = h - 84 - gap();
        for (i, day) in now.days.iter().take(days).enumerate() {
            let (cx, cw) = ui::column(x, w, i, days, space::gap(space::S));
            let (bg, name) = if i == 0 {
                (scheme.selection, "Today")
            } else {
                (scheme.surface, weekday_short(u16::from(day.weekday)))
            };
            ui::fill(f, (cx, card_y, cw, card_h), ui::CARD_RADIUS, bg);
            ui::centred(
                f,
                name,
                (cx, card_y + 8, cw, 18),
                ui::BODY,
                true,
                scheme.primary,
            );
            ui::centred(
                f,
                weather_icon(day.code),
                (cx, card_y + 30, cw, 26),
                ui::LARGE,
                false,
                scheme.accent,
            );
            ui::centred(
                f,
                super::weather::describe(day.code),
                (cx + 2, card_y + 60, cw - 4, 16),
                ui::CAPTION,
                false,
                scheme.secondary,
            );
            let temps = format!("{:.0}\u{00B0}  {:.0}\u{00B0}", day.high, day.low);
            ui::centred(
                f,
                &temps,
                (cx, card_y + card_h as i32 - 28, cw, 18),
                ui::BODY,
                true,
                scheme.primary,
            );
        }
    }

    fn paint_dash_tab(
        &mut self,
        wm_snap: &WmSnapshot,
        t: TelemetrySnapshot,
        media: Option<&MediaInfo>,
        clients_count: usize,
        scheme: CaelestiaScheme,
    ) {
        let (left, top, ..) = content();
        let card_h = CARD_H_DP;
        let f = &mut self.win.frame;

        // Clock and weather.
        let (x, w) = (left, CLOCK_W_DP);
        ui::card(f, (x, top, w, card_h), scheme);
        let c = t.clock;
        let (tx, tw) = (x + 18, w - 36);
        ui::text(
            f,
            &format!("{:02}:{:02}", super::services::shown_hour(c.hour), c.minute),
            (tx, top + 14, 120, 42),
            ui::HERO,
            true,
            scheme.accent,
        );
        let date = format!(
            "{}, {} {}",
            weekday_short(c.weekday),
            month_short(c.month),
            c.day
        );
        ui::text(
            f,
            &date,
            (tx, top + 62, tw, 20),
            ui::TITLE,
            true,
            scheme.primary,
        );
        ui::text(
            f,
            &format!("Up {}", format_uptime(t.uptime_secs)),
            (tx, top + 82, tw, 16),
            ui::CAPTION,
            false,
            scheme.secondary,
        );
        let place = format!(
            "Workspace {}, {}",
            wm_snap.active_workspace.max(1),
            ui::count(clients_count, "window")
        );
        ui::text(
            f,
            &place,
            (tx, top + 100, tw, 16),
            ui::CAPTION,
            false,
            scheme.secondary,
        );
        if let Some(w) = super::weather::latest() {
            ui::right(
                f,
                &w.temperature_text(),
                (tx + 120, top + 14, tw - 120, 24),
                ui::LARGE,
                true,
                scheme.primary,
            );
            ui::right(
                f,
                w.description(),
                (tx + 110, top + 38, tw - 110, 16),
                ui::CAPTION,
                false,
                scheme.secondary,
            );
        }

        // Now playing.
        let x = x + (w + gap()) as i32;
        let w = MEDIA_W_DP;
        ui::card(f, (x, top, w, card_h), scheme);
        match media.filter(|m| !m.title.is_empty()) {
            Some(m) => {
                draw_cover(f, m, (x + 14, top + 14, 60, 60), 12, scheme);
                let (tx, tw) = (x + 88, w - 102);
                ui::text(
                    f,
                    &m.title,
                    (tx, top + 14, tw, 20),
                    ui::TITLE,
                    true,
                    scheme.primary,
                );
                ui::text(
                    f,
                    &m.artist,
                    (tx, top + 35, tw, 18),
                    ui::BODY,
                    false,
                    scheme.secondary,
                );
                ui::text(
                    f,
                    &pretty_app_label(&m.app),
                    (tx, top + 55, tw, 16),
                    ui::CAPTION,
                    false,
                    scheme.secondary,
                );
                self.paint_transport((x, top + 86, w, 34), m.playing, scheme);
            }
            None => empty_state(
                f,
                (x, top, w, card_h),
                icon::MUSIC,
                "Nothing playing",
                "Start a song or video in any app",
                scheme,
            ),
        }

        // CPU, memory and power.
        let (gap, row_h) = (gap(), GAUGE_H_DP);
        let row_y = top + (card_h + gap) as i32;
        let (power, ratio) = match t.bat_pct {
            Some(p) => (format!("{p}%"), p as f32 / 100.0),
            None => ("Plugged in".to_owned(), 1.0),
        };
        let gauges = [
            (
                icon::CPU,
                "CPU",
                t.cpu_pct
                    .map_or_else(|| "–".to_owned(), |p| format!("{p}%")),
                t.cpu_pct.unwrap_or(0) as f32 / 100.0,
                scheme.accent,
            ),
            (
                icon::MEMORY,
                "Memory",
                format!("{}%", t.mem_pct),
                t.mem_pct as f32 / 100.0,
                scheme.accent_secondary,
            ),
            (
                icon::BATTERY[10],
                if t.charging { "Charging" } else { "Power" },
                power,
                ratio,
                scheme.accent,
            ),
        ];
        let f = &mut self.win.frame;
        for (i, (glyph, label, value, ratio, color)) in gauges.into_iter().enumerate() {
            let (x, w) = ui::column(left, left_w(), i, 3, gap as i32);
            let rect = (x, row_y, w, row_h);
            draw_gauge(f, rect, glyph, label, &value, ratio, color, scheme);
        }
    }

    fn paint_media_tab(&mut self, media: Option<&MediaInfo>, scheme: CaelestiaScheme) {
        let (x, y, w, h) = content();
        let f = &mut self.win.frame;
        ui::card(f, (x, y, w, h), scheme);
        let Some(m) = media.filter(|m| !m.title.is_empty()) else {
            empty_state(
                f,
                (x, y, w, h),
                icon::MUSIC,
                "Nothing playing",
                "Start a song or video in any app",
                scheme,
            );
            return;
        };
        let art = h - 36;
        draw_cover(f, m, (x + 18, y + 18, art, art), 18, scheme);
        let tx = x + 18 + art as i32 + 24;
        let full_w = (x + w as i32 - 24 - tx) as u32;
        let mut tw = full_w;

        // Synced lyrics beside the title: the line before, the one sung now
        // and the next, as Caelestia's media page shows them.
        let timeline = m.timeline.as_ref().filter(|t| t.duration_ms > 0);
        let lyrics = timeline.and_then(|t| {
            Some((
                super::lyrics::for_track(&m.artist, &m.title, Some(t.duration_ms))?,
                t,
            ))
        });
        if let Some((lyrics, t)) = lyrics {
            tw = full_w / 2 - 12;
            let (lx, lw) = (tx + tw as i32 + 24, full_w - tw - 24);
            let now = lyrics.line_at(t.position_ms);
            let at = |i: Option<usize>| {
                i.and_then(|i| lyrics.lines.get(i))
                    .map_or("", |(_, s)| s.as_str())
            };
            ui::text(
                f,
                at(now.and_then(|i| i.checked_sub(1))),
                (lx, y + 18, lw, 18),
                ui::CAPTION,
                false,
                scheme.secondary,
            );
            ui::text(
                f,
                at(now),
                (lx, y + 38, lw, 24),
                ui::TITLE,
                true,
                scheme.accent,
            );
            ui::text(
                f,
                at(Some(now.map_or(0, |i| i + 1))),
                (lx, y + 64, lw, 18),
                ui::CAPTION,
                false,
                scheme.secondary,
            );
        }
        ui::text(
            f,
            &m.title,
            (tx, y + 16, tw, 28),
            ui::LARGE,
            true,
            scheme.primary,
        );
        ui::text(
            f,
            &m.artist,
            (tx, y + 45, tw, 20),
            ui::BODY,
            false,
            scheme.secondary,
        );
        ui::text(
            f,
            &pretty_app_label(&m.app),
            (tx, y + 66, tw, 18),
            ui::CAPTION,
            false,
            scheme.secondary,
        );

        let bar_y = y + 104;
        if let Some(t) = timeline {
            let ratio = t.position_ms as f32 / t.duration_ms as f32;
            ui::meter(f, (tx, bar_y, full_w, 6), ratio, scheme.accent, scheme);
            ui::text(
                f,
                &format_mmss(t.position_ms),
                (tx, bar_y + 10, 80, 16),
                ui::CAPTION,
                false,
                scheme.secondary,
            );
            ui::right(
                f,
                &format_mmss(t.duration_ms),
                (tx, bar_y + 10, full_w, 16),
                ui::CAPTION,
                false,
                scheme.secondary,
            );
            self.hits.push(DashHit::new(
                DashTarget::MediaSeek,
                (tx, bar_y - 7, full_w, 20),
            ));
        }

        // Shuffle left of the controls, repeat right, when the player has them.
        let controls = (tx, y + h as i32 - 58, full_w, 40);
        self.paint_transport(controls, m.playing, scheme);
        let middle = tx + full_w as i32 / 2;
        let repeat = m.repeat.map(|mode| match mode {
            crate::tasks::RepeatMode::Off => (icon::REPEAT, false),
            crate::tasks::RepeatMode::List => (icon::REPEAT, true),
            crate::tasks::RepeatMode::Track => (icon::REPEAT_ONE, true),
        });
        let toggles = [
            (
                m.shuffle.map(|on| (icon::SHUFFLE, on)),
                DashTarget::MediaShuffle,
                middle - 132,
            ),
            (repeat, DashTarget::MediaRepeat, middle + 92),
        ];
        let f = &mut self.win.frame;
        for (state, target, x) in toggles {
            let Some((glyph, on)) = state else { continue };
            let rect = (x, controls.1, 40, 40);
            if on {
                ui::fill(f, rect, 20, scheme.selection);
                ui::centred(f, glyph, rect, ui::ICON, false, scheme.accent);
            } else {
                ui::icon_button(
                    f,
                    glyph,
                    rect,
                    ui::ICON,
                    self.hovered == Some(target),
                    scheme,
                );
            }
            self.hits.push(DashHit::new(target, rect));
        }
    }

    fn paint_perf_tab(
        &mut self,
        wm_snap: &WmSnapshot,
        t: TelemetrySnapshot,
        clients_count: usize,
        monitors_count: usize,
        scheme: CaelestiaScheme,
    ) {
        let (x, top, w, h) = content();
        let row_gap = space::gap(space::S);
        let f = &mut self.win.frame;
        let (power, ratio) = match t.bat_pct {
            Some(p) if t.charging => (format!("{p}%, charging"), p as f32 / 100.0),
            Some(p) => (format!("{p}%, on battery"), p as f32 / 100.0),
            None => ("Plugged in".to_owned(), 1.0),
        };
        let memory = format!("{:.1} of {:.1} GB", t.mem_used_gb, t.mem_total_gb);
        let rows = [
            (
                icon::CPU,
                "CPU",
                t.cpu_pct
                    .map_or_else(|| "–".to_owned(), |p| format!("{p}%")),
                t.cpu_pct.unwrap_or(0) as f32 / 100.0,
                scheme.accent,
            ),
            (
                icon::MEMORY,
                "Memory",
                memory,
                t.mem_pct as f32 / 100.0,
                scheme.accent_secondary,
            ),
            (icon::BATTERY[10], "Power", power, ratio, scheme.accent),
        ];
        for (i, (glyph, label, value, ratio, color)) in rows.into_iter().enumerate() {
            let rect = (x, top + i as i32 * (48 + row_gap), w, 48);
            ui::card(f, rect, scheme);
            ui::centred(
                f,
                glyph,
                (x + 14, rect.1, 24, 48),
                ui::ICON_ROW,
                false,
                color,
            );
            ui::text(
                f,
                label,
                (x + 50, rect.1 + 7, 200, 18),
                ui::BODY,
                true,
                scheme.primary,
            );
            ui::right(
                f,
                &value,
                (x + 250, rect.1 + 7, w - 266, 18),
                ui::BODY,
                true,
                scheme.primary,
            );
            ui::meter(f, (x + 50, rect.1 + 32, w - 66, 6), ratio, color, scheme);
        }

        let act_y = top + h as i32 - 32;
        let weather = weather_app_installed().then_some((DashTarget::Weather, "Weather", 84u32));
        let actions: Vec<(DashTarget, &str, u32)> = weather
            .into_iter()
            .chain([
                (DashTarget::Retile, "Retile", 78u32),
                (DashTarget::CycleLayout, "Next layout", 96u32),
                (DashTarget::SyncDotfiles, "Reload config", 108u32),
            ])
            .collect();
        let mut ax =
            x + w as i32 - actions.iter().map(|a| a.2 as i32 + row_gap).sum::<i32>() + row_gap;
        let summary = format!(
            "Up {}   Workspace {} ({})   {} on {}",
            format_uptime(t.uptime_secs),
            wm_snap.active_workspace.max(1),
            wm_snap.active_layout.badge(),
            ui::count(clients_count, "window"),
            ui::count(monitors_count, "display"),
        );
        ui::text(
            f,
            &summary,
            (x + 4, act_y, (ax - x - 16).max(0) as u32, 32),
            ui::CAPTION,
            false,
            scheme.secondary,
        );
        for (target, label, w) in actions {
            let rect = (ax, act_y, w, 32);
            ui::button(f, label, rect, false, self.hovered == Some(target), scheme);
            self.hits.push(DashHit::new(target, rect));
            ax += w as i32 + row_gap;
        }
    }

    fn paint_transport(&mut self, rect: ui::Rect, playing: bool, scheme: CaelestiaScheme) {
        let targets = [
            DashTarget::MediaPrev,
            DashTarget::MediaToggle,
            DashTarget::MediaNext,
        ];
        let hovered = targets.iter().position(|t| self.hovered == Some(*t));
        let rects = ui::transport(&mut self.win.frame, rect, playing, hovered, scheme);
        self.hits.extend(
            targets
                .into_iter()
                .zip(rects)
                .map(|(t, r)| DashHit::new(t, r)),
        );
    }

    fn sample_telemetry(&mut self, clock: Clock, system: SystemStats) -> TelemetrySnapshot {
        self.cpu.update(Instant::now(), read_cpu_sample);

        let uptime_secs = unsafe { GetTickCount64() } / 1000;
        TelemetrySnapshot {
            cpu_pct: self.cpu.pct,
            mem_pct: system.mem_pct,
            mem_used_gb: system.mem_used_gb,
            mem_total_gb: system.mem_total_gb,
            bat_pct: system.battery,
            charging: system.charging,
            uptime_secs,
            clock,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_gauge(
    f: &mut FrameBuffer,
    rect: ui::Rect,
    glyph: &str,
    label: &str,
    value: &str,
    ratio: f32,
    color: [u8; 4],
    scheme: CaelestiaScheme,
) {
    let (x, y, w, h) = rect;
    ui::card(f, rect, scheme);
    let line = (h - 14) as i32 / 2 - 9;
    ui::centred(f, glyph, (x + 12, y + line, 18, 18), ui::ICON, false, color);
    ui::text(
        f,
        label,
        (x + 36, y + line, w - 90, 18),
        ui::BODY,
        false,
        scheme.secondary,
    );
    ui::right(
        f,
        value,
        (x + 36, y + line, w - 50, 18),
        ui::TITLE,
        true,
        scheme.primary,
    );
    ui::meter(
        f,
        (x + 14, y + h as i32 - 18, w - 28, 6),
        ratio,
        color,
        scheme,
    );
}

fn draw_cover(
    f: &mut FrameBuffer,
    media: &MediaInfo,
    rect: ui::Rect,
    radius: u32,
    scheme: CaelestiaScheme,
) {
    let (x, y, w, h) = rect;
    match &media.thumbnail {
        Some(art) => blit_rounded_pixels(
            f,
            &art.pixels_pbgra,
            art.width,
            art.height,
            x,
            y,
            w,
            h,
            radius,
        ),
        None => {
            ui::fill(f, rect, radius, scheme.raised);
            ui::centred(f, icon::MUSIC, rect, h as i32 / 3, false, scheme.accent);
        }
    }
}

/// What a card shows when it has nothing to show.
fn empty_state(
    f: &mut FrameBuffer,
    (x, y, w, h): ui::Rect,
    glyph: &str,
    title: &str,
    hint: &str,
    scheme: CaelestiaScheme,
) {
    let top = y + (h as i32 - 78) / 2;
    ui::centred(
        f,
        glyph,
        (x, top, w, 32),
        ui::ICON_LARGE,
        false,
        scheme.accent,
    );
    ui::centred(
        f,
        title,
        (x, top + 38, w, 20),
        ui::TITLE,
        true,
        scheme.primary,
    );
    ui::centred(
        f,
        hint,
        (x + 8, top + 60, w - 16, 18),
        ui::CAPTION,
        false,
        scheme.secondary,
    );
}

/// Plain Unicode symbols: the icon font has no rain, snow or storm.
fn weather_icon(code: u16) -> &'static str {
    match code {
        0 | 1 => icon::BRIGHTNESS,
        51..=67 | 80..=82 => "\u{2602}",
        71..=77 | 85 | 86 => "\u{2744}",
        95..=99 => "\u{26A1}",
        _ => icon::CLOUD,
    }
}

fn filetime_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn read_cpu_sample() -> Option<CpuSample> {
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe {
        GetSystemTimes(
            Some(&raw mut idle),
            Some(&raw mut kernel),
            Some(&raw mut user),
        )
    }
    .ok()?;
    let idle_v = filetime_u64(idle);
    let total_v = filetime_u64(kernel).saturating_add(filetime_u64(user));
    Some(CpuSample {
        idle: idle_v,
        total: total_v,
    })
}

fn format_uptime(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

fn format_mmss(ms: u64) -> String {
    let total_secs = ms / 1000;
    format!("{:02}:{:02}", total_secs / 60, total_secs % 60)
}

pub(super) fn weekday_short(dow: u16) -> &'static str {
    match dow {
        0 => "Sun",
        1 => "Mon",
        2 => "Tue",
        3 => "Wed",
        4 => "Thu",
        5 => "Fri",
        _ => "Sat",
    }
}

/// First day of the week from the Windows region setting; 0 = Sunday.
fn first_day_of_week() -> u16 {
    use windows::Win32::Globalization::{GetLocaleInfoEx, LOCALE_IFIRSTDAYOFWEEK};
    let mut buf = [0u16; 4];
    let n = unsafe {
        GetLocaleInfoEx(
            windows::core::PCWSTR::null(),
            LOCALE_IFIRSTDAYOFWEEK,
            Some(&mut buf),
        )
    };
    // Windows counts 0 = Monday ... 6 = Sunday.
    match (n > 1).then(|| buf[0].wrapping_sub(u16::from(b'0'))) {
        Some(d) if d <= 6 => (d + 1) % 7,
        _ => 1,
    }
}

/// Empty cells before the 1st with weeks starting on `first` (0 = Sunday),
/// and the number of days in the month.
/// `c` moved by `months`; off the current month, it stands on the 1st.
fn shift_month(c: Clock, months: i32) -> Clock {
    if months == 0 {
        return c;
    }
    let index = i32::from(c.year) * 12 + i32::from(c.month) - 1 + months;
    let (year, month) = (index.div_euclid(12), index.rem_euclid(12) + 1);
    let weekday = super::weather::weekday(year, month, 1).unwrap_or(0);
    Clock {
        year: year.clamp(1, 9999) as u16,
        month: month as u16,
        day: 1,
        weekday: u16::from(weekday),
        ..c
    }
}

fn month_layout(c: Clock, first: u16) -> (u16, u16) {
    let first_weekday = (c.weekday + 7 * 5 - (c.day - 1) % 7) % 7;
    let leap = (c.year % 4 == 0 && c.year % 100 != 0) || c.year % 400 == 0;
    let days = match c.month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    ((first_weekday + 7 - first) % 7, days)
}

fn month_long(m: u16) -> &'static str {
    const NAMES: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    NAMES.get(usize::from(m.max(1) - 1)).copied().unwrap_or("")
}

fn month_short(m: u16) -> &'static str {
    match m {
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        _ => "Dec",
    }
}

fn pretty_app_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "Player".to_owned();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("spotify") {
        "Spotify".to_owned()
    } else if lower.contains("chrome") {
        "Chrome".to_owned()
    } else if lower.contains("msedge") || lower.contains("edge") {
        "Edge".to_owned()
    } else if lower.contains("firefox") || lower.contains("zen") {
        "Browser".to_owned()
    } else {
        let base = trimmed
            .rsplit(['\\', '/', '!'])
            .next()
            .unwrap_or(trimmed)
            .strip_suffix(".exe")
            .unwrap_or(trimmed);
        truncate_chars(base, 14)
    }
}

#[cfg(test)]
mod cpu_meter_tests {
    use super::{CpuMeter, CpuSample};
    use std::time::{Duration, Instant};

    #[test]
    fn redraws_do_not_disturb_the_cpu_average() {
        let start = Instant::now();
        let mut meter = CpuMeter::default();
        let mut at = |ms: u64, idle: u64, total: u64| {
            meter.update(start + Duration::from_millis(ms), || {
                Some(CpuSample { idle, total })
            });
            meter.pct
        };
        assert_eq!(at(0, 0, 0), None, "one reading says nothing yet");
        assert_eq!(at(20, 0, 20), None, "a redraw 20 ms later is not a reading");
        assert_eq!(at(1000, 900, 1000), Some(10));
        assert_eq!(at(1030, 900, 1030), Some(10), "a busy 30 ms is not 100%");
        assert_eq!(at(2000, 1400, 2000), Some(30), "averaged: 10% then 50%");
        assert_eq!(at(3000, 2400, 3000), Some(20));
        assert_eq!(at(4000, 3400, 4000), Some(16), "the first second has left");
    }
}

#[cfg(test)]
mod calendar_tests {
    use super::{Clock, month_layout, shift_month};

    fn clock(year: u16, month: u16, day: u16, weekday: u16) -> Clock {
        Clock {
            year,
            month,
            day,
            weekday,
            ..Clock::default()
        }
    }

    #[test]
    fn month_layout_places_the_first_and_counts_days() {
        // 16 Dec 2026 is a Wednesday; 1 Dec 2026 is a Tuesday.
        let dec = clock(2026, 12, 16, 3);
        assert_eq!(
            month_layout(dec, 0),
            (2, 31),
            "Sunday-first: Sun, Mon empty"
        );
        assert_eq!(month_layout(dec, 1), (1, 31), "Monday-first: Mon empty");
        // February in leap and common years; 29 Feb 2028 is a Tuesday.
        assert_eq!(month_layout(clock(2028, 2, 29, 2), 1).1, 29);
        assert_eq!(
            month_layout(clock(2026, 2, 1, 0), 1),
            (6, 28),
            "1 Feb 2026 is a Sunday"
        );
        assert_eq!(
            month_layout(clock(2100, 2, 1, 1), 0).1,
            28,
            "2100 is not a leap year"
        );
    }

    #[test]
    fn the_wheel_turns_months_across_years() {
        let dec = clock(2026, 12, 16, 3);
        let jan = shift_month(dec, 1);
        assert_eq!(
            (jan.year, jan.month, jan.day, jan.weekday),
            (2027, 1, 1, 5),
            "1 Jan 2027 is a Friday"
        );
        let feb = shift_month(dec, -10);
        assert_eq!((feb.year, feb.month), (2026, 2));
        assert_eq!(month_layout(feb, 1), (6, 28), "1 Feb 2026 is a Sunday");
    }
}
