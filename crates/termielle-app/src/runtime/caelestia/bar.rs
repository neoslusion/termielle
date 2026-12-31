//! 1:1 Caelestia left-edge vertical status bar (`TermielleCaelestiaBar`).
//!
//! Layout follows upstream `caelestia-dots/shell` top-to-bottom:
//! - Launcher / Logo pill (click toggles launcher)
//! - Spring-morphing vertical workspace rail (click or mouse-wheel to switch)
//! - Hyprland layout badge (`BSP` / `MST` / `MON` / `FLT`, click to cycle)
//! - Tray, clock (`HH` over `MM`) and status icons, the battery among them
//! - Power / Lock button at the bottom edge
//!
//! Reserves the left screen edge via Win32 `SHAppBarMessage(ABE_LEFT)` and
//! unregisters cleanly on drop.

use std::collections::HashMap;

use super::backdrop;
use super::compose::ComposedPanel;
use super::input::InputQueue;
use super::panel_window::PanelWindow;
use super::popout::PopoutKind;
use super::services::{Clock, SystemStats};
use super::ui::{self, icon};
use crate::animation::notch::{Face, draw_rounded_rect};
use crate::animation::{FrameBuffer, dwrite};
use crate::runtime::layered::present_layered;
use crate::runtime::wm::{self, WmCommand};
use crate::theme::wallpaper::CaelestiaScheme;
use termielle_compose::TextStrip;
use termielle_platform::link::NetworkLink;
use termielle_wm::snapshot::{MonitorId, WmSnapshot};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DestroyWindow, HWND_TOPMOST, IDC_HAND, LoadCursorW, MA_NOACTIVATE, SW_HIDE,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetCursor,
    SetWindowPos, ShowWindow, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_RBUTTONUP, WM_SETCURSOR, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};
use windows::core::{PCWSTR, w};

const BAR_CLASS: PCWSTR = w!("TermielleCaelestiaBar");
const WM_MOUSELEAVE: u32 = 0x02A3;

/// Custom thread message posted from the bar wndproc back to the Caelestia worker loop.
pub(crate) const MSG_BAR_INPUT: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 42;

#[derive(Clone, Copy, Debug)]
pub(crate) enum BarInputEvent {
    Hover(i32, i32),
    Leave,
    Press(i32, i32),
    Click(i32, i32),
    RightClick(i32, i32),
    Wheel(i32, i32, i16),
}

thread_local! {
    static INPUT: InputQueue<(HWND, BarInputEvent)> = const { InputQueue::new(MSG_BAR_INPUT) };
}

/// Input since the last drain, with the bar window it happened on.
pub(crate) fn drain_bar_events() -> Vec<(HWND, BarInputEvent)> {
    INPUT.with(InputQueue::drain)
}

fn push_bar_event(hwnd: HWND, ev: BarInputEvent) {
    INPUT.with(|q| q.push((hwnd, ev)));
}

#[inline]
fn signed_lo_word(v: usize) -> i32 {
    (v as u16) as i16 as i32
}

#[inline]
fn signed_hi_word(v: usize) -> i32 {
    ((v >> 16) as u16) as i16 as i32
}

unsafe extern "system" fn bar_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR => {
            if let Ok(cursor) = unsafe { LoadCursorW(None, IDC_HAND) } {
                unsafe {
                    SetCursor(Some(cursor));
                }
            }
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            INPUT.with(|q| q.track_leave(hwnd));
            let x = signed_lo_word(lparam.0 as usize);
            let y = signed_hi_word(lparam.0 as usize);
            push_bar_event(hwnd, BarInputEvent::Hover(x, y));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            INPUT.with(|q| q.left((hwnd, BarInputEvent::Leave)));
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = signed_lo_word(lparam.0 as usize);
            let y = signed_hi_word(lparam.0 as usize);
            push_bar_event(hwnd, BarInputEvent::Press(x, y));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = signed_lo_word(lparam.0 as usize);
            let y = signed_hi_word(lparam.0 as usize);
            push_bar_event(hwnd, BarInputEvent::Click(x, y));
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let x = signed_lo_word(lparam.0 as usize);
            let y = signed_hi_word(lparam.0 as usize);
            push_bar_event(hwnd, BarInputEvent::RightClick(x, y));
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as u16) as i16;
            let x = signed_lo_word(lparam.0 as usize);
            let y = signed_hi_word(lparam.0 as usize);
            push_bar_event(hwnd, BarInputEvent::Wheel(x, y, delta));
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HitTarget {
    Launcher,
    Workspace(u8),
    Layout,
    Title,
    Sound,
    Network,
    Privacy,
    Clock,
    System,
    Power,
    /// A tray icon, by its index in the tray's list.
    Tray(u16),
    /// A special workspace, by its index in [`special_list`].
    Special(u8),
}

/// The special workspaces the rail lists while one is shown: those with
/// windows, plus the shown one.
fn special_list(snap: &WmSnapshot) -> Vec<String> {
    let mut list = snap.special_workspaces.clone();
    if let Some(active) = &snap.active_special_workspace {
        if !list.contains(active) {
            list.push(active.clone());
        }
    }
    list
}

#[derive(Clone, Copy, Debug)]
struct HitZone {
    target: HitTarget,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}

impl HitZone {
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && py >= self.y && px < self.x + self.w as i32 && py < self.y + self.h as i32
    }
}

/// The `bar.statusIcons` entries the bar can draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StatusIcons {
    /// Caps and Num Lock, shown only while on (`lockStatus`).
    pub(crate) lock_status: bool,
    pub(crate) audio: bool,
    pub(crate) network: bool,
    pub(crate) battery: bool,
}

impl StatusIcons {
    pub(crate) fn from_ids(ids: &[String]) -> Self {
        let has = |id: &str| ids.iter().any(|i| i == id);
        Self {
            lock_status: has("lockStatus"),
            audio: has("audio"),
            network: has("network"),
            battery: has("battery"),
        }
    }
}

/// What the bar shows, and where.
#[derive(Clone, Copy)]
pub(super) struct BarInput<'a> {
    pub(super) fullscreen_suppressed: bool,
    pub(super) reserve_appbar: bool,
    pub(super) monitor: RECT,
    pub(super) scale: f32,
    pub(super) width_dp: u32,
    pub(super) wm_snap: &'a WmSnapshot,
    pub(super) scheme: CaelestiaScheme,
    pub(super) clock: Clock,
    pub(super) system: SystemStats,
    pub(super) title: &'a str,
    pub(super) icons: StatusIcons,
    pub(super) bar_clock: termielle_wm::dotfiles::BarClock,
    pub(super) link: NetworkLink,
}

impl BarInput<'_> {
    /// The battery's symbol, and whether it is low; `None` when it isn't shown.
    fn battery(&self) -> Option<(&'static str, bool)> {
        let pct = self.system.battery.filter(|_| self.icons.battery)?;
        let charging = self.system.charging;
        Some((battery_icon(pct, charging), pct <= 20 && !charging))
    }
}

/// An upright battery filled in tenths, with a bolt while plugged in.
fn battery_icon(pct: u8, charging: bool) -> &'static str {
    let tenth = usize::from((pct.min(100) + 5) / 10);
    if charging {
        icon::BATTERY_CHARGING[tenth]
    } else {
        icon::BATTERY[tenth]
    }
}

/// The symbol Windows' own taskbar shows for this link.
fn link_icon(link: NetworkLink) -> &'static str {
    match link {
        NetworkLink::Wifi(0 | 1) => icon::WIFI_1,
        NetworkLink::Wifi(2) => icon::WIFI_2,
        NetworkLink::Wifi(3) => icon::WIFI_3,
        NetworkLink::Wifi(_) => icon::WIFI,
        NetworkLink::Lan => icon::LAN,
        NetworkLink::Offline => icon::OFFLINE,
        NetworkLink::Other => icon::NETWORK,
    }
}

/// Everything the bar draws. A render whose key matches the last one, with no
/// pill animation running, leaves the window as it is.
#[derive(Clone, PartialEq)]
struct BarKey {
    monitor: (i32, i32, i32, i32),
    scale_bits: u32,
    width_px: u32,
    snap: WmSnapshot,
    scheme: CaelestiaScheme,
    hovered: Option<HitTarget>,
    clock: Clock,
    bar_clock: termielle_wm::dotfiles::BarClock,
    battery: Option<(&'static str, bool)>,
    title: String,
    tray: u64,
    icons: StatusIcons,
    link: NetworkLink,
    locks: (bool, bool),
    privacy: termielle_platform::privacy::PrivacyState,
    window_icons: u64,
    backdrop: u64,
    fonts: u32,
}

/// Manages the interactive 1:1 Caelestia left vertical bar + `ABE_LEFT` AppBar reservation.
pub(crate) struct VerticalBar {
    hwnd: HWND,
    visible: bool,
    appbar_registered: bool,
    last_appbar: Option<(RECT, u32)>,
    pub(super) frame: FrameBuffer,
    hits: Vec<HitZone>,
    hovered: Option<HitTarget>,
    /// Animated height (logical dp) per workspace id `1..=9` for Caelestia's pill morphing.
    ws_heights: HashMap<u8, f32>,
    last_scale: f32,
    /// Top of the monitor the bar was last drawn on, in device pixels.
    last_top: i32,
    last_key: Option<BarKey>,
    /// What the wheel does (`bar.scrollActions`).
    scroll: termielle_wm::dotfiles::BarScroll,
    /// Volume and brightness percent per wheel notch.
    steps: (u8, u8),
    /// Caps Lock and Num Lock.
    locks: (bool, bool),
    privacy: termielle_platform::privacy::PrivacyState,
    /// App icons under the workspace numbers (`bar.workspaces.showWindows`).
    ws_windows: termielle_wm::dotfiles::WorkspaceWindows,
    monitor: Option<MonitorId>,
    composed: Option<ComposedPanel>,
    /// The window title over the frame, when composed.
    title: Option<TextStrip>,
    /// The last title and the key it fades by.
    title_key: (String, u64),
}

/// Horizontal inset of the bar's pills, in logical dp.
const PAD_X: i32 = 6;

/// Size of a window icon in a workspace pill, and the space each takes.
const WS_ICON_DP: u32 = 14;
const WS_ICON_STEP_DP: f32 = 17.0;

/// Icons of the windows on each workspace, by workspace id.
type WorkspaceIcons = HashMap<u8, Vec<std::sync::Arc<crate::animation::FrameBuffer>>>;

/// The active pill's device-pixel x, y, w, h, and radius.
type ActivePill = (f32, f32, f32, f32, f32);

/// The `(id, active, occupied)` slots on the workspace rail, falling back to
/// five placeholders when the WM reports no workspaces.
fn workspace_slots(wm_snap: &WmSnapshot) -> Vec<(u8, bool, bool)> {
    let count = if wm_snap.workspaces.is_empty() {
        5
    } else {
        wm_snap.workspaces.len()
    };
    (0..count)
        .map(|i| {
            if let Some(info) = wm_snap.workspaces.get(i) {
                (info.id, info.active, info.occupied)
            } else {
                ((i + 1) as u8, i == 0, false)
            }
        })
        .collect()
}

/// A workspace pill's height without window icons.
fn ws_base_height(active: bool, occupied: bool) -> f32 {
    if active {
        34.0
    } else if occupied {
        22.0
    } else {
        16.0
    }
}

/// What a wheel notch over the bar does, as Caelestia's bar does it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WheelAction {
    Workspace(i8),
    Volume(i8),
    Brightness(i8),
}

/// Over the workspaces it switches workspace; elsewhere the top half of the
/// bar steps the volume and the bottom half the brightness, by
/// `(volume, brightness)` percent.
fn wheel_action(
    scroll: termielle_wm::dotfiles::BarScroll,
    on_workspaces: bool,
    upper_half: bool,
    delta: i16,
    steps: (u8, u8),
) -> Option<WheelAction> {
    if delta == 0 {
        return None;
    }
    let up = delta > 0;
    if on_workspaces {
        return scroll
            .workspaces
            .then_some(WheelAction::Workspace(if up { -1 } else { 1 }));
    }
    let step = |percent: u8| {
        let percent = percent.min(100) as i8;
        if up { percent } else { -percent }
    };
    if upper_half {
        scroll.volume.then_some(WheelAction::Volume(step(steps.0)))
    } else {
        scroll
            .brightness
            .then_some(WheelAction::Brightness(step(steps.1)))
    }
}

impl VerticalBar {
    /// App icons per workspace, tiled windows first as the WM lists them, up
    /// to `maxWindowIcons`; empty when `showWindows` is off.
    fn workspace_icons(&self) -> WorkspaceIcons {
        let mut out = HashMap::new();
        if !self.ws_windows.show || self.ws_windows.max == 0 {
            return out;
        }
        let clients = wm::latest_clients();
        let live: std::collections::HashSet<isize> = clients.iter().map(|c| c.window.0).collect();
        let mut by_ws: HashMap<u8, Vec<isize>> = HashMap::new();
        for c in clients.iter().filter(|c| c.special_workspace.is_none()) {
            let list = by_ws.entry(c.workspace_id).or_default();
            if list.len() < usize::from(self.ws_windows.max) {
                list.push(c.window.0);
            }
        }
        for (id, windows) in by_ws {
            out.insert(id, super::window_icons::icons_for(&windows, &live));
        }
        out
    }

    /// `steps` are the volume and brightness percent of one wheel notch.
    pub(crate) fn set_scroll(
        &mut self,
        scroll: termielle_wm::dotfiles::BarScroll,
        steps: (u8, u8),
    ) {
        self.steps = steps;
        self.scroll = scroll;
    }

    pub(crate) fn set_workspace_windows(&mut self, ws: termielle_wm::dotfiles::WorkspaceWindows) {
        self.ws_windows = ws;
    }

    pub(crate) fn set_locks(&mut self, caps: bool, num: bool) {
        self.locks = (caps, num);
    }

    pub(crate) fn set_privacy(&mut self, state: termielle_platform::privacy::PrivacyState) {
        self.privacy = state;
    }

    pub(crate) fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// The monitor this bar sits on; clicks focus it first, so workspace
    /// actions act on it.
    pub(crate) fn set_monitor(&mut self, monitor: Option<MonitorId>) {
        self.monitor = monitor;
    }

    fn focus_own_monitor(&self) {
        if let Some(id) = self.monitor {
            wm::dispatch(WmCommand::FocusMonitorId(id));
        }
    }

    pub(crate) fn new() -> windows::core::Result<Self> {
        let (hwnd, composed) = PanelWindow {
            class: BAR_CLASS,
            wndproc: Some(bar_wndproc),
            title: w!(""),
            ex_style: WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            shadow: false,
            mark_fallback: true,
        }
        .create()?;
        Ok(Self {
            hwnd,
            visible: false,
            appbar_registered: false,
            last_appbar: None,
            frame: FrameBuffer::default(),
            hits: Vec::new(),
            hovered: None,
            ws_heights: HashMap::new(),
            last_scale: 1.0,
            last_top: 0,
            last_key: None,
            scroll: termielle_wm::dotfiles::BarScroll::default(),
            steps: (10, 10),
            locks: (false, false),
            privacy: termielle_platform::privacy::PrivacyState::default(),
            ws_windows: termielle_wm::dotfiles::WorkspaceWindows::default(),
            monitor: None,
            composed,
            title: None,
            title_key: Default::default(),
        })
    }

    pub(crate) fn hide(&mut self) {
        self.hide_window();
        self.unregister_appbar();
    }

    /// Hides the bar but keeps its strip reserved, so the usable screen
    /// area, and with it every tiled window, stays put.
    fn hide_window(&mut self) {
        if let Some(panel) = self.composed.as_mut() {
            panel.hide_static();
        }
        if self.visible {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
        }
        self.last_key = None;
    }

    fn ensure_appbar(&mut self, monitor: RECT, width_px: u32) {
        if self.appbar_registered && self.last_appbar == Some((monitor, width_px)) {
            return;
        }
        self.unregister_appbar();
        crate::bar::appbar::register_left_strip(self.hwnd, monitor, width_px);
        self.appbar_registered = true;
        self.last_appbar = Some((monitor, width_px));
    }

    fn unregister_appbar(&mut self) {
        if !self.appbar_registered {
            return;
        }
        crate::bar::appbar::unregister_strip(self.hwnd);
        self.appbar_registered = false;
        self.last_appbar = None;
    }

    /// Processes a mouse event in device pixels; returns `true` if a repaint is needed.
    pub(crate) fn handle_input(&mut self, event: BarInputEvent) -> bool {
        let scale = self.last_scale.max(0.5);
        match event {
            BarInputEvent::Hover(dx, dy) => {
                let lx = (dx as f32 / scale).round() as i32;
                let ly = (dy as f32 / scale).round() as i32;
                let next = self
                    .hits
                    .iter()
                    .find(|z| z.contains(lx, ly))
                    .map(|z| z.target);
                if next != self.hovered {
                    self.hovered = next;
                    return true;
                }
                false
            }
            BarInputEvent::Leave => {
                if let Some(panel) = self.composed.as_mut() {
                    panel.squeeze_highlight(0.0);
                }
                self.hovered.take().is_some()
            }
            BarInputEvent::Press(dx, dy) => {
                let lx = (dx as f32 / scale).round() as i32;
                let ly = (dy as f32 / scale).round() as i32;
                if self.hits.iter().any(|z| z.contains(lx, ly))
                    && let Some(panel) = self.composed.as_mut()
                {
                    panel.squeeze_highlight(2.5 * scale);
                }
                false
            }
            BarInputEvent::Click(dx, dy) => {
                if let Some(panel) = self.composed.as_mut() {
                    panel.squeeze_highlight(0.0);
                }
                let lx = (dx as f32 / scale).round() as i32;
                let ly = (dy as f32 / scale).round() as i32;
                if let Some(hit) = self.hits.iter().find(|z| z.contains(lx, ly)).copied() {
                    if let Some(panel) = self.composed.as_mut() {
                        let col = self.last_key.as_ref().map_or([255, 255, 255, 90], |k| {
                            [
                                k.scheme.accent[0],
                                k.scheme.accent[1],
                                k.scheme.accent[2],
                                95,
                            ]
                        });
                        let rw = hit.w as f32 * scale;
                        let rh = hit.h as f32 * scale;
                        panel.bloom(
                            (hit.x as f32 * scale, hit.y as f32 * scale, rw, rh),
                            (rw.min(rh) * 0.5).min(14.0 * scale),
                            (dx as f32, dy as f32),
                            col,
                        );
                    }
                    self.focus_own_monitor();
                    dispatch_hit(hit.target, false, self.hit_screen_rect(hit, scale));
                }
                false
            }
            BarInputEvent::RightClick(dx, dy) => {
                let lx = (dx as f32 / scale).round() as i32;
                let ly = (dy as f32 / scale).round() as i32;
                if let Some(hit) = self.hits.iter().find(|z| z.contains(lx, ly)).copied() {
                    self.focus_own_monitor();
                    dispatch_hit(hit.target, true, self.hit_screen_rect(hit, scale));
                }
                false
            }
            BarInputEvent::Wheel(sx, sy, delta) => {
                // Wheel messages carry screen coordinates.
                let mut pt = windows::Win32::Foundation::POINT { x: sx, y: sy };
                unsafe {
                    let _ = windows::Win32::Graphics::Gdi::ScreenToClient(self.hwnd, &raw mut pt);
                }
                let (lx, ly) = (
                    (pt.x as f32 / scale).round() as i32,
                    (pt.y as f32 / scale).round() as i32,
                );
                let on_workspaces = self.hits.iter().any(|z| {
                    matches!(z.target, HitTarget::Workspace(_) | HitTarget::Special(_))
                        && z.contains(lx, ly)
                });
                let upper_half = pt.y < self.frame.height as i32 / 2;
                self.focus_own_monitor();
                match wheel_action(self.scroll, on_workspaces, upper_half, delta, self.steps) {
                    Some(WheelAction::Workspace(step)) => {
                        // With a special workspace shown, the wheel closes it first.
                        if let Some(name) = wm::latest_snapshot().active_special_workspace {
                            wm::dispatch(WmCommand::ToggleSpecialWorkspace(name));
                        } else {
                            wm::dispatch(WmCommand::SwitchWorkspaceRelative(step));
                        }
                    }
                    Some(WheelAction::Volume(step)) => {
                        if let Ok(v) = crate::bar::volume::try_query_volume() {
                            let _ = crate::bar::volume::set_volume(
                                (i16::from(v.level) + i16::from(step)).clamp(0, 100) as u8,
                            );
                        }
                    }
                    Some(WheelAction::Brightness(step)) => {
                        super::step_brightness(step);
                    }
                    None => {}
                }
                false
            }
        }
    }

    fn hit_screen_rect(&self, hit: HitZone, scale: f32) -> RECT {
        let mut wr = RECT::default();
        let _ = unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetWindowRect(self.hwnd, &raw mut wr)
        };
        let left = wr.left + (hit.x as f32 * scale).round() as i32;
        let top = wr.top + (hit.y as f32 * scale).round() as i32;
        RECT {
            left,
            top,
            right: left + (hit.w as f32 * scale).round() as i32,
            bottom: top + (hit.h as f32 * scale).round() as i32,
        }
    }

    /// Renders and presents the vertical bar; returns `true` while morphing animations
    /// are still settling so the caller knows whether to keep ticking at 60Hz.
    pub(super) fn render(&mut self, input: &BarInput) -> bool {
        if input.fullscreen_suppressed {
            // Giving the strip back would re-tile every window as a
            // fullscreen app starts and again as it ends.
            self.hide_window();
            return false;
        }
        self.last_scale = input.scale;
        self.last_top = input.monitor.top;
        let width_px = (input.width_dp as f32 * input.scale).round().max(32.0) as u32;
        let height_px = (input.monitor.bottom - input.monitor.top).max(1) as u32;
        let height_dp = (height_px as f32 / input.scale).round().max(120.0) as u32;

        if input.reserve_appbar {
            self.ensure_appbar(input.monitor, width_px);
        } else {
            self.unregister_appbar();
        }

        let ws_icons = self.workspace_icons();
        let animating = self.settle_workspace_heights(input, &ws_icons);

        let key = BarKey {
            monitor: (
                input.monitor.left,
                input.monitor.top,
                input.monitor.right,
                input.monitor.bottom,
            ),
            scale_bits: input.scale.to_bits(),
            width_px,
            snap: input.wm_snap.clone(),
            scheme: input.scheme,
            hovered: self.hovered,
            clock: input.clock,
            bar_clock: input.bar_clock,
            battery: input.battery(),
            title: input.title.to_owned(),
            tray: super::tray::generation(),
            icons: input.icons,
            link: input.link,
            locks: self.locks,
            privacy: self.privacy.clone(),
            window_icons: super::window_icons::generation(),
            backdrop: backdrop::generation(),
            fonts: dwrite::look_id(),
        };
        if !animating && self.visible && self.last_key.as_ref() == Some(&key) {
            return false;
        }
        self.last_key = Some(key);

        self.clear_frame(input, width_px);
        self.hits.clear();
        let pill_w = input.width_dp.saturating_sub(12).max(24);
        let cur_y = self.draw_logo(input, pill_w, 12);
        let (cur_y, active_pill) = self.draw_workspaces(input, pill_w, cur_y, &ws_icons);
        let cur_y = self.draw_layout_badge(input, pill_w, cur_y);

        // ---- Bottom Cluster (anchored up from bottom edge) -----------------
        let bot_y = height_dp as i32 - 12;
        let bot_y = self.draw_power(input, pill_w, bot_y);
        let bot_y = self.draw_status_icons(input, pill_w, bot_y);
        let bot_y = self.draw_clock(input, pill_w, bot_y);
        let bot_y = self.draw_tray(input, pill_w, bot_y);

        self.draw_title(input, pill_w, cur_y, bot_y);
        self.present(input, active_pill);
        animating
    }

    /// Advance workspace pill heights: when composed, jump straight to the
    /// target height so the GPU gliding highlight animates at native Hz with
    /// zero 60 Hz full-bar CPU repaints.
    fn settle_workspace_heights(&mut self, input: &BarInput, ws_icons: &WorkspaceIcons) -> bool {
        let mut animating = false;
        for (id, active, occupied) in workspace_slots(input.wm_snap) {
            let icon_count = ws_icons.get(&id).map_or(0, Vec::len);
            let target_h = ws_base_height(active, occupied) + (icon_count as f32 * WS_ICON_STEP_DP);
            let entry = self.ws_heights.entry(id).or_insert(target_h);
            if self.composed.is_some() {
                *entry = target_h;
            } else {
                let diff = target_h - *entry;
                if diff.abs() > 0.35 {
                    *entry += diff * 0.28;
                    animating = true;
                } else {
                    *entry = target_h;
                }
            }
        }
        animating
    }

    /// Prepare pixel buffer with Caelestia's opaque/translucent bar tint.
    fn clear_frame(&mut self, input: &BarInput, width_px: u32) {
        let height_px = (input.monitor.bottom - input.monitor.top).max(1) as u32;
        let total = (width_px as usize).saturating_mul(height_px as usize) * 4;
        self.frame.width = width_px;
        self.frame.height = height_px;
        self.frame.scale = input.scale;
        self.frame.pixels_pbgra.resize(total, 0);

        let bg = ui::tint(input.scheme, 236);
        let a_f = f32::from(bg[3]) / 255.0;
        let premul_bg = [
            (f32::from(bg[0]) * a_f).round() as u8,
            (f32::from(bg[1]) * a_f).round() as u8,
            (f32::from(bg[2]) * a_f).round() as u8,
            bg[3],
        ];
        for px in self.frame.pixels_pbgra.chunks_exact_mut(4) {
            px.copy_from_slice(&premul_bg);
        }
    }

    /// Caelestia Logo / Launcher button
    fn draw_logo(&mut self, input: &BarInput, pill_w: u32, mut cur_y: i32) -> i32 {
        let h = 34u32;
        let hovered = self.hovered == Some(HitTarget::Launcher);
        let fill = if hovered {
            input.scheme.selection
        } else {
            input.scheme.surface
        };
        let border = ui::CLEAR;
        draw_rounded_rect(&mut self.frame, PAD_X, cur_y, pill_w, h, 12, fill, border);
        ui::centred(
            &mut self.frame,
            "✦",
            (PAD_X, cur_y, pill_w, h),
            ui::ICON_ROW,
            true,
            input.scheme.accent,
        );
        self.hits.push(HitZone {
            target: HitTarget::Launcher,
            x: PAD_X,
            y: cur_y,
            w: pill_w,
            h,
        });
        cur_y += h as i32 + 12;
        cur_y
    }

    /// Morphing Vertical Workspace Rail
    fn draw_workspaces(
        &mut self,
        input: &BarInput,
        pill_w: u32,
        mut cur_y: i32,
        ws_icons: &WorkspaceIcons,
    ) -> (i32, Option<ActivePill>) {
        let mut active_pill: Option<ActivePill> = None;
        let slots = workspace_slots(input.wm_snap);
        let inner_pad = 4i32;
        let gap = 5i32;
        let mut slot_specs: Vec<(u8, i32, u32, bool, bool)> = Vec::with_capacity(slots.len());
        let mut y = cur_y + inner_pad;
        for (id, active, occupied) in &slots {
            let h = self.ws_heights.get(id).copied().unwrap_or(18.0).round() as u32;
            slot_specs.push((*id, y, h, *active, *occupied));
            y += h as i32 + gap;
        }
        let rail_h = (y - gap + inner_pad - cur_y).max(24) as u32;
        draw_rounded_rect(
            &mut self.frame,
            PAD_X,
            cur_y,
            pill_w,
            rail_h,
            pill_w / 2,
            input.scheme.surface,
            ui::CLEAR,
        );
        let inner_w = pill_w.saturating_sub(8).max(16);
        let inner_x = PAD_X + ((pill_w - inner_w) / 2) as i32;
        // A shown special workspace swaps the numbers for the list of
        // special workspaces, as Caelestia's rail does.
        let specials = if input.wm_snap.active_special_workspace.is_some() {
            special_list(input.wm_snap)
        } else {
            Vec::new()
        };
        let slot_specs = if specials.is_empty() {
            slot_specs
        } else {
            Vec::new()
        };
        for (i, name) in specials.iter().enumerate().take(usize::from(u8::MAX)) {
            let target = HitTarget::Special(i as u8);
            let sy = cur_y + inner_pad + i as i32 * 28;
            if sy + 24 > cur_y + rail_h as i32 {
                break;
            }
            let shown = input.wm_snap.active_special_workspace.as_ref() == Some(name);
            if shown {
                active_pill = Some((
                    inner_x as f32 * input.scale,
                    sy as f32 * input.scale,
                    inner_w as f32 * input.scale,
                    24.0 * input.scale,
                    (inner_w / 2).min(12) as f32 * input.scale,
                ));
            }
            let fill = if shown {
                input.scheme.accent
            } else if self.hovered == Some(target) {
                input.scheme.selection
            } else {
                input.scheme.raised
            };
            draw_rounded_rect(
                &mut self.frame,
                inner_x,
                sy,
                inner_w,
                24,
                (inner_w / 2).min(12),
                fill,
                [0; 4],
            );
            let letter: String = name
                .chars()
                .next()
                .map(|c| c.to_uppercase().collect())
                .unwrap_or_default();
            let color = if shown {
                input.scheme.on_accent
            } else {
                input.scheme.primary
            };
            ui::centred_in(
                &mut self.frame,
                Face::Workspaces,
                &letter,
                (inner_x, sy, inner_w, 24),
                ui::CAPTION,
                true,
                color,
            );
            self.hits.push(HitZone {
                target,
                x: PAD_X,
                y: sy,
                w: pill_w,
                h: 24,
            });
        }
        for (id, sy, sh, active, occupied) in slot_specs {
            if active {
                active_pill = Some((
                    inner_x as f32 * input.scale,
                    sy as f32 * input.scale,
                    inner_w as f32 * input.scale,
                    sh as f32 * input.scale,
                    (inner_w / 2).min(sh / 2) as f32 * input.scale,
                ));
            }
            let hovered = self.hovered == Some(HitTarget::Workspace(id));
            let fill = if active {
                input.scheme.accent
            } else if occupied {
                if hovered {
                    input.scheme.selection
                } else {
                    input.scheme.raised
                }
            } else if hovered {
                input.scheme.raised
            } else {
                [0; 4]
            };
            let text_col = if active {
                input.scheme.on_accent
            } else if occupied {
                input.scheme.primary
            } else {
                input.scheme.secondary
            };
            if fill[3] > 0 {
                draw_rounded_rect(
                    &mut self.frame,
                    inner_x,
                    sy,
                    inner_w,
                    sh,
                    (inner_w / 2).min(sh / 2),
                    fill,
                    [0; 4],
                );
            }
            let number_h = (ws_base_height(active, occupied) as u32).min(sh);
            ui::centred_in(
                &mut self.frame,
                Face::Workspaces,
                &id.to_string(),
                (inner_x, sy, inner_w, number_h),
                ui::CAPTION,
                active || occupied,
                text_col,
            );
            // App icons below the number, those that fit while the pill grows.
            let icon_x = inner_x + (inner_w as i32 - WS_ICON_DP as i32) / 2;
            let mut iy = sy + number_h as i32;
            for icon in ws_icons.get(&id).into_iter().flatten() {
                if iy + WS_ICON_DP as i32 > sy + sh as i32 {
                    break;
                }
                crate::animation::notch::blit_scaled(
                    &mut self.frame,
                    icon,
                    icon_x,
                    iy,
                    WS_ICON_DP,
                    WS_ICON_DP,
                );
                iy += WS_ICON_STEP_DP as i32;
            }
            self.hits.push(HitZone {
                target: HitTarget::Workspace(id),
                x: PAD_X,
                y: sy,
                w: pill_w,
                h: sh,
            });
        }
        cur_y += rail_h as i32 + 10;
        (cur_y, active_pill)
    }

    /// Hyprland Layout Mode Badge
    fn draw_layout_badge(&mut self, input: &BarInput, pill_w: u32, mut cur_y: i32) -> i32 {
        if input.wm_snap.enabled {
            let h = 26u32;
            let badge = if input.wm_snap.focused_floating {
                "FLT"
            } else {
                input.wm_snap.active_layout.badge()
            };
            let hovered = self.hovered == Some(HitTarget::Layout);
            draw_rounded_rect(
                &mut self.frame,
                PAD_X,
                cur_y,
                pill_w,
                h,
                10,
                if hovered {
                    input.scheme.accent
                } else {
                    input.scheme.selection
                },
                ui::CLEAR,
            );
            ui::centred(
                &mut self.frame,
                badge,
                (PAD_X, cur_y, pill_w, h),
                ui::CAPTION,
                true,
                if hovered {
                    input.scheme.on_accent
                } else {
                    input.scheme.accent
                },
            );
            self.hits.push(HitZone {
                target: HitTarget::Layout,
                x: PAD_X,
                y: cur_y,
                w: pill_w,
                h,
            });
            cur_y += h as i32 + 10;
        }
        cur_y
    }

    /// Power / Lock button
    fn draw_power(&mut self, input: &BarInput, pill_w: u32, mut bot_y: i32) -> i32 {
        let h = 32u32;
        bot_y -= h as i32;
        let hovered = self.hovered == Some(HitTarget::Power);
        draw_rounded_rect(
            &mut self.frame,
            PAD_X,
            bot_y,
            pill_w,
            h,
            12,
            if hovered {
                input.scheme.selection
            } else {
                input.scheme.surface
            },
            ui::CLEAR,
        );
        ui::centred(
            &mut self.frame,
            icon::POWER,
            (PAD_X, bot_y, pill_w, h),
            ui::ICON,
            false,
            input.scheme.danger,
        );
        self.hits.push(HitZone {
            target: HitTarget::Power,
            x: PAD_X,
            y: bot_y,
            w: pill_w,
            h,
        });
        bot_y -= 10;
        bot_y
    }

    /// Status icons (privacy dot, lock keys, sound, network, battery)
    fn draw_status_icons(&mut self, input: &BarInput, pill_w: u32, mut bot_y: i32) -> i32 {
        let (caps, num) = self.locks;
        let has_mic = !self.privacy.microphone.is_empty();
        let has_cam = !self.privacy.camera.is_empty();
        let (battery, low) = input.battery().unwrap_or_default();
        let rows: Vec<(Option<HitTarget>, &str, [u8; 4])> = [
            (
                has_mic || has_cam,
                Some(HitTarget::Privacy),
                "\u{25CF}",
                if has_mic {
                    [20, 140, 255, 255]
                } else {
                    [95, 210, 65, 255]
                },
            ),
            (
                input.icons.lock_status && caps,
                None,
                "\u{21EA}",
                input.scheme.primary,
            ),
            (
                input.icons.lock_status && num,
                None,
                "\u{2460}",
                input.scheme.primary,
            ),
            (
                input.icons.audio,
                Some(HitTarget::Sound),
                icon::VOLUME,
                input.scheme.primary,
            ),
            (
                input.icons.network,
                Some(HitTarget::Network),
                link_icon(input.link),
                input.scheme.primary,
            ),
            (
                !battery.is_empty(),
                Some(HitTarget::System),
                battery,
                if low {
                    input.scheme.danger
                } else {
                    input.scheme.primary
                },
            ),
        ]
        .into_iter()
        .filter_map(|(on, target, glyph, ink)| on.then_some((target, glyph, ink)))
        .collect();
        if !rows.is_empty() {
            let row_h = 24i32;
            let h = (rows.len() as i32 * row_h + 8) as u32;
            bot_y -= h as i32;
            draw_rounded_rect(
                &mut self.frame,
                PAD_X,
                bot_y,
                pill_w,
                h,
                12,
                input.scheme.surface,
                ui::CLEAR,
            );
            for (i, (target, glyph, ink)) in rows.into_iter().enumerate() {
                let y = bot_y + 4 + i as i32 * row_h;
                if target.is_some() && self.hovered == target {
                    draw_rounded_rect(
                        &mut self.frame,
                        PAD_X + 3,
                        y,
                        pill_w - 6,
                        row_h as u32,
                        9,
                        input.scheme.selection,
                        ui::CLEAR,
                    );
                }
                ui::centred(
                    &mut self.frame,
                    glyph,
                    (PAD_X, y, pill_w, row_h as u32),
                    ui::ICON,
                    false,
                    ink,
                );
                if let Some(target) = target {
                    self.hits.push(HitZone {
                        target,
                        x: PAD_X,
                        y,
                        w: pill_w,
                        h: row_h as u32,
                    });
                }
            }
            bot_y -= 10;
        }
        bot_y
    }

    /// System tray, one icon per row, as in Caelestia's bar.
    fn draw_tray(&mut self, input: &BarInput, pill_w: u32, mut bot_y: i32) -> i32 {
        let row_h = 24i32;
        let icon_dp = 18u32;
        let mut shown: Vec<(usize, i32)> = Vec::new();
        let mut count = 0usize;
        super::tray::for_each_visible(|_, _, _| count += 1);
        let rows = count.min(MAX_TRAY_ROWS);
        if rows > 0 {
            let h = (rows as i32 * row_h + 8) as u32;
            bot_y -= h as i32;
            draw_rounded_rect(
                &mut self.frame,
                PAD_X,
                bot_y,
                pill_w,
                h,
                12,
                input.scheme.surface,
                ui::CLEAR,
            );
            let frame = &mut self.frame;
            let hovered = self.hovered;
            let icon_x = PAD_X + (pill_w as i32 - icon_dp as i32) / 2;
            super::tray::for_each_visible(|index, image, _tip| {
                if shown.len() >= rows {
                    return;
                }
                let y = bot_y + 4 + shown.len() as i32 * row_h;
                if hovered == Some(HitTarget::Tray(index as u16)) {
                    draw_rounded_rect(
                        frame,
                        PAD_X + 3,
                        y,
                        pill_w - 6,
                        row_h as u32,
                        9,
                        input.scheme.selection,
                        ui::CLEAR,
                    );
                }
                let top = y + (row_h - icon_dp as i32) / 2;
                crate::animation::notch::blit_scaled(frame, image, icon_x, top, icon_dp, icon_dp);
                shown.push((index, y));
            });
            for (index, y) in shown {
                self.hits.push(HitZone {
                    target: HitTarget::Tray(index as u16),
                    x: PAD_X,
                    y,
                    w: pill_w,
                    h: row_h as u32,
                });
            }
            bot_y -= 10;
        }
        bot_y
    }

    /// The clock of Caelestia's bar: a calendar icon, the date when asked for,
    /// then the hour over the minutes (and am or pm), all in one colour. It has no box
    /// unless `bar.clock.background` asks for one.
    fn draw_clock(&mut self, input: &BarInput, pill_w: u32, mut bot_y: i32) -> i32 {
        const PAD: i32 = 4;
        const LINE: i32 = 18;
        const ICON_ROW: i32 = 22;
        const DATE: i32 = 2 * LINE + 5;
        let look = input.bar_clock;
        let half = super::services::half_of_day(input.clock.hour);
        let time_h = if half.is_some() { 3 * LINE } else { 2 * LINE };
        let h = 2 * PAD
            + time_h
            + if look.show_icon { ICON_ROW } else { 0 }
            + if look.show_date { DATE } else { 0 };
        bot_y -= h;
        let hovered = self.hovered == Some(HitTarget::Clock);
        if hovered || look.background {
            let color = if hovered {
                input.scheme.raised
            } else {
                input.scheme.surface
            };
            ui::fill(&mut self.frame, (PAD_X, bot_y, pill_w, h as u32), 12, color);
        }
        let ink = input.scheme.accent_secondary;
        let mut y = bot_y + PAD;
        let mut line = |frame: &mut FrameBuffer, text: &str, size: i32, step: i32| {
            ui::centred_in(
                frame,
                Face::Clock,
                text,
                (PAD_X, y, pill_w, LINE as u32),
                size,
                false,
                ink,
            );
            y += step;
        };
        let frame = &mut self.frame;
        if look.show_icon {
            line(frame, icon::CALENDAR, ui::ICON, ICON_ROW);
        }
        if look.show_date {
            line(
                frame,
                super::dashboard::weekday_short(input.clock.weekday),
                ui::CAPTION,
                LINE,
            );
            line(frame, &input.clock.day.to_string(), ui::TITLE, DATE - LINE);
        }
        let hour = super::services::shown_hour(input.clock.hour);
        line(frame, &format!("{hour:02}"), ui::TITLE, LINE);
        line(
            frame,
            &format!("{:02}", input.clock.minute),
            ui::TITLE,
            LINE,
        );
        if let Some(half) = half {
            line(frame, half, ui::CAPTION, LINE);
        }
        if look.show_date {
            let rule_y = bot_y + h - PAD - time_h - 3;
            let rule = (PAD_X + 6, rule_y, pill_w - 12, 1);
            ui::fill(frame, rule, 0, input.scheme.border);
        }
        self.hits.push(HitZone {
            target: HitTarget::Clock,
            x: PAD_X,
            y: bot_y,
            w: pill_w,
            h: h as u32,
        });
        bot_y - 10
    }

    /// Active window title, read top to bottom in the space between the
    /// top and bottom clusters, as in Caelestia's bar.
    fn draw_title(&mut self, input: &BarInput, pill_w: u32, cur_y: i32, bot_y: i32) {
        self.title = None;
        let icon_h = 22i32;
        let len_dp = bot_y - 10 - (cur_y + icon_h + 4);
        if len_dp >= 40 {
            if self.hovered == Some(HitTarget::Title) {
                let h = (icon_h + 4 + len_dp) as u32;
                draw_rounded_rect(
                    &mut self.frame,
                    PAD_X,
                    cur_y,
                    pill_w,
                    h,
                    12,
                    input.scheme.raised,
                    ui::CLEAR,
                );
            }
            ui::centred(
                &mut self.frame,
                icon::WINDOW,
                (PAD_X, cur_y, pill_w, icon_h as u32),
                ui::ICON,
                false,
                input.scheme.primary,
            );
            let text = if input.title.is_empty() {
                "Desktop"
            } else {
                input.title
            };
            let x = PAD_X + (pill_w as i32 - TITLE_LINE_DP as i32) / 2;
            let y = cur_y + icon_h + 4;
            let strip = vertical_title(text, len_dp as u32, input.scale, input.scheme.primary);
            let pos = (
                (x as f32 * input.scale).round() as i32,
                (y as f32 * input.scale).round() as i32,
            );
            if self.composed.is_some() {
                if title_fades(&self.title_key.0, text) {
                    self.title_key.1 += 1;
                }
                if self.title_key.0 != text {
                    self.title_key.0 = text.to_owned();
                }
                self.title = Some(TextStrip {
                    slot: "title",
                    key: self.title_key.1,
                    pos,
                    strip,
                });
            } else {
                blit_over(&mut self.frame, &strip, pos);
            }
            self.hits.push(HitZone {
                target: HitTarget::Title,
                x: PAD_X,
                y: cur_y,
                w: pill_w,
                h: (icon_h + 4 + len_dp) as u32,
            });
        }
    }

    fn present(&mut self, input: &BarInput, active_pill: Option<ActivePill>) {
        let origin = (input.monitor.left, input.monitor.top);
        backdrop::under_wallpaper(&mut self.frame, origin, input.monitor);
        if let Some(panel) = self.composed.as_mut() {
            crate::runtime::log_draw_result(panel.upload_with_backdrop(
                self.hwnd,
                &self.frame,
                origin,
                0.0,
                false,
                false,
            ));
            crate::runtime::log_draw_result(panel.set_texts(self.title.as_slice(), None));
            let [b, g, r, _] = input.scheme.accent;
            let (rect, radius) = match active_pill {
                Some((x, y, w, h, rad)) => (Some((x, y, w, h)), rad),
                None => (None, 0.0),
            };
            panel.set_highlight(
                rect,
                radius,
                [b, g, r, 40],
                [b, g, r, 210],
                (1.5 * input.scale).max(1.0),
            );
            self.visible = true;
            return;
        }
        let _ = present_layered(self.hwnd, &self.frame, origin, 255);
        if !self.visible {
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            self.visible = true;
        }
    }
}

impl Drop for VerticalBar {
    fn drop(&mut self) {
        self.unregister_appbar();
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

impl VerticalBar {
    /// The pop-out the hovered bar item opens, and that item's vertical
    /// centre on screen in device pixels.
    pub(crate) fn popout_anchor(&self) -> Option<(PopoutKind, i32)> {
        let kind = match self.hovered? {
            HitTarget::Sound => PopoutKind::Sound,
            HitTarget::Network => PopoutKind::Network,
            HitTarget::System => PopoutKind::Battery,
            _ => return None,
        };
        let zone = self.hits.iter().find(|z| Some(z.target) == self.hovered)?;
        let centre_dp = zone.y as f32 + zone.h as f32 / 2.0;
        Some((
            kind,
            self.last_top + (centre_dp * self.last_scale).round() as i32,
        ))
    }

    /// Tooltip text and vertical centre (device pixels) for hovered bar items
    /// that do not open a full popout card.
    pub(crate) fn tooltip_anchor(
        &self,
        wm_snap: &WmSnapshot,
        clock_date: &str,
    ) -> Option<(String, i32)> {
        let hovered = self.hovered?;
        let text = match hovered {
            HitTarget::Launcher => "Launcher (Super)".to_owned(),
            HitTarget::Workspace(id) => {
                let count = wm_snap
                    .workspaces
                    .iter()
                    .find(|w| w.id == id)
                    .map_or(0, |w| w.window_count);
                if count == 0 {
                    format!("Workspace {id}")
                } else if count == 1 {
                    format!("Workspace {id} · 1 window")
                } else {
                    format!("Workspace {id} · {count} windows")
                }
            }
            HitTarget::Layout => format!("Layout: {}", wm_snap.active_layout.badge()),
            HitTarget::Clock if !clock_date.is_empty() => clock_date.to_owned(),
            HitTarget::Power => "Session / Power".to_owned(),
            HitTarget::Tray(idx) => super::tray::tip_for(usize::from(idx))?,
            HitTarget::Privacy => {
                let mut parts = Vec::new();
                if !self.privacy.microphone.is_empty() {
                    parts.push(format!("Mic: {}", self.privacy.microphone.join(", ")));
                }
                if !self.privacy.camera.is_empty() {
                    parts.push(format!("Cam: {}", self.privacy.camera.join(", ")));
                }
                if parts.is_empty() {
                    return None;
                }
                parts.join(" · ")
            }
            _ => return None,
        };
        let zone = self.hits.iter().find(|z| z.target == hovered)?;
        let centre_dp = zone.y as f32 + zone.h as f32 / 2.0;
        Some((
            text,
            self.last_top + (centre_dp * self.last_scale).round() as i32,
        ))
    }
}

/// Height of the title's text line, which runs down the bar.
const TITLE_LINE_DP: u32 = 18;
/// Most tray icons the bar shows; the rest stay reachable through Explorer.
const MAX_TRAY_ROWS: usize = 8;

/// Whether the title changed enough to fade. As in Caelestia, up to two edited
/// characters just replace it: a counter or a spinner would never stop fading.
fn title_fades(old: &str, new: &str) -> bool {
    let new: Vec<char> = new.chars().collect();
    // Levenshtein distance, one row at a time.
    let mut row: Vec<usize> = (0..=new.len()).collect();
    for (i, a) in old.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, b) in new.iter().enumerate() {
            let swap = diagonal + usize::from(a != *b);
            diagonal = row[j + 1];
            row[j + 1] = swap.min(diagonal + 1).min(row[j] + 1);
        }
    }
    row[new.len()] > 2
}

/// `text` reading top to bottom, `len_dp` long, cut with an ellipsis when it
/// does not fit.
fn vertical_title(text: &str, len_dp: u32, scale: f32, color: [u8; 4]) -> FrameBuffer {
    let mut line = FrameBuffer::default();
    line.resize_cleared(
        (len_dp as f32 * scale).round() as u32,
        (TITLE_LINE_DP as f32 * scale).round() as u32,
        scale,
    );
    ui::text(
        &mut line,
        text,
        (0, 0, len_dp, TITLE_LINE_DP),
        ui::CAPTION,
        false,
        color,
    );
    // A quarter turn clockwise.
    let (w, h) = (line.width as usize, line.height as usize);
    let mut turned = FrameBuffer::default();
    turned.resize_cleared(line.height, line.width, scale);
    for y in 0..h {
        for x in 0..w {
            let (s, d) = ((y * w + x) * 4, (x * h + h - 1 - y) * 4);
            turned.pixels_pbgra[d..d + 4].copy_from_slice(&line.pixels_pbgra[s..s + 4]);
        }
    }
    turned
}

/// Draws `src` over `dst`, its top-left corner at device pixel (`x`, `y`). Both
/// hold premultiplied pixels.
fn blit_over(dst: &mut FrameBuffer, src: &FrameBuffer, (x, y): (i32, i32)) {
    let (dw, dh) = (dst.width as i32, dst.height as i32);
    for (i, s) in src.pixels_pbgra.chunks_exact(4).enumerate() {
        let (sx, sy) = (i as i32 % src.width as i32, i as i32 / src.width as i32);
        let (dx, dy) = (x + sx, y + sy);
        if s[3] == 0 || dx < 0 || dx >= dw || dy < 0 || dy >= dh {
            continue;
        }
        let a = u32::from(s[3]);
        let d = ((dy * dw + dx) * 4) as usize;
        for (under, over) in dst.pixels_pbgra[d..d + 4].iter_mut().zip(s) {
            let kept = u32::from(*under) * (255 - a) / 255;
            *under = (u32::from(*over) + kept).min(255) as u8;
        }
    }
}

fn dispatch_hit(target: HitTarget, right_click: bool, place: RECT) {
    match target {
        HitTarget::Launcher => {
            wm::dispatch(WmCommand::ToggleLauncher);
        }
        HitTarget::Workspace(id) => {
            // Clicking the workspace already shown toggles the scratchpad.
            if wm::latest_snapshot().active_workspace == id {
                wm::dispatch(WmCommand::ToggleSpecialWorkspace("special".to_owned()));
            } else {
                wm::dispatch(WmCommand::SwitchWorkspace(id));
            }
        }
        HitTarget::Special(index) => {
            if let Some(name) = special_list(&wm::latest_snapshot()).get(usize::from(index)) {
                wm::dispatch(WmCommand::ToggleSpecialWorkspace(name.clone()));
            }
        }
        HitTarget::Layout => {
            if right_click {
                wm::dispatch(WmCommand::ToggleFloat);
            } else {
                wm::dispatch(WmCommand::CycleLayout);
            }
        }
        HitTarget::Clock => {
            if right_click {
                let _ = super::toggle_quick_settings();
            } else {
                let _ = super::toggle_dashboard();
            }
        }
        HitTarget::Sound => {
            if right_click {
                crate::bar::shell::activate(crate::bar::shell::ShellAction::Sound);
            } else {
                let _ = crate::bar::volume::toggle_mute();
            }
        }
        HitTarget::Network => {
            crate::bar::shell::activate(crate::bar::shell::ShellAction::Network);
        }
        HitTarget::Privacy => {
            let _ = std::process::Command::new("explorer.exe")
                .arg("ms-settings:privacy-microphone")
                .spawn();
        }
        HitTarget::Title => {
            let _ = super::toggle_window_info();
        }
        HitTarget::System => {
            if right_click {
                let _ = std::process::Command::new("taskmgr.exe").spawn();
            } else {
                let _ = super::toggle_quick_settings();
            }
        }
        HitTarget::Power => {
            if right_click {
                wm::dispatch(WmCommand::Retile);
            } else {
                let _ = super::toggle_session();
            }
        }
        HitTarget::Tray(index) => super::tray::activate(usize::from(index), right_click, place),
    }
}

#[cfg(test)]
mod special_tests {
    use super::special_list;
    use termielle_wm::snapshot::WmSnapshot;

    #[test]
    fn special_list_adds_the_shown_empty_scratchpad() {
        let mut snap = WmSnapshot {
            special_workspaces: vec!["music".into()],
            ..WmSnapshot::default()
        };
        assert_eq!(special_list(&snap), vec!["music".to_string()]);
        snap.active_special_workspace = Some("special".into());
        assert_eq!(
            special_list(&snap),
            vec!["music".to_string(), "special".to_string()]
        );
        snap.active_special_workspace = Some("music".into());
        assert_eq!(special_list(&snap), vec!["music".to_string()]);
    }
}

#[cfg(test)]
mod wheel_tests {
    use super::{WheelAction, wheel_action};
    use termielle_wm::dotfiles::BarScroll;

    #[test]
    fn wheel_switches_workspaces_then_volume_above_and_brightness_below() {
        let all = BarScroll::default();
        assert_eq!(
            wheel_action(all, true, true, 120, (5, 10)),
            Some(WheelAction::Workspace(-1))
        );
        assert_eq!(
            wheel_action(all, true, false, -120, (5, 10)),
            Some(WheelAction::Workspace(1))
        );
        assert_eq!(
            wheel_action(all, false, true, 120, (5, 10)),
            Some(WheelAction::Volume(5))
        );
        assert_eq!(
            wheel_action(all, false, false, -120, (5, 10)),
            Some(WheelAction::Brightness(-10))
        );
        let none = BarScroll {
            workspaces: false,
            volume: false,
            brightness: false,
        };
        assert_eq!(wheel_action(none, true, true, 120, (5, 10)), None);
        assert_eq!(wheel_action(all, false, true, 0, (5, 10)), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_counter_in_the_title_does_not_fade() {
        assert!(!title_fades("Inbox (9)", "Inbox (10)"));
        assert!(!title_fades("Notes", "Notes"));
        assert!(title_fades("Notes", "Inbox (10)"));
        assert!(title_fades("", "Notes"));
    }

    fn ink_bounds(frame: &FrameBuffer) -> Option<(u32, u32, u32, u32)> {
        let mut b: Option<(u32, u32, u32, u32)> = None;
        for y in 0..frame.height {
            for x in 0..frame.width {
                if frame.pixels_pbgra[((y * frame.width + x) * 4 + 3) as usize] > 0 {
                    let (x0, y0, x1, y1) = b.unwrap_or((x, y, x, y));
                    b = Some((x0.min(x), y0.min(y), x1.max(x), y1.max(y)));
                }
            }
        }
        b
    }

    #[test]
    fn hovered_status_items_pick_their_popout() {
        let mut bar = VerticalBar::new().expect("bar window");
        bar.last_scale = 1.5;
        bar.last_top = 100;
        bar.hits = vec![
            HitZone {
                target: HitTarget::Sound,
                x: 6,
                y: 600,
                w: 36,
                h: 24,
            },
            HitZone {
                target: HitTarget::Network,
                x: 6,
                y: 624,
                w: 36,
                h: 24,
            },
            HitZone {
                target: HitTarget::System,
                x: 6,
                y: 500,
                w: 36,
                h: 54,
            },
            HitZone {
                target: HitTarget::Clock,
                x: 6,
                y: 700,
                w: 36,
                h: 46,
            },
        ];
        let cases = [
            (Some(HitTarget::Sound), Some((PopoutKind::Sound, 100 + 918))),
            (
                Some(HitTarget::Network),
                Some((PopoutKind::Network, 100 + 954)),
            ),
            (
                Some(HitTarget::System),
                Some((PopoutKind::Battery, 100 + 791)),
            ),
            (Some(HitTarget::Clock), None),
            (None, None),
        ];
        for (hovered, want) in cases {
            bar.hovered = hovered;
            assert_eq!(bar.popout_anchor(), want, "hovered {hovered:?}");
        }
    }

    #[test]
    fn title_runs_down_and_stays_in_its_slot() {
        for title in ["Visual Studio Code", &"very long window title ".repeat(30)] {
            let mut frame = FrameBuffer::default();
            frame.resize_cleared(48, 400, 1.0);
            let strip = vertical_title(title, 200, 1.0, [255, 255, 255, 255]);
            blit_over(&mut frame, &strip, (15, 40));
            let (x0, y0, x1, y1) = ink_bounds(&frame).expect("title drew nothing");
            assert!(x0 >= 15 && x1 < 15 + TITLE_LINE_DP, "x {x0}..{x1}");
            assert!(y0 >= 40 && y1 < 240, "y {y0}..{y1}");
            assert!(
                y1 - y0 > 2 * (x1 - x0),
                "text should run down: {x0},{y0}..{x1},{y1}"
            );
        }
        // Clockwise: a short title starts at the top of its slot.
        let short = vertical_title("Hi", 200, 1.0, [255; 4]);
        assert!(ink_bounds(&short).expect("title drew nothing").3 < 100);
    }
}
