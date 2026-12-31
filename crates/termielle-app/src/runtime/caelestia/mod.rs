//! Unified Caelestia Shell runtime: coordinates the continuous concave outer
//! rounded screen frame, 1:1 left vertical bar, fullscreen auto-hide, WM
//! snapshot wakeups, and live dotfile hot-reloading.

pub(crate) mod agents;
use termielle_motion as anim;
pub(crate) mod backdrop;
mod bar;
use termielle_platform::{brightness, bubble, link, vpn, wifi};
mod character;
mod cpu;
use termielle_compose as compose;
mod dashboard;
mod desktop_clock;
mod drawer;
mod edges;
mod frame;
mod input;
mod island;
mod launcher;
mod live;
mod lyrics;
mod notifications;
mod now_playing;
mod osd;
mod overview;
mod panel_window;
mod popout;
mod preview;
#[cfg(test)]
mod previews;
mod quick_settings;
mod services;
mod session;
mod settings;
mod sidebar;
mod space;
mod standalone;
pub(crate) mod theming;
mod tooltip;
mod tray;
mod ui;
mod visualiser;
pub(crate) mod watcher;
mod weather;
mod window_icons;
mod window_info;

pub(crate) use notifications::{clear_notifications, push_notification};
pub(crate) use standalone::run_standalone_shell;

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use bar::{MSG_BAR_INPUT, VerticalBar, drain_bar_events};
use dashboard::{DashboardDrawer, MSG_DASH_INPUT, drain_dash_events};
use frame::OuterFrame;
use island::{Island, IslandAction, MSG_ISLAND_INPUT};
use launcher::{CaelestiaLauncher, MSG_LAUNCHER_INPUT, drain_launcher_events};
use notifications::{MSG_NOTIF_INPUT, NotificationStack, drain_notif_events};
use osd::VolumeOsd;
use overview::{MSG_OVERVIEW_INPUT, WorkspaceOverview, drain_overview_events};
use popout::{MSG_POPOUT_DATA, MSG_POPOUT_INPUT, Popout, drain_popout_events};
use quick_settings::{MSG_QS_INPUT, QuickSettingsDrawer, drain_qs_events};
use services::{Changes, Services};
use session::{MSG_SESSION_INPUT, SessionDrawer, drain_session_events};
use settings::{MSG_SETTINGS_INPUT, SettingsDrawer, drain_settings_events};
use sidebar::{MSG_SIDEBAR_INPUT, SidebarDrawer, drain_sidebar_events};
use termielle_core::{IslandConfig, WmConfig, load_config, save_config_atomic};
use termielle_platform::clipboard::ClipboardHistory;
use termielle_platform::picker::{ColorPicker, PickerEvent, format_hex};
use termielle_platform::privacy::{PrivacyMonitor, PrivacyState};
use termielle_wm::snapshot::{MonitorId, MonitorSnapshot, WmSnapshot};
use tooltip::Tooltip;
use watcher::DotfileWatcher;
use window_info::{MSG_WININFO_INPUT, WindowInfoDrawer, drain_window_info_events};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_OBJECT_SHOW, EVENT_SYSTEM_FOREGROUND, EnumWindows, GA_ROOT,
    GWL_EXSTYLE, GetAncestor, GetClassNameW, GetCursorPos, GetForegroundWindow, GetLastActivePopup,
    GetMessageW, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsWindow,
    IsWindowVisible, KillTimer, MSG, OBJID_WINDOW, PostThreadMessageW, SetTimer, TranslateMessage,
    WINDOW_EX_STYLE, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_TIMER,
    WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
};

use crate::animation::dwrite;
use crate::bar::volume::{VolumeNotify, VolumeSnapshot, VolumeWatcher, watch_mic, watch_volume};
use crate::live_wallpaper::Screen;
use crate::runtime::dotfiles;
use crate::runtime::wm::{self, WmCommand};
use crate::runtime::worker::{MessageThread, Worker};

const MSG_SHELL_CMD: u32 = WM_APP + 40;
const MSG_WM_UPDATED: u32 = WM_APP + 41;
/// Posted from an audio thread when the volume or default output device changes.
const MSG_VOLUME_CHANGED: u32 = WM_APP + 48;
/// The default microphone's level, mute or device changed.
const MSG_MIC_CHANGED: u32 = WM_APP + 61;
/// Posted by the foreground hook when another app window takes focus.
const MSG_FOREGROUND: u32 = WM_APP + 49;
/// New Windows notifications are waiting in `Shell::toasts`.
const MSG_TOASTS: u32 = WM_APP + 60;
/// Explorer's small flyout (`XamlExplorerHostIslandWindow`) appeared.
const MSG_BUBBLE_SHOWN: u32 = WM_APP + 64;
/// A new top-level window appeared during a launcher app/file handoff.
const MSG_LAUNCH_WINDOW: u32 = WM_APP + 65;
/// A watched dotfile directory signaled a change via `FindFirstChangeNotificationW`.
const MSG_DOTFILES_CHANGED: u32 = WM_APP + 66;
/// Privacy monitor (mic/camera) reported a change.
const MSG_PRIVACY_CHANGED: u32 = WM_APP + 68;
/// Color picker reported a hover/pick/cancel event.
const MSG_PICKER_EVENT: u32 = WM_APP + 69;
/// Explorer showed a taskbar window while it is supposed to be hidden.
const MSG_TASKBAR_SHOWN: u32 = WM_APP + 70;
/// The bar's network link changed.
const MSG_LINK_CHANGED: u32 = WM_APP + 76;
/// Follow-up delay to re-assert `ABS_AUTOHIDE` after Explorer flashes a taskbar.
const TASKBAR_COVER_MS: u32 = 300;
/// Delay before showing a hover tooltip beside a bar item.
const TOOLTIP_DELAY_MS: u32 = 220;
/// Audio meter sample period while media plays on the Dynamic Island.
const GLOW_TICK_MS: u32 = 120;
/// How long after launching from the launcher we wait to hand focus to the new window.
const LAUNCH_HANDOFF_MS: u32 = 2_500;
/// Lets `on_object_show` skip window inspection whenever no launch is pending.
static LAUNCH_HANDOFF_ACTIVE: AtomicBool = AtomicBool::new(false);
// The timers below have no window, so Windows ignores the id asked for and
// returns its own: the loop matches ticks against the returned ids.

/// 1 s: clock, telemetry, fullscreen check, notification expiry. Every
/// surface skips its redraw when nothing it shows changed.
const TIMER_SLOW_MS: u32 = 1_000;
/// Dotfile folders are checked every this many slow ticks.
const DOTFILE_CHECK_TICKS: u32 = 3;

/// Path and modified time of a wallpaper image.
type WallpaperStamp = (std::path::PathBuf, Option<std::time::SystemTime>);
/// Only running while something animates.
const TIMER_ANIM_MS: u32 = 16;
/// A bar pop-out closes this long after the pointer leaves it and its item,
/// so the pointer can cross the gap between them.
const POPOUT_HIDE_MS: u32 = 300;
/// How often a panel opened by hover checks whether the pointer left it.
const HOVER_CHECK_MS: u32 = 100;
/// Height of the top-right strip that opens the sidebar (Caelestia's
/// `sidebar.minHoverThreshold`).
const SIDEBAR_HOVER_DP: f32 = 200.0;
/// How far outside a hover-opened panel the pointer may stray.
const HOVER_SLACK_DP: f32 = 16.0;

#[derive(Clone, Debug, PartialEq)]
struct ShellParams {
    bar_width: u32,
    outer_frame: bool,
    frame_thickness: u32,
    frame_rounding: u32,
    transparency: termielle_wm::dotfiles::Transparency,
    fonts: Option<termielle_wm::fonts::Fonts>,
    space_scale: termielle_wm::dotfiles::SpaceScale,
    show_over_fullscreen: bool,
    reserve_space: bool,
    watch_dotfiles: bool,
    dotfiles: termielle_core::DotfilesConfig,
    scheme_name: Option<String>,
    auto_light_dark: bool,
    desktop_clock: termielle_wm::dotfiles::DesktopClock,
    visualiser: termielle_wm::dotfiles::Visualiser,
    status_icons: bar::StatusIcons,
    bar_clock: termielle_wm::dotfiles::BarClock,
    hover_panels: termielle_wm::dotfiles::HoverPanels,
    minimal_animations: bool,
    motion_scale: f32,
    bar_scroll: termielle_wm::dotfiles::BarScroll,
    status_toasts: termielle_wm::dotfiles::StatusToasts,
    details: termielle_wm::dotfiles::ShellDetails,
    osd_microphone: bool,
    workspace_windows: termielle_wm::dotfiles::WorkspaceWindows,
    launcher_actions: Vec<termielle_wm::dotfiles::LauncherActionDef>,
    launcher_folders: crate::launcher::files::FolderSettings,
    launcher_size: termielle_wm::dotfiles::LauncherSize,
    forward_toasts: bool,
    dynamic_island: bool,
    claim_tray: bool,
}

impl ShellParams {
    fn from_config(cfg: &IslandConfig) -> Self {
        Self {
            bar_width: cfg.wm.bar_width,
            outer_frame: cfg.wm.outer_frame,
            frame_thickness: cfg.wm.frame_thickness,
            frame_rounding: wm::border::frame_radius_dp(
                cfg.wm.frame_rounding,
                cfg.wm.border_radius,
            ),
            transparency: cfg.wm.transparency,
            fonts: cfg.wm.fonts.clone(),
            space_scale: cfg.wm.space_scale,
            show_over_fullscreen: cfg.wm.show_over_fullscreen,
            reserve_space: cfg.bar.reserve_space,
            watch_dotfiles: cfg.wm.watch_dotfiles && cfg.wm.dotfiles.enabled,
            dotfiles: cfg.wm.dotfiles.clone(),
            scheme_name: cfg.wm.scheme.clone(),
            auto_light_dark: cfg.wm.auto_light_dark,
            desktop_clock: cfg.wm.desktop_clock.clone(),
            visualiser: cfg.wm.visualiser,
            status_icons: bar::StatusIcons::from_ids(&cfg.wm.status_icons),
            bar_clock: cfg.wm.bar_clock,
            hover_panels: cfg.wm.hover_panels,
            minimal_animations: cfg.wm.minimal_animations,
            motion_scale: cfg.wm.motion_scale,
            bar_scroll: cfg.wm.bar_scroll,
            status_toasts: cfg.wm.status_toasts,
            details: cfg.wm.shell_details.clone(),
            osd_microphone: cfg.wm.osd_microphone,
            workspace_windows: cfg.wm.workspace_windows,
            launcher_actions: cfg.wm.launcher_actions.clone(),
            launcher_folders: crate::launcher::files::FolderSettings::from_config(&cfg.launcher),
            launcher_size: cfg.wm.launcher_size,
            forward_toasts: cfg.wm.forward_toasts,
            dynamic_island: cfg.wm.dynamic_island,
            claim_tray: true,
        }
    }
}

enum ShellMsg {
    Reconfigure(Box<ShellParams>),
    ToggleLauncher,
    OpenClipboard {
        delete: bool,
    },
    ToggleOverview,
    ToggleDashboard,
    ToggleSession,
    ToggleQuickSettings,
    ToggleWindowInfo,
    ToggleSidebar,
    ToggleSettings,
    StartColorPicker,
    StartTimer {
        seconds: u64,
        label: String,
    },
    StopTimer,
    ToggleAutoLightDark,
    FocusGlide {
        from: RECT,
        to: RECT,
        radius_dp: u32,
        thickness_dp: u32,
    },
    /// Brightness was just set to this percent.
    Brightness(u8),
    /// Caps or Num Lock was just pressed.
    CheckStatus,
    /// Display power state or session lock state changed.
    SessionVisible(bool),
    /// Windows wallpaper or theme broadcast (`WM_SETTINGCHANGE`).
    WallpaperChanged,
}

/// The drawers; at most one is open at a time.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Drawer {
    Launcher,
    Overview,
    Dashboard,
    Session,
    QuickSettings,
    WindowInfo,
    Sidebar,
    Settings,
}

#[derive(Clone)]
struct ShellHandle {
    thread_id: u32,
    tx: mpsc::Sender<ShellMsg>,
}

impl ShellHandle {
    fn send(&self, msg: ShellMsg) -> bool {
        if self.tx.send(msg).is_ok() {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, MSG_SHELL_CMD, WPARAM(0), LPARAM(0));
            }
            true
        } else {
            false
        }
    }

    fn poke_wm_updated(&self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, MSG_WM_UPDATED, WPARAM(0), LPARAM(0));
        }
    }
}

static SHELL_HANDLE: OnceLock<Mutex<Option<ShellHandle>>> = OnceLock::new();

fn handle_slot() -> &'static Mutex<Option<ShellHandle>> {
    SHELL_HANDLE.get_or_init(|| Mutex::new(None))
}

/// Sends to the running shell; `false` when there is none.
fn send_to_shell(msg: ShellMsg) -> bool {
    handle_slot()
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .is_some_and(|h| h.send(msg))
}

/// Wakes the Caelestia vertical bar / outer frame whenever WM workspace state or theme changes.
pub(crate) fn notify_wm_or_theme_changed() {
    if let Ok(guard) = handle_slot().lock() {
        if let Some(h) = guard.as_ref() {
            h.poke_wm_updated();
        }
    }
}

/// Toggles the Caelestia bottom-edge Launcher drawer.
pub(crate) fn toggle_launcher() -> bool {
    send_to_shell(ShellMsg::ToggleLauncher)
}

/// Opens the Launcher prefilled with `>clip ` for clipboard history search.
pub(crate) fn open_clipboard_launcher(delete: bool) -> bool {
    send_to_shell(ShellMsg::OpenClipboard { delete })
}

/// Toggles the live rounded Workspace Overview (`Super+Tab`).
pub(crate) fn toggle_overview() -> bool {
    send_to_shell(ShellMsg::ToggleOverview)
}

/// Triggers the GPU gliding focus border ring between two window rects.
pub(crate) fn glide_focus_border(from: RECT, to: RECT, radius_dp: u32, thickness_dp: u32) {
    send_to_shell(ShellMsg::FocusGlide {
        from,
        to,
        radius_dp,
        thickness_dp,
    });
}

pub(super) fn start_color_picker() {
    send_to_shell(ShellMsg::StartColorPicker);
}

pub(super) fn start_timer(seconds: u64, label: String) {
    send_to_shell(ShellMsg::StartTimer { seconds, label });
}

pub(super) fn stop_timer() {
    send_to_shell(ShellMsg::StopTimer);
}

pub(super) fn has_active_timer() -> bool {
    TIMER_ACTIVE.load(Ordering::Relaxed)
}

pub(super) fn toggle_auto_light_dark() {
    send_to_shell(ShellMsg::ToggleAutoLightDark);
}

static TIMER_ACTIVE: AtomicBool = AtomicBool::new(false);
static PRIVACY_LATEST: Mutex<Option<PrivacyState>> = Mutex::new(None);
static PICKER_QUEUE: Mutex<Vec<PickerEvent>> = Mutex::new(Vec::new());

/// Toggles the Caelestia top-edge Dashboard drawer.
pub(crate) fn toggle_dashboard() -> bool {
    send_to_shell(ShellMsg::ToggleDashboard)
}

/// Toggles the Caelestia right-edge Session / Power drawer.
pub(crate) fn toggle_session() -> bool {
    send_to_shell(ShellMsg::ToggleSession)
}

/// Toggles the Caelestia bottom-left Quick Settings popout beside the left bar.
pub(crate) fn toggle_quick_settings() -> bool {
    send_to_shell(ShellMsg::ToggleQuickSettings)
}

/// Toggles the window info popout beside the bar.
pub(crate) fn toggle_window_info() -> bool {
    send_to_shell(ShellMsg::ToggleWindowInfo)
}

/// The bar and frame of a monitor besides the primary.
struct MonitorChrome {
    id: MonitorId,
    bar: VerticalBar,
    frame: OuterFrame,
}

/// `wm` as the bar on `monitor` shows it: that monitor's workspace is the
/// active one, only that workspace's group is listed, and a shown scratchpad
/// appears only on the focused monitor.
fn monitor_view(wm: &WmSnapshot, monitor: Option<&MonitorSnapshot>) -> WmSnapshot {
    let mut view = wm.clone();
    if let Some(m) = monitor {
        view.active_workspace = m.active_workspace;
        for ws in &mut view.workspaces {
            ws.active = ws.id == m.active_workspace;
        }
        if !m.focused {
            view.active_special_workspace = None;
        }
    }
    let group = termielle_wm::group_offset(view.active_workspace);
    view.workspaces
        .retain(|ws| termielle_wm::group_offset(ws.id) == group);
    view
}

/// Locks with the Windows lock screen.
pub(crate) fn lock_screen() {
    crate::bar::shell::activate(crate::bar::shell::ShellAction::Lock);
}

/// Caelestia's game mode: while on, the tiling and the shell drop gaps,
/// rounding and animations. Not saved, as in Caelestia.
static GAME_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Re-applies the config, so a game mode change takes effect.
static REAPPLY: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

pub(crate) fn game_mode() -> bool {
    GAME_MODE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set once by the process that owns the config.
pub(crate) fn set_reapply_hook(hook: impl Fn() + Send + Sync + 'static) {
    let _ = REAPPLY.set(Box::new(hook));
}

/// Turns game mode on or off and re-applies the config; toasts when the
/// `gameModeChanged` toast is on.
pub(crate) fn set_game_mode(on: bool, toast: bool) {
    GAME_MODE.store(on, std::sync::atomic::Ordering::Relaxed);
    if let Some(reapply) = REAPPLY.get() {
        reapply();
    }
    if toast {
        let (title, body) = if on {
            ("Game mode enabled", "Animations, gaps and rounding are off")
        } else {
            ("Game mode disabled", "Settings restored")
        };
        notifications::push_status_toast(title, body);
    }
}

/// The config to run with: `island` as is, or with game mode's changes.
pub(crate) fn with_game_mode(island: &IslandConfig) -> std::borrow::Cow<'_, IslandConfig> {
    if !game_mode() {
        return std::borrow::Cow::Borrowed(island);
    }
    let mut out = island.clone();
    let wm = &mut out.wm;
    wm.gaps_in = 0;
    wm.gaps_out = 0;
    wm.single_gaps_out = None;
    wm.maximized_gaps_out = None;
    wm.border_radius = 0;
    wm.frame_rounding = 0;
    wm.minimal_animations = true;
    wm.transparency.enabled = false;
    std::borrow::Cow::Owned(out)
}

/// Asks the shell to look at the lock keys now; the keyboard hook calls it
/// when Caps or Num Lock is released.
pub(crate) fn poke_status() {
    send_to_shell(ShellMsg::CheckStatus);
}

/// Pauses or resumes background ticks and live wallpaper on lock/display-off.
pub(crate) fn set_session_visible(visible: bool) {
    send_to_shell(ShellMsg::SessionVisible(visible));
}

/// Refreshes wallpaper-derived colors and backdrop after `WM_SETTINGCHANGE`.
pub(crate) fn notify_wallpaper_changed() {
    send_to_shell(ShellMsg::WallpaperChanged);
}

/// Caps Lock, Num Lock and charger state, compared between looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StatusState {
    caps: bool,
    num: bool,
    /// Plugged in, and the battery level; `None` without a battery.
    charging: Option<(bool, u8)>,
    /// Language of the focused window's keyboard layout; 0 when unknown.
    layout: u16,
}

/// The status toasts for what changed between two looks, as Caelestia
/// words them.
fn status_toasts(
    prev: StatusState,
    now: StatusState,
    on: termielle_wm::dotfiles::StatusToasts,
) -> Vec<(&'static str, String)> {
    let state = |b: bool| if b { "On" } else { "Off" }.to_string();
    let mut out = Vec::new();
    if on.caps_lock && prev.caps != now.caps {
        out.push(("Caps Lock", state(now.caps)));
    }
    if on.num_lock && prev.num != now.num {
        out.push(("Num Lock", state(now.num)));
    }
    if let (true, Some((was, _)), Some((plugged, level))) =
        (on.charging, prev.charging, now.charging)
    {
        if was != plugged {
            let title = if plugged {
                "Charger plugged in"
            } else {
                "Charger unplugged"
            };
            out.push((title, format!("Battery at {level}%")));
        }
    }
    if on.kb_layout && prev.layout != 0 && now.layout != 0 && prev.layout != now.layout {
        out.push(("Keyboard layout changed", layout_name(now.layout)));
    }
    out
}

/// The warning for a battery that ran down past one of `levels` (lowest
/// first) since the last look; plugged in or not seen before counts as full.
fn battery_warning(
    prev: Option<StatusState>,
    now: StatusState,
    levels: &[termielle_wm::dotfiles::BatteryWarning],
) -> Option<&termielle_wm::dotfiles::BatteryWarning> {
    let (plugged, level) = now.charging?;
    let before = match prev.and_then(|p| p.charging) {
        Some((false, level)) => level,
        _ => 100,
    };
    levels
        .iter()
        .find(|w| !plugged && level <= w.level && before > w.level)
}

/// The language name Windows gives a keyboard layout, such as
/// "English (United States)".
fn layout_name(langid: u16) -> String {
    use windows::Win32::Globalization::{
        GetLocaleInfoEx, LCIDToLocaleName, LOCALE_SLOCALIZEDDISPLAYNAME,
    };
    let mut locale = [0u16; 85];
    let len = unsafe { LCIDToLocaleName(u32::from(langid), Some(&mut locale), 0) };
    if len <= 0 {
        return format!("{langid:04x}");
    }
    let mut name = [0u16; 128];
    let n = unsafe {
        GetLocaleInfoEx(
            windows::core::PCWSTR(locale.as_ptr()),
            LOCALE_SLOCALIZEDDISPLAYNAME,
            Some(&mut name),
        )
    };
    if n <= 1 {
        return String::from_utf16_lossy(&locale[..len as usize - 1]);
    }
    String::from_utf16_lossy(&name[..n as usize - 1])
}

/// Language of the keyboard layout the focused window types with.
fn focused_layout() -> u16 {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayout;
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    let thread = unsafe { GetWindowThreadProcessId(GetForegroundWindow(), None) };
    (unsafe { GetKeyboardLayout(thread) }.0 as usize & 0xFFFF) as u16
}

/// Moves screen brightness by `delta` percent off the calling thread; says
/// so once when no screen can be dimmed from here.
pub(crate) fn step_brightness(delta: i8) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    std::thread::spawn(move || match brightness::step(delta) {
        Some(level) => {
            send_to_shell(ShellMsg::Brightness(level));
        }
        None => {
            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                push_notification(
                    "Brightness",
                    "No screen here lets apps change its brightness.",
                );
            }
        }
    });
}

/// Toggles the settings drawer, which edits `shell.json`.
pub(crate) fn toggle_settings() -> bool {
    send_to_shell(ShellMsg::ToggleSettings)
}

/// Toggles the notification sidebar on the right edge.
pub(crate) fn toggle_sidebar() -> bool {
    send_to_shell(ShellMsg::ToggleSidebar)
}

/// Runtime owner living inside `run_gui`, matching Termielle's worker architecture.
#[derive(Default)]
pub(crate) struct CaelestiaShell {
    worker: Worker,
    last: Option<ShellParams>,
}

impl CaelestiaShell {
    pub(crate) fn configure_with_mode(&mut self, config: &IslandConfig, claim_tray: bool) {
        let mut params = ShellParams::from_config(config);
        params.claim_tray = claim_tray;
        if self.last.as_ref() == Some(&params) {
            return;
        }
        let already_running = self.last.is_some();
        self.last = Some(params.clone());
        if already_running {
            let sent = send_to_shell(ShellMsg::Reconfigure(Box::new(params.clone())));
            if sent {
                return;
            }
        }
        self.worker
            .run_while(true, "Caelestia Shell", move || spawn_shell_thread(params));
    }
}

/// Computes the exact work-area insets (left, top, right, bottom in logical dp)
/// needed so `termielle-wm` tiles sit pixel-perfect inside the Caelestia bar + outer frame.
pub(crate) fn wm_work_area_insets_dp(cfg: &WmConfig) -> (i32, i32, i32, i32) {
    let edge = if cfg.outer_frame {
        cfg.frame_thickness as i32
    } else {
        0
    };
    (cfg.bar_width as i32, edge, edge, edge)
}

fn spawn_shell_thread(initial: ShellParams) -> windows::core::Result<MessageThread> {
    MessageThread::spawn("termielle-caelestia", move || {
        unsafe {
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        let thread_id = unsafe { GetCurrentThreadId() };

        let (tx, rx) = mpsc::channel::<ShellMsg>();
        if let Ok(mut guard) = handle_slot().lock() {
            *guard = Some(ShellHandle { thread_id, tx });
        }

        let mut shell = Shell::new(initial, thread_id, rx);
        shell.sync_mic_watch();
        shell.sync_net_watch();
        shell.sync_link_watch();
        shell.sync_now_playing();
        Ok(Box::new(move || shell.run()))
    })
}

/// The shell thread's state: settings, the services its surfaces read, the
/// surfaces themselves and the timers.
struct Shell {
    params: ShellParams,
    services: Services,
    rx: mpsc::Receiver<ShellMsg>,
    outer_frame: Option<OuterFrame>,
    vbar: Option<VerticalBar>,
    /// A bar and frame for each monitor besides the primary.
    others: Vec<MonitorChrome>,
    /// A panel was open after the last render, so panels keep their monitor.
    panel_open: bool,
    dash: Option<DashboardDrawer>,
    session: Option<SessionDrawer>,
    quick_settings: Option<QuickSettingsDrawer>,
    window_info: Option<WindowInfoDrawer>,
    popout: Option<Popout>,
    tooltip: Option<Tooltip>,
    overview: Option<WorkspaceOverview>,
    sidebar: Option<SidebarDrawer>,
    settings: Option<SettingsDrawer>,
    notifs: Option<NotificationStack>,
    vol_osd: Option<VolumeOsd>,
    island: Option<Island>,
    /// Volume, mic and brightness the island last showed, to tell which moved.
    island_levels: island::Levels,
    /// Brightness last set from the shell; the pop-up shows it beside the
    /// volume once known, as Caelestia's does.
    brightness: Option<u8>,
    /// Lock keys and charger as last seen, for the status toasts.
    status: Option<StatusState>,
    /// Made the first time `shell.json` turns the desktop clock on.
    desktop_clock: Option<desktop_clock::DesktopClockWidget>,
    /// Exists only while `background.visualiser` is on.
    visualiser: Option<visualiser::Visualiser>,
    launcher: Option<CaelestiaLauncher>,
    /// The system tray shown in the bar; made only when the bar is on.
    tray: Option<tray::TrayHost>,
    /// Strips along the screen edges that open panels on hover.
    edges: Option<edges::EdgeStrips>,
    /// The panel the pointer opened; it closes when the pointer leaves.
    hover_open: Option<edges::Edge>,
    /// Windows' own notifications, read by a watcher thread.
    toasts: Option<mpsc::Receiver<crate::toast::ToastBatch>>,
    watcher: DotfileWatcher,
    /// Kernel directory watcher waking the shell only when dotfiles change.
    dir_watcher: Option<watcher::DirChangeWatcher>,
    /// The Windows wallpaper at the last look, once there was one.
    wallpaper_seen: Option<WallpaperStamp>,
    live: live::LiveWallpaper,
    slow_ticks: u32,
    // Timer ids Windows returned; 0 means not running.
    slow_timer: usize,
    anim_timer: usize,
    osd_timer: usize,
    popout_timer: usize,
    tooltip_timer: usize,
    glow_timer: usize,
    taskbar_cover_timer: usize,
    hover_timer: usize,
    /// Moves the notch's character; runs only while it shows.
    character_timer: usize,
    thread_id: u32,
    /// Foreground-change hook; invalid when it could not be set.
    focus_hook: HWINEVENTHOOK,
    /// Object-show hook for duplicate volume flyout suppression and launch focus handoff.
    show_hook: HWINEVENTHOOK,
    /// Explorer's last volume/brightness flyout window and correlation state.
    volume_bubble: (HWND, bubble::VolumeBubble),
    /// Pending app/file launch focus handoff state.
    launch_handoff: Option<LaunchHandoff>,
    launch_timer: usize,
    volume_notify: VolumeNotify,
    volume_watcher: Option<VolumeWatcher>,
    /// Only while the pop-up shows the microphone.
    mic_watcher: Option<VolumeWatcher>,
    /// Interface-change events, only while the VPN toast is on.
    net_watcher: Option<vpn::NetWatcher>,
    /// Only while the bar shows the network icon.
    link_watcher: Option<link::LinkWatcher>,
    /// The connected VPN when last looked.
    vpn: Option<String>,
    /// Track-change events, only while the now-playing toast is on. Filled
    /// from a helper thread, since starting it waits on Windows.
    now_playing: Arc<Mutex<Option<now_playing::NowPlaying>>>,
    mic_notify: VolumeNotify,
    mic: Option<VolumeSnapshot>,
    /// False while the display is off or the session is locked.
    session_visible: bool,
    privacy_monitor: Option<PrivacyMonitor>,
    privacy_state: PrivacyState,
    clipboard_history: Option<ClipboardHistory>,
    active_timer: Option<(Instant, u64, String)>,
    color_picker: Option<ColorPicker>,
    swatch_clear_at: Option<Instant>,
    last_light_theme: bool,
    /// Cached peak meter for ambient island glow; declared before `_compose`
    /// so it drops before COM uninitializes.
    peak_meter: crate::bar::volume::PeakMeter,
    /// Click-through GPU focus ring gliding between focused windows.
    focus_glide: Option<compose::FocusGlide>,
    /// Click-through radial glow pulsed when the pointer touches a hover edge.
    /// Declared before `_compose` so its visuals drop before the compositor.
    edge_touch: Option<compose::EdgeTouchGlow>,
    /// Declared last, so COM, the DispatcherQueue, and the composition device
    /// stay initialized until every composed panel and watcher is gone.
    _compose: compose::ComposeThreadGuard,
}

/// Hands the settings that live outside [`Shell`] to their modules.
fn sync_module_settings(params: &ShellParams) {
    notifications::set_toast_time(params.details.notification_ms);
    services::set_twelve_hour(params.details.twelve_hour_clock);
    let (style, speed) = if params.minimal_animations {
        (
            termielle_motion::Style::Calm,
            termielle_motion::Speed::Snappy,
        )
    } else {
        (
            termielle_motion::Style::Springy,
            termielle_motion::Speed::Normal,
        )
    };
    termielle_motion::set_motion_config(style, speed, params.motion_scale);
}

impl Shell {
    fn new(params: ShellParams, thread_id: u32, rx: mpsc::Receiver<ShellMsg>) -> Self {
        termielle_motion::set_animations_enabled_probe(|| {
            !game_mode() && crate::win_util::system_animations_enabled()
        });
        sync_module_settings(&params);
        let compose = compose::ComposeThreadGuard::new();
        if let Some(error) = compose.init_error() {
            crate::runtime::log_window_error(
                crate::log::LogEvent::CompositionUnavailable,
                error.code().0,
            );
        }
        let edge_touch = compose::EdgeTouchGlow::new().ok();
        let focus_glide = compose::FocusGlide::new().ok();
        let privacy_monitor = PrivacyMonitor::start(move |state| {
            if let Ok(mut slot) = PRIVACY_LATEST.lock() {
                *slot = Some(state);
            }
            unsafe {
                let _ = PostThreadMessageW(thread_id, MSG_PRIVACY_CHANGED, WPARAM(0), LPARAM(0));
            }
        })
        .ok();
        let clipboard_history = ClipboardHistory::start().ok();
        let last_light_theme = termielle_platform::win_util::apps_use_light_theme();
        let volume_notify: VolumeNotify = Arc::new(move || unsafe {
            let _ = PostThreadMessageW(thread_id, MSG_VOLUME_CHANGED, WPARAM(0), LPARAM(0));
        });
        let mut volume_watcher = None;
        if let Err(error) = watch_volume(&mut volume_watcher, volume_notify.clone()) {
            eprintln!("volume change events unavailable: {error}");
        }
        backdrop::set_look(params.transparency);
        dwrite::set_fonts(params.fonts.as_ref());
        space::set_scale(params.space_scale);
        let dash = DashboardDrawer::new().ok();
        Self {
            params,
            services: Services::new(),
            rx,
            outer_frame: OuterFrame::new().ok(),
            vbar: VerticalBar::new().ok(),
            others: Vec::new(),
            panel_open: false,
            dash,
            session: SessionDrawer::new().ok(),
            quick_settings: QuickSettingsDrawer::new().ok(),
            window_info: WindowInfoDrawer::new().ok(),
            popout: Popout::new().ok(),
            tooltip: Tooltip::new().ok(),
            overview: WorkspaceOverview::new().ok(),
            sidebar: SidebarDrawer::new().ok(),
            settings: SettingsDrawer::new().ok(),
            notifs: NotificationStack::new().ok(),
            vol_osd: VolumeOsd::new().ok(),
            island: Island::new().ok(),
            island_levels: (None, None, None),
            brightness: None,
            status: None,
            desktop_clock: None,
            visualiser: None,
            launcher: CaelestiaLauncher::new().ok(),
            tray: None,
            edges: None,
            hover_open: None,
            toasts: None,
            watcher: DotfileWatcher::default(),
            dir_watcher: None,
            wallpaper_seen: crate::theme::wallpaper::current_wallpaper_path().map(|path| {
                let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
                (path, modified)
            }),
            live: live::LiveWallpaper::default(),
            slow_ticks: 0,
            slow_timer: 0,
            anim_timer: 0,
            osd_timer: 0,
            popout_timer: 0,
            tooltip_timer: 0,
            glow_timer: 0,
            taskbar_cover_timer: 0,
            hover_timer: 0,
            character_timer: 0,
            thread_id,
            focus_hook: HWINEVENTHOOK::default(),
            show_hook: HWINEVENTHOOK::default(),
            volume_bubble: (HWND::default(), bubble::VolumeBubble::default()),
            launch_handoff: None,
            launch_timer: 0,
            volume_notify,
            volume_watcher,
            mic_watcher: None,
            net_watcher: None,
            link_watcher: None,
            vpn: None,
            now_playing: Arc::default(),
            mic_notify: Arc::new(move || unsafe {
                let _ = PostThreadMessageW(thread_id, MSG_MIC_CHANGED, WPARAM(0), LPARAM(0));
            }),
            mic: None,
            session_visible: true,
            privacy_monitor,
            privacy_state: PrivacyState::default(),
            clipboard_history,
            active_timer: None,
            color_picker: None,
            swatch_clear_at: None,
            last_light_theme,
            peak_meter: crate::bar::volume::PeakMeter::new(),
            focus_glide,
            edge_touch,
            _compose: compose,
        }
    }

    /// Space the bar or frame takes at the left edge, in dp.
    fn left_inset_dp(&self) -> u32 {
        self.params.bar_width
    }

    /// Gap between a drawer and the top, right or bottom screen edge, in dp.
    fn edge_offset_dp(&self) -> u32 {
        if self.params.outer_frame {
            self.params.frame_thickness
        } else {
            4
        }
    }

    fn launcher_bottom_dp(&self) -> u32 {
        if self.params.outer_frame {
            self.params.frame_thickness
        } else {
            8
        }
    }

    /// Surfaces stay hidden while a fullscreen window has the screen.
    /// The pop-out the hovered icon of any bar asks for.
    fn bar_popout_anchor(&self) -> Option<(popout::PopoutKind, i32)> {
        self.vbar
            .iter()
            .chain(self.others.iter().map(|c| &c.bar))
            .find_map(VerticalBar::popout_anchor)
    }

    /// A panel is open or opening: they keep their monitor until closed.
    fn any_panel_open(&self) -> bool {
        self.drawer_open() || self.popout.as_ref().is_some_and(Popout::is_open)
    }

    /// A panel other than the bar's pop-out is open or opening.
    fn drawer_open(&self) -> bool {
        self.dash.as_ref().is_some_and(DashboardDrawer::is_open)
            || self.session.as_ref().is_some_and(SessionDrawer::is_open)
            || self
                .quick_settings
                .as_ref()
                .is_some_and(QuickSettingsDrawer::is_open)
            || self
                .window_info
                .as_ref()
                .is_some_and(WindowInfoDrawer::is_open)
            || self.sidebar.as_ref().is_some_and(SidebarDrawer::is_open)
            || self.settings.as_ref().is_some_and(SettingsDrawer::is_open)
            || self
                .launcher
                .as_ref()
                .is_some_and(CaelestiaLauncher::is_visible)
            || self
                .overview
                .as_ref()
                .is_some_and(WorkspaceOverview::is_visible)
    }

    /// Gives every monitor besides the primary its own bar and frame, as
    /// Caelestia does, each showing that monitor's workspace. Returns `true`
    /// while one of those bars animates.
    fn render_others(&mut self) -> bool {
        let left = self.left_inset_dp();
        let p = &self.params;
        let s = &self.services;
        let wanted = &s.others;
        self.others.retain_mut(|c| {
            let keep = wanted.iter().any(|m| m.id == c.id);
            if !keep {
                c.bar.hide();
                c.frame.hide();
            }
            keep
        });
        for m in wanted {
            if self.others.iter().any(|c| c.id == m.id) {
                continue;
            }
            if let (Ok(mut bar), Ok(frame)) = (VerticalBar::new(), OuterFrame::new()) {
                bar.set_monitor(Some(m.id));
                if let Some(st) = self.status {
                    bar.set_locks(st.caps, st.num);
                }
                self.others.push(MonitorChrome {
                    id: m.id,
                    bar,
                    frame,
                });
            }
        }
        if self.others.is_empty() {
            return false;
        }
        let shown = wm::latest_monitors();
        let link = self.network_link();
        let mut anim = false;
        for c in &mut self.others {
            let Some(m) = wanted.iter().find(|m| m.id == c.id) else {
                continue;
            };
            let suppressed = !p.show_over_fullscreen && m.fullscreen;
            c.frame.sync(
                p.outer_frame,
                suppressed,
                m.rect,
                m.scale,
                left,
                p.frame_thickness,
                p.frame_rounding,
                s.scheme,
            );
            c.bar.set_scroll(
                p.bar_scroll,
                (p.details.volume_step, p.details.brightness_step),
            );
            c.bar.set_workspace_windows(p.workspace_windows);
            anim |= c.bar.render(&bar::BarInput {
                fullscreen_suppressed: suppressed,
                reserve_appbar: p.reserve_space,
                monitor: m.rect,
                scale: m.scale,
                width_dp: p.bar_width,
                wm_snap: &monitor_view(&s.wm, shown.iter().find(|x| x.id == c.id)),
                scheme: s.scheme,
                clock: s.clock,
                system: s.system,
                title: &s.active.title,
                icons: p.status_icons,
                bar_clock: p.bar_clock,
                link,
            });
        }
        anim
    }

    fn suppressed(&self) -> bool {
        !self.params.show_over_fullscreen && self.services.fullscreen
    }

    /// The dynamic island takes over the volume pill and the toasts.
    fn island_on(&self) -> bool {
        self.params.dynamic_island && self.island.is_some()
    }

    /// Feeds the island the clock, track and newest notification and puts
    /// it on the main screen; hidden while the dashboard opens from its spot.
    fn sync_island(&mut self) {
        let on = self.island_on();
        let hidden =
            !on || self.suppressed() || self.dash.as_ref().is_some_and(DashboardDrawer::is_open);
        let s = &self.services;
        let placement = island::Placement {
            monitor: s.monitor,
            scale: s.scale,
            left_inset_dp: self.left_inset_dp(),
            right_inset_dp: self.edge_offset_dp(),
            frame_dp: self
                .params
                .outer_frame
                .then_some(self.params.frame_thickness),
        };
        let track = if on {
            self.now_playing
                .lock()
                .ok()
                .and_then(|g| g.as_ref().and_then(now_playing::NowPlaying::track))
        } else {
            None
        };
        let (clock, scheme) = (
            format!(
                "{:02}:{:02}",
                services::shown_hour(s.clock.hour),
                s.clock.minute
            ),
            s.scheme,
        );
        let Some(i) = self.island.as_mut() else {
            return;
        };
        i.set_clock(clock);
        i.set_track(track);
        i.set_privacy_dots(
            !self.privacy_state.microphone.is_empty(),
            !self.privacy_state.camera.is_empty(),
        );
        let timer_view = self.active_timer.as_ref().map(|(started, total, label)| {
            let elapsed = started.elapsed().as_secs();
            let rem = total.saturating_sub(elapsed);
            let prog = (elapsed as f32 / (*total).max(1) as f32).clamp(0.0, 1.0);
            (label.clone(), rem, prog)
        });
        i.set_timer(timer_view);
        i.set_alert(if on {
            notifications::newest_toast()
        } else {
            None
        });
        i.sync(placement, scheme, hidden);
        let playing = i.is_playing();
        if playing && self.glow_timer == 0 {
            self.glow_timer = unsafe { SetTimer(None, 0, GLOW_TICK_MS, None) };
        } else if !playing && self.glow_timer != 0 {
            unsafe {
                let _ = KillTimer(None, self.glow_timer);
            }
            self.glow_timer = 0;
        }
        let moves = i.character_moves();
        if moves && self.character_timer == 0 {
            self.character_timer = unsafe { SetTimer(None, 0, character::TICK_MS, None) };
        } else if !moves && self.character_timer != 0 {
            unsafe {
                let _ = KillTimer(None, self.character_timer);
            }
            self.character_timer = 0;
        }
    }

    fn on_character_timer(&mut self) {
        let Some(i) = self.island.as_mut() else {
            return;
        };
        if i.step_character(agents::state()) || !i.character_moves() {
            self.sync_island();
            self.sync_anim_timer(false);
        }
    }

    fn on_island_input(&mut self) {
        for ev in island::drain_island_events() {
            let Some(action) = self.island.as_mut().map(|i| i.handle_event(ev)) else {
                return;
            };
            match action {
                IslandAction::None | IslandAction::Redraw => {}
                IslandAction::OpenDashboard => self.toggle_dashboard(),
                IslandAction::OpenSidebar => self.toggle_sidebar(),
                IslandAction::Media(command, app) => {
                    let _ = std::thread::Builder::new()
                        .name("caelestia-island-media".into())
                        .spawn(move || {
                            let _ = crate::tasks::transport::execute(
                                &crate::tasks::transport::Request { app, command },
                            );
                        });
                }
            }
        }
        self.repaint(Changes::NONE);
    }

    fn run(mut self) {
        self.slow_timer = unsafe { SetTimer(None, 0, TIMER_SLOW_MS, None) };
        // Out-of-context: the callback runs on this thread, from GetMessageW.
        self.focus_hook = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(on_foreground),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        self.show_hook = unsafe {
            SetWinEventHook(
                EVENT_OBJECT_SHOW,
                EVENT_OBJECT_SHOW,
                None,
                Some(on_object_show),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if self.params.claim_tray {
            self.tray = tray::TrayHost::start(self.thread_id)
                .map_err(|e| eprintln!("system tray unavailable: {e}"))
                .ok();
        }
        if self.params.forward_toasts {
            let (sender, receiver) = mpsc::channel();
            let thread_id = self.thread_id;
            let _watcher = crate::toast::spawn_toast_watcher(sender, move || unsafe {
                let _ = PostThreadMessageW(thread_id, MSG_TOASTS, WPARAM(0), LPARAM(0));
            });
            self.toasts = Some(receiver);
        }
        self.edges = edges::EdgeStrips::new(self.thread_id)
            .map_err(|e| eprintln!("hover edges unavailable: {e}"))
            .ok();
        self.sync_dir_watcher();
        self.render(Changes::ALL);
        let mut msg = MSG::default();
        while unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.as_bool() {
            match msg.message {
                MSG_SHELL_CMD => self.on_commands(),
                MSG_VOLUME_CHANGED => self.on_volume_changed(),
                MSG_MIC_CHANGED => self.on_mic_changed(),
                vpn::MSG_NET_CHANGED => self.on_net_changed(),
                MSG_WM_UPDATED | MSG_LINK_CHANGED | tray::MSG_TRAY_CHANGED => {
                    self.repaint(Changes::NONE)
                }
                MSG_FOREGROUND => {
                    if let Some(handoff) = self.launch_handoff.as_ref() {
                        let fg = unsafe { GetForegroundWindow() };
                        if !fg.is_invalid() && Some(fg) != handoff.before {
                            let mut pid = 0u32;
                            unsafe { GetWindowThreadProcessId(fg, Some(&raw mut pid)) };
                            if pid != 0 && pid != unsafe { GetCurrentProcessId() } {
                                self.cancel_launch_handoff();
                            }
                        }
                    }
                    self.repaint(Changes::NONE);
                }
                MSG_BUBBLE_SHOWN => {
                    let hwnd = HWND(msg.wParam.0 as *mut _);
                    self.volume_bubble.0 = hwnd;
                    if self.volume_bubble.1.on_window(Instant::now())
                        && !game_mode()
                        && !self.suppressed()
                    {
                        bubble::hide_bubble(hwnd);
                        self.show_volume_osd();
                    }
                }
                MSG_LAUNCH_WINDOW => {
                    let hwnd = HWND(msg.wParam.0 as *mut _);
                    let promote = self
                        .launch_handoff
                        .as_ref()
                        .is_some_and(|h| h.should_promote(hwnd.0 as isize, Instant::now()))
                        && is_promotable_window(hwnd);
                    if promote {
                        let popup = unsafe { GetLastActivePopup(hwnd) };
                        let target = if popup.is_invalid() { hwnd } else { popup };
                        let _ = crate::runtime::layered::force_foreground(target);
                        self.cancel_launch_handoff();
                    }
                }
                edges::MSG_EDGE_HOVER => self.on_edge_hover(msg.wParam.0),
                MSG_DOTFILES_CHANGED => self.check_dotfiles(),
                MSG_PRIVACY_CHANGED => self.on_privacy_changed(),
                MSG_PICKER_EVENT => self.on_picker_events(),
                MSG_TASKBAR_SHOWN => {
                    crate::bar::appbar::cover_taskbar();
                    self.taskbar_cover_timer =
                        unsafe { SetTimer(None, self.taskbar_cover_timer, TASKBAR_COVER_MS, None) };
                }
                MSG_OVERVIEW_INPUT => self.on_overview_input(),
                MSG_TOASTS => self.on_toasts(),
                MSG_BAR_INPUT => {
                    let mut dirty = false;
                    for (hwnd, ev) in drain_bar_events() {
                        let bar = self.vbar.as_mut().filter(|b| b.hwnd() == hwnd).or_else(|| {
                            self.others
                                .iter_mut()
                                .map(|c| &mut c.bar)
                                .find(|b| b.hwnd() == hwnd)
                        });
                        if let Some(bar) = bar {
                            dirty |= bar.handle_input(ev);
                        }
                    }
                    if dirty {
                        self.repaint(Changes::ALL);
                    }
                    self.sync_popout();
                    self.sync_tooltip();
                }
                MSG_POPOUT_INPUT => {
                    let mut dirty = false;
                    let thread_id = self.thread_id;
                    if let Some(p) = self.popout.as_mut() {
                        for ev in drain_popout_events() {
                            dirty |= p.handle_event(ev, thread_id);
                        }
                    }
                    if dirty {
                        self.repaint(Changes::POPOUT);
                    }
                    self.sync_popout();
                }
                MSG_POPOUT_DATA => self.repaint(Changes::POPOUT),
                MSG_SETTINGS_INPUT => {
                    let mut dirty = false;
                    if let Some(st) = self.settings.as_mut() {
                        for ev in drain_settings_events() {
                            dirty |= st.handle_event(ev);
                        }
                    }
                    if dirty {
                        self.repaint(Changes::ALL);
                    }
                }
                MSG_SIDEBAR_INPUT => {
                    let mut dirty = false;
                    if let Some(sb) = self.sidebar.as_mut() {
                        for ev in drain_sidebar_events() {
                            dirty |= sb.handle_event(ev);
                        }
                    }
                    if dirty {
                        self.repaint(Changes::ALL);
                    }
                }
                MSG_DASH_INPUT => {
                    let mut dirty = false;
                    if let Some(d) = self.dash.as_mut() {
                        for ev in drain_dash_events() {
                            dirty |= d.handle_event(ev);
                        }
                    }
                    if dirty {
                        self.repaint(Changes::ALL);
                    }
                }
                MSG_SESSION_INPUT => {
                    let mut dirty = false;
                    if let Some(s) = self.session.as_mut() {
                        for ev in drain_session_events() {
                            dirty |= s.handle_event(ev);
                        }
                    }
                    if dirty {
                        self.repaint(Changes::ALL);
                    }
                }
                MSG_WININFO_INPUT => {
                    let mut dirty = false;
                    if let Some(w) = self.window_info.as_mut() {
                        for ev in drain_window_info_events() {
                            dirty |= w.handle_event(ev);
                        }
                    }
                    if dirty {
                        self.repaint(Changes::ALL);
                    }
                }
                MSG_QS_INPUT => {
                    let mut dirty = false;
                    if let Some(q) = self.quick_settings.as_mut() {
                        q.game_mode_toast = self.params.status_toasts.game_mode;
                        for ev in drain_qs_events() {
                            dirty |= q.handle_event(ev);
                        }
                        dirty |= q.radios_changed();
                    }
                    if dirty {
                        // The slider may have moved the volume: show it now
                        // rather than when its change event arrives.
                        if self.services.refresh_volume().any(Changes::VOLUME) {
                            self.show_volume_osd();
                        }
                        self.repaint(Changes::ALL);
                    }
                }
                MSG_NOTIF_INPUT => self.on_notification_input(),
                MSG_LAUNCHER_INPUT => self.on_launcher_input(),
                MSG_ISLAND_INPUT => self.on_island_input(),
                WM_TIMER if msg.hwnd.is_invalid() => {
                    let id = msg.wParam.0;
                    if id == self.slow_timer {
                        self.on_slow_tick();
                    } else if self.osd_timer != 0 && id == self.osd_timer {
                        self.on_osd_timer();
                    } else if self.anim_timer != 0 && id == self.anim_timer {
                        self.on_anim_tick();
                    } else if self.popout_timer != 0 && id == self.popout_timer {
                        self.on_popout_timer();
                    } else if self.tooltip_timer != 0 && id == self.tooltip_timer {
                        self.on_tooltip_timer();
                    } else if self.glow_timer != 0 && id == self.glow_timer {
                        self.on_glow_timer();
                    } else if self.taskbar_cover_timer != 0 && id == self.taskbar_cover_timer {
                        unsafe {
                            let _ = KillTimer(None, self.taskbar_cover_timer);
                        }
                        self.taskbar_cover_timer = 0;
                        crate::bar::appbar::cover_taskbar_again();
                    } else if self.hover_timer != 0 && id == self.hover_timer {
                        self.on_hover_timer();
                    } else if self.character_timer != 0 && id == self.character_timer {
                        self.on_character_timer();
                    } else if self.launch_timer != 0 && id == self.launch_timer {
                        self.on_launch_timer();
                    }
                }
                _ => unsafe {
                    let _ = TranslateMessage(&raw const msg);
                    let _ = DispatchMessageW(&raw const msg);
                },
            }
        }
        self.shutdown();
    }

    /// Re-reads the services and redraws what changed, plus `extra`.
    fn repaint(&mut self, extra: Changes) {
        let changes = self.services.refresh() | extra;
        self.render(changes);
    }

    /// Redraws the surfaces `changes` affects. The frame, bar and
    /// notifications also skip unchanged frames themselves.
    fn render(&mut self, mut changes: Changes) {
        // Panels open on the monitor under the pointer and stay there while open.
        if !self.panel_open {
            changes |= self.services.follow_pointer();
        }
        let suppressed = self.suppressed();
        let left = self.left_inset_dp();
        let edge = self.edge_offset_dp();
        self.sync_visualiser(left as i32, edge as i32);
        self.sync_live_wallpaper();
        backdrop::ensure_compose_wallpaper(self.services.panel.0);
        let others_anim = self.render_others();
        let shown = wm::latest_monitors();
        let link = self.network_link();
        let p = &self.params;
        let s = &self.services;
        if let Some(frame) = self.outer_frame.as_mut() {
            frame.sync(
                p.outer_frame,
                suppressed,
                s.monitor,
                s.scale,
                left,
                p.frame_thickness,
                p.frame_rounding,
                s.scheme,
            );
        }
        if p.desktop_clock.enabled && self.desktop_clock.is_none() {
            self.desktop_clock = desktop_clock::DesktopClockWidget::new().ok();
        }
        if let Some(c) = self.desktop_clock.as_mut() {
            c.sync(
                &p.desktop_clock,
                s.monitor,
                s.scale,
                left as i32,
                edge as i32,
                s.clock,
                s.scheme,
            );
        }
        let primary = shown.iter().find(|m| m.primary);
        let bar_anim = others_anim
            | self.vbar.as_mut().is_some_and(|bar| {
                bar.set_scroll(
                    p.bar_scroll,
                    (p.details.volume_step, p.details.brightness_step),
                );
                bar.set_workspace_windows(p.workspace_windows);
                bar.set_monitor(primary.map(|m| m.id));
                notifications::set_dnd_toast(p.status_toasts.dnd);
                bar.render(&bar::BarInput {
                    fullscreen_suppressed: suppressed,
                    reserve_appbar: p.reserve_space,
                    monitor: s.monitor,
                    scale: s.scale,
                    width_dp: p.bar_width,
                    wm_snap: &monitor_view(&s.wm, primary),
                    scheme: s.scheme,
                    clock: s.clock,
                    system: s.system,
                    title: &s.active.title,
                    icons: p.status_icons,
                    bar_clock: p.bar_clock,
                    link,
                })
            });
        let drawer = Changes::SCREEN | Changes::FULLSCREEN | Changes::SCHEME;
        if let Some(d) = self.dash.as_mut() {
            let shows = drawer | Changes::WM | Changes::CLOCK | Changes::SYSTEM | Changes::TICK;
            if d.is_open() && changes.any(shows) {
                if suppressed {
                    d.hide();
                } else {
                    d.render(
                        s.panel.0, s.panel.1, left, edge, &s.wm, s.scheme, s.clock, s.system,
                    );
                }
            }
        }
        if let Some(d) = self.session.as_mut() {
            if d.is_open() && changes.any(drawer) {
                if suppressed {
                    d.hide();
                } else {
                    d.render(s.panel.0, s.panel.1, edge, s.scheme);
                }
            }
        }
        if let Some(q) = self.quick_settings.as_mut() {
            if q.is_open() && changes.any(drawer | Changes::VOLUME) {
                if suppressed {
                    q.hide();
                } else {
                    q.render(s.panel.0, s.panel.1, left, edge, s.scheme, s.volume);
                }
            }
        }
        if let Some(w) = self.window_info.as_mut() {
            let shows = drawer | Changes::WM | Changes::FOCUS | Changes::TICK;
            if w.is_open() && changes.any(shows) {
                if suppressed {
                    w.hide();
                } else {
                    w.render(
                        s.panel.0,
                        s.panel.1,
                        left,
                        &s.active,
                        &s.wm,
                        s.fullscreen,
                        s.scheme,
                    );
                }
            }
        }
        if let Some(po) = self.popout.as_mut() {
            let shows = drawer | Changes::VOLUME | Changes::SYSTEM | Changes::POPOUT;
            if po.is_open() && changes.any(shows) {
                if suppressed {
                    po.hide();
                } else {
                    po.render(s.panel.0, s.panel.1, left, s.volume, s.system, s.scheme);
                }
            }
        }
        let hide_tt = suppressed || self.any_panel_open();
        if let Some(tt) = self.tooltip.as_mut() {
            if tt.is_open() && changes.any(drawer) {
                if hide_tt {
                    tt.hide();
                } else {
                    tt.render(s.panel.0, s.panel.1, left, s.scheme);
                }
            }
        }
        if let Some(sb) = self.sidebar.as_mut() {
            if sb.is_open() && changes.any(drawer | Changes::NOTIFS) {
                if suppressed {
                    sb.hide();
                } else {
                    sb.render(s.panel.0, s.panel.1, edge, s.scheme);
                }
            }
        }
        if let Some(st) = self.settings.as_mut() {
            if st.is_open() && changes.any(drawer) {
                if suppressed {
                    st.hide();
                } else {
                    st.render(s.panel.0, s.panel.1, edge, s.scheme);
                }
            }
        }
        if let Some(ov) = self.overview.as_mut() {
            if ov.is_visible() && changes.any(drawer | Changes::WM) {
                if suppressed {
                    ov.hide_immediate();
                } else {
                    ov.present(s.panel.0, s.panel.1, left, s.scheme, false);
                }
            }
        }
        // The open sidebar already lists what the toasts would show.
        // The island shows toasts itself while it is on.
        let toasts =
            !self.island_on() && !self.sidebar.as_ref().is_some_and(SidebarDrawer::is_open);
        if let Some(n) = self.notifs.as_mut() {
            n.poll_and_render(
                toasts, suppressed, s.panel.0, s.panel.1, edge, s.scheme, false,
            );
        }
        self.sync_island();
        self.sync_edges();
        self.sync_anim_timer(bar_anim);
        self.panel_open = self.any_panel_open();
    }

    /// Places the hover strips where their panels open, as `shell.json`
    /// `showOnHover` asks; none while a fullscreen window has the screen.
    fn sync_edges(&mut self) {
        let on = !self.suppressed();
        let (mut hover, details) = (self.params.hover_panels, &self.params.details);
        hover.dashboard &= details.panel_enabled("dashboard");
        hover.osd &= details.panel_enabled("osd");
        hover.sidebar &= details.panel_enabled("sidebar");
        let (left, edge) = (self.left_inset_dp(), self.edge_offset_dp());
        let (m, scale) = (self.services.monitor, self.services.scale);
        // On the frame when there is one, else a 2 px line.
        let thick = if self.params.outer_frame {
            ((self.params.frame_thickness as f32 * scale).round() as i32).max(2)
        } else {
            2
        };
        let dash = (on && hover.dashboard && self.dash.is_some()).then(|| {
            let p = dashboard::placement(m, scale, left, edge);
            RECT {
                left: p.left,
                top: m.top,
                right: p.right,
                bottom: m.top + thick,
            }
        });
        let vol = (on && hover.osd && self.vol_osd.is_some()).then(|| {
            let (top, bottom) = osd::vertical_span(m, scale);
            RECT {
                left: m.right - thick,
                top,
                right: m.right,
                bottom,
            }
        });
        let side = (on && hover.sidebar && self.sidebar.is_some()).then(|| RECT {
            left: m.right - thick,
            top: m.top,
            right: m.right,
            bottom: m.top + (SIDEBAR_HOVER_DP * scale).round() as i32,
        });
        if let Some(e) = self.edges.as_mut() {
            e.place(edges::Edge::Dashboard, dash);
            e.place(edges::Edge::Osd, vol);
            e.place(edges::Edge::Sidebar, side);
        }
    }

    /// The pointer touched a hover strip: shows its panel.
    fn on_edge_hover(&mut self, index: usize) {
        use edges::Edge;
        match Edge::from_index(index) {
            Some(Edge::Osd) => {
                if self.vol_osd.as_ref().is_some_and(VolumeOsd::is_open) {
                    // Keeps it up while the pointer stays on the edge.
                    self.osd_timer = unsafe {
                        SetTimer(None, self.osd_timer, self.params.details.osd_hold_ms, None)
                    };
                } else {
                    self.pulse_edge_light();
                    let _ = self.services.refresh_volume();
                    self.show_volume_osd();
                    self.sync_anim_timer(false);
                }
            }
            Some(edge @ (Edge::Dashboard | Edge::Sidebar)) => {
                if self.hover_open == Some(edge) {
                    return;
                }
                if !self.hover_panel_open(edge) {
                    self.pulse_edge_light();
                    self.toggle_panel(edge);
                    self.render(Changes::ALL);
                }
                // A panel opened by its key also closes on leave from now on, as in Caelestia.
                self.hover_open = Some(edge);
                if self.hover_timer == 0 {
                    self.hover_timer = unsafe { SetTimer(None, 0, HOVER_CHECK_MS, None) };
                }
            }
            None => {}
        }
    }

    /// Plays the light at the pointer. Call it only as a panel opens: a strip
    /// reports every mouse move, and each pulse restarts from dark.
    fn pulse_edge_light(&mut self) {
        if let Some(glow) = self.edge_touch.as_mut() {
            let mut pt = POINT::default();
            if unsafe { GetCursorPos(&raw mut pt) }.is_ok() {
                let scale = self.services.panel.1.max(1.0);
                glow.pulse_at(pt.x, pt.y, 120.0 * scale, self.services.scheme.accent);
            }
        }
    }

    fn hover_panel_open(&self, edge: edges::Edge) -> bool {
        match edge {
            edges::Edge::Dashboard => self.dash.as_ref().is_some_and(DashboardDrawer::is_open),
            edges::Edge::Sidebar => self.sidebar.as_ref().is_some_and(SidebarDrawer::is_open),
            edges::Edge::Osd => false,
        }
    }

    fn toggle_panel(&mut self, edge: edges::Edge) {
        match edge {
            edges::Edge::Dashboard => self.toggle_dashboard(),
            edges::Edge::Sidebar => self.toggle_sidebar(),
            edges::Edge::Osd => {}
        }
    }

    /// Closes the hover-opened panel once the pointer is off it and its strip.
    fn on_hover_timer(&mut self) {
        let Some(edge) = self.hover_open.filter(|&e| self.hover_panel_open(e)) else {
            self.end_hover();
            return;
        };
        let panel = match edge {
            edges::Edge::Dashboard => self.dash.as_ref().map(DashboardDrawer::hwnd),
            edges::Edge::Sidebar => self.sidebar.as_ref().map(SidebarDrawer::hwnd),
            edges::Edge::Osd => None,
        };
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&raw mut pt) }.is_err() {
            return;
        }
        let slack = (HOVER_SLACK_DP * self.services.scale).round() as i32;
        let near = |r: RECT| {
            pt.x >= r.left - slack
                && pt.x < r.right + slack
                && pt.y >= r.top - slack
                && pt.y < r.bottom + slack
        };
        let on_panel = panel.is_some_and(|h| {
            let mut r = RECT::default();
            if unsafe { GetWindowRect(h, &raw mut r) }.is_err() {
                return false;
            }
            let pad = compose::shadow_inset(h);
            r.left += pad;
            r.top += pad;
            r.right -= pad;
            r.bottom -= pad;
            near(r)
        });
        let on_strip = self
            .edges
            .as_ref()
            .and_then(|e| e.rect(edge))
            .is_some_and(near);
        if !on_panel && !on_strip {
            self.end_hover();
            self.toggle_panel(edge);
            self.render(Changes::ALL);
        }
    }

    /// Shows new Windows notifications as Caelestia toasts and keeps them in
    /// the sidebar's history.
    fn on_toasts(&mut self) {
        let Some(rx) = self.toasts.as_ref() else {
            return;
        };
        for batch in rx.try_iter() {
            for toast in batch.events {
                notifications::push_system_notification(toast);
            }
        }
    }

    fn end_hover(&mut self) {
        self.hover_open = None;
        if self.hover_timer != 0 {
            unsafe {
                let _ = KillTimer(None, self.hover_timer);
            }
            self.hover_timer = 0;
        }
    }

    fn toggle_dashboard(&mut self) {
        self.hide_drawers_except(Drawer::Dashboard);
        if let Some(d) = self.dash.as_mut() {
            d.toggle();
            if d.is_open() {
                let shell_json = watcher::candidate_path(
                    self.params.dotfiles.caelestia_shell_json.as_deref(),
                    r".config\caelestia\shell.json",
                );
                let json = shell_json.and_then(|p| settings::read_json(&p).ok());
                weather::refresh_if_stale(json);
            }
        }
    }

    fn toggle_sidebar(&mut self) {
        self.hide_drawers_except(Drawer::Sidebar);
        if let Some(sb) = self.sidebar.as_mut() {
            sb.toggle();
        }
    }

    /// Runs the 16 ms timer only while something animates.
    fn sync_anim_timer(&mut self, bar_anim: bool) {
        let any_anim = bar_anim
            || self
                .dash
                .as_ref()
                .is_some_and(DashboardDrawer::is_animating)
            || self
                .session
                .as_ref()
                .is_some_and(SessionDrawer::is_animating)
            || self
                .window_info
                .as_ref()
                .is_some_and(WindowInfoDrawer::is_animating)
            || self.popout.as_ref().is_some_and(Popout::is_animating)
            || self.tooltip.as_ref().is_some_and(Tooltip::is_animating)
            || self
                .overview
                .as_ref()
                .is_some_and(WorkspaceOverview::is_animating)
            || self
                .focus_glide
                .as_ref()
                .is_some_and(compose::FocusGlide::is_animating)
            || self
                .sidebar
                .as_ref()
                .is_some_and(SidebarDrawer::is_animating)
            || self
                .settings
                .as_ref()
                .is_some_and(SettingsDrawer::is_animating)
            || self
                .quick_settings
                .as_ref()
                .is_some_and(QuickSettingsDrawer::is_animating)
            || self
                .notifs
                .as_ref()
                .is_some_and(NotificationStack::is_animating)
            || self
                .launcher
                .as_ref()
                .is_some_and(CaelestiaLauncher::is_animating)
            || self.vol_osd.as_ref().is_some_and(VolumeOsd::is_animating)
            || self.island.as_ref().is_some_and(Island::is_animating);
        if any_anim && self.anim_timer == 0 {
            self.anim_timer = unsafe { SetTimer(None, 0, TIMER_ANIM_MS, None) };
        } else if !any_anim && self.anim_timer != 0 {
            unsafe {
                let _ = KillTimer(None, self.anim_timer);
            }
            self.anim_timer = 0;
        }
    }

    fn on_commands(&mut self) {
        let mut changes = self.services.refresh();
        while let Ok(cmd) = self.rx.try_recv() {
            let panel = match &cmd {
                ShellMsg::ToggleLauncher => "launcher",
                ShellMsg::ToggleDashboard => "dashboard",
                ShellMsg::ToggleSession => "session",
                ShellMsg::ToggleQuickSettings => "utilities",
                ShellMsg::ToggleSidebar => "sidebar",
                _ => "",
            };
            if !self.params.details.panel_enabled(panel) {
                continue;
            }
            match cmd {
                ShellMsg::Reconfigure(next) => {
                    let dotfiles_changed = next.dotfiles != self.params.dotfiles
                        || next.watch_dotfiles != self.params.watch_dotfiles;
                    if next.dotfiles != self.params.dotfiles {
                        self.watcher.reset();
                    }
                    self.params = *next;
                    sync_module_settings(&self.params);
                    backdrop::set_look(self.params.transparency);
                    dwrite::set_fonts(self.params.fonts.as_ref());
                    space::set_scale(self.params.space_scale);
                    let _ = self.services.refresh();
                    self.sync_mic_watch();
                    self.sync_net_watch();
                    self.sync_link_watch();
                    self.sync_now_playing();
                    if dotfiles_changed {
                        self.sync_dir_watcher();
                    }
                }
                ShellMsg::ToggleLauncher => {
                    self.hide_drawers_except(Drawer::Launcher);
                    self.services.follow_pointer();
                    let (left, bottom) = (self.left_inset_dp(), self.launcher_bottom_dp());
                    let s = &self.services;
                    if let Some(l) = self.launcher.as_mut() {
                        l.set_user_actions(&self.params.launcher_actions);
                        l.set_folders(&self.params.launcher_folders);
                        l.set_size(self.params.launcher_size);
                        let details = &self.params.details;
                        l.set_app_lists(&details.hidden_apps, &details.favourite_apps);
                        if l.toggle() {
                            l.present(s.panel.0, s.panel.1, left, bottom, s.scheme, true);
                        }
                    }
                }
                ShellMsg::OpenClipboard { delete } => {
                    self.hide_drawers_except(Drawer::Launcher);
                    self.services.follow_pointer();
                    let (left, bottom) = (self.left_inset_dp(), self.launcher_bottom_dp());
                    let s = &self.services;
                    if let Some(l) = self.launcher.as_mut() {
                        l.set_user_actions(&self.params.launcher_actions);
                        l.set_folders(&self.params.launcher_folders);
                        l.set_size(self.params.launcher_size);
                        let details = &self.params.details;
                        l.set_app_lists(&details.hidden_apps, &details.favourite_apps);
                        l.open_with_query(if delete { ">clip -d " } else { ">clip " });
                        l.present(s.panel.0, s.panel.1, left, bottom, s.scheme, true);
                    }
                }
                ShellMsg::ToggleOverview => {
                    self.hide_drawers_except(Drawer::Overview);
                    self.services.follow_pointer();
                    let left = self.left_inset_dp();
                    let s = &self.services;
                    if let Some(ov) = self.overview.as_mut() {
                        if ov.toggle() {
                            ov.present(s.panel.0, s.panel.1, left, s.scheme, true);
                        }
                    }
                }
                ShellMsg::StartColorPicker => {
                    let tid = self.thread_id;
                    self.color_picker = ColorPicker::start(move |ev| {
                        if let Ok(mut q) = PICKER_QUEUE.lock() {
                            q.push(ev);
                        }
                        unsafe {
                            let _ = PostThreadMessageW(tid, MSG_PICKER_EVENT, WPARAM(0), LPARAM(0));
                        }
                    });
                }
                ShellMsg::StartTimer { seconds, label } => {
                    self.active_timer = Some((Instant::now(), seconds, label.clone()));
                    TIMER_ACTIVE.store(true, Ordering::Relaxed);
                    self.sync_island();
                    self.sync_anim_timer(false);
                }
                ShellMsg::StopTimer => {
                    self.active_timer = None;
                    TIMER_ACTIVE.store(false, Ordering::Relaxed);
                    self.sync_island();
                    self.sync_anim_timer(false);
                }
                ShellMsg::ToggleAutoLightDark => {
                    let paths = crate::paths::RuntimePaths::current();
                    if let Some(cfg_path) = paths.config_path()
                        && let Ok(mut cfg) = load_config(&cfg_path)
                    {
                        cfg.island.wm.auto_light_dark = !cfg.island.wm.auto_light_dark;
                        let on = cfg.island.wm.auto_light_dark;
                        self.params.auto_light_dark = on;
                        let _ = save_config_atomic(&cfg_path, &cfg);
                        if on {
                            let light = termielle_platform::win_util::apps_use_light_theme();
                            self.last_light_theme = light;
                            std::thread::spawn(move || theming::sync_system_light_dark(light));
                        }
                        push_notification(
                            "Auto Light/Dark",
                            if on {
                                "Following Windows theme"
                            } else {
                                "Disabled (manual theme)"
                            },
                        );
                    }
                }
                ShellMsg::FocusGlide {
                    from,
                    to,
                    radius_dp,
                    thickness_dp,
                } => {
                    if !self.suppressed()
                        && let Some(glide) = self.focus_glide.as_mut()
                    {
                        let scale = self.services.scale.max(1.0);
                        glide.glide(
                            from,
                            to,
                            radius_dp as f32 * scale,
                            (thickness_dp.max(2) as f32) * scale,
                            self.services.scheme.accent,
                        );
                        self.sync_anim_timer(false);
                    }
                }
                ShellMsg::ToggleDashboard => {
                    // Opened by its key, it stays until closed the same way.
                    self.end_hover();
                    self.toggle_dashboard();
                }
                ShellMsg::ToggleSession => {
                    self.hide_drawers_except(Drawer::Session);
                    if let Some(s) = self.session.as_mut() {
                        s.toggle();
                    }
                }
                ShellMsg::ToggleQuickSettings => {
                    self.hide_drawers_except(Drawer::QuickSettings);
                    if let Some(q) = self.quick_settings.as_mut() {
                        q.toggle();
                    }
                }
                ShellMsg::ToggleWindowInfo => {
                    self.hide_drawers_except(Drawer::WindowInfo);
                    if let Some(w) = self.window_info.as_mut() {
                        w.toggle();
                    }
                }
                ShellMsg::ToggleSidebar => {
                    self.end_hover();
                    self.toggle_sidebar();
                }
                ShellMsg::CheckStatus => self.check_status(),
                ShellMsg::SessionVisible(visible) => {
                    if self.session_visible != visible {
                        self.session_visible = visible;
                        if visible {
                            if self.slow_timer == 0 {
                                self.slow_timer = unsafe { SetTimer(None, 0, TIMER_SLOW_MS, None) };
                            }
                        } else {
                            if self.slow_timer != 0 {
                                unsafe {
                                    let _ = KillTimer(None, self.slow_timer);
                                }
                                self.slow_timer = 0;
                            }
                            if self.character_timer != 0 {
                                unsafe {
                                    let _ = KillTimer(None, self.character_timer);
                                }
                                self.character_timer = 0;
                            }
                            self.sync_live_wallpaper();
                        }
                    }
                }
                ShellMsg::Brightness(level) => {
                    if self.params.details.osd_brightness {
                        self.brightness = Some(level);
                        self.show_volume_osd();
                    }
                    self.sync_anim_timer(false);
                }
                ShellMsg::WallpaperChanged => {
                    if let Some(path) = crate::theme::wallpaper::current_wallpaper_path() {
                        let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
                        let seen = self.wallpaper_seen.replace((path, modified));
                        if seen.is_some() && seen != self.wallpaper_seen {
                            theming::spawn_wallpaper_changed();
                        }
                    }
                    let _ = backdrop::refresh_wallpaper();
                    let light = termielle_platform::win_util::apps_use_light_theme();
                    if self.params.auto_light_dark && light != self.last_light_theme {
                        self.last_light_theme = light;
                        std::thread::spawn(move || theming::sync_system_light_dark(light));
                    }
                    changes |= Changes::SCHEME;
                }
                ShellMsg::ToggleSettings => {
                    self.hide_drawers_except(Drawer::Settings);
                    let path = watcher::candidate_path(
                        self.params.dotfiles.caelestia_shell_json.as_deref(),
                        r".config\caelestia\shell.json",
                    );
                    if let Some(st) = self.settings.as_mut() {
                        st.toggle(path);
                    }
                }
            }
        }
        if self.session_visible {
            self.render(changes | Changes::ALL);
        }
    }

    fn hide_launcher(&mut self) {
        if let Some(l) = self.launcher.as_mut() {
            l.hide(false);
        }
    }

    /// Opens the pop-out of the hovered bar item, or starts the hide delay
    /// once neither that item nor the pop-out has the pointer.
    fn sync_popout(&mut self) {
        let anchor = if self.suppressed() {
            None
        } else {
            self.bar_popout_anchor()
        };
        // A bar on another monitor moves the pop-out there, unless a drawer is open.
        if anchor.is_some() && !self.drawer_open() {
            self.services.follow_pointer();
        }
        let thread_id = self.thread_id;
        let Some(p) = self.popout.as_mut() else {
            return;
        };
        let keep = anchor.is_some() || p.pointer_inside();
        let changed = anchor.is_some_and(|(kind, y)| p.show(kind, y, thread_id));
        let open = p.is_open();
        if keep || !open {
            self.stop_popout_timer();
        } else if self.popout_timer == 0 {
            self.popout_timer = unsafe { SetTimer(None, 0, POPOUT_HIDE_MS, None) };
        }
        if changed {
            self.repaint(Changes::POPOUT);
        }
    }

    fn stop_popout_timer(&mut self) {
        if self.popout_timer != 0 {
            unsafe {
                let _ = KillTimer(None, self.popout_timer);
            }
            self.popout_timer = 0;
        }
    }

    fn on_popout_timer(&mut self) {
        self.stop_popout_timer();
        let hovered = self.bar_popout_anchor().is_some();
        if let Some(p) = self.popout.as_mut() {
            if !hovered && !p.pointer_inside() {
                p.close();
            }
        }
        self.sync_anim_timer(false);
    }

    /// Opening one drawer closes the others, and any bar pop-out, at once.
    fn hide_drawers_except(&mut self, keep: Drawer) {
        if let Some(p) = self.popout.as_mut() {
            p.hide();
        }
        self.stop_tooltip_timer();
        if let Some(tt) = self.tooltip.as_mut() {
            tt.hide();
        }
        if keep != Drawer::Launcher {
            self.hide_launcher();
        }
        if keep != Drawer::Overview
            && let Some(ov) = self.overview.as_mut()
        {
            ov.hide_immediate();
        }
        if keep != Drawer::Dashboard {
            if let Some(d) = self.dash.as_mut() {
                d.hide();
            }
        }
        if keep != Drawer::Session {
            if let Some(s) = self.session.as_mut() {
                s.hide();
            }
        }
        if keep != Drawer::QuickSettings {
            if let Some(q) = self.quick_settings.as_mut() {
                q.hide();
            }
        }
        if keep != Drawer::WindowInfo {
            if let Some(w) = self.window_info.as_mut() {
                w.hide();
            }
        }
        if keep != Drawer::Sidebar {
            if let Some(sb) = self.sidebar.as_mut() {
                sb.hide();
            }
        }
        if keep != Drawer::Settings {
            if let Some(st) = self.settings.as_mut() {
                st.hide();
            }
        }
    }

    fn on_volume_changed(&mut self) {
        // Follows a new default device; a no-op otherwise.
        if let Ok(Some(name)) = watch_volume(&mut self.volume_watcher, self.volume_notify.clone()) {
            self.peak_meter.reset();
            if self.params.status_toasts.audio_output {
                notifications::push_status_toast("Audio output changed", name);
            }
        }
        let changes = self.services.refresh_volume();
        if changes.any(Changes::VOLUME) {
            if self.volume_bubble.1.on_volume(Instant::now()) && !game_mode() && !self.suppressed()
            {
                bubble::hide_bubble(self.volume_bubble.0);
            }
            self.show_volume_osd();
            self.render(changes);
        }
    }

    /// Shows the visualiser in the strip above the screen's bottom edge, as
    /// `background.visualiser` asks: with `autoHide`, only while the workspace
    /// has no tiled windows to cover.
    fn sync_visualiser(&mut self, left_dp: i32, edge_dp: i32) {
        let v = self.params.visualiser;
        if !v.enabled {
            self.visualiser = None;
            return;
        }
        let s = &self.services;
        let covered = v.auto_hide && {
            let shown = wm::latest_monitors()
                .iter()
                .find(|m| m.primary)
                .map_or(s.wm.active_workspace, |m| m.active_workspace);
            wm::latest_clients()
                .iter()
                .any(|c| !c.floating && c.special_workspace.is_none() && c.workspace_id == shown)
        };
        let vis = self
            .visualiser
            .get_or_insert_with(visualiser::Visualiser::new);
        if covered {
            vis.set(None);
            return;
        }
        let px = |dp: i32| (dp as f32 * s.scale).round() as i32;
        let m = s.monitor;
        let bottom = m.bottom - px(edge_dp);
        let rect = RECT {
            left: m.left + px(left_dp) + px(edge_dp),
            top: bottom - (m.bottom - m.top) * 35 / 100,
            right: m.right - px(edge_dp),
            bottom,
        };
        vis.set(Some(visualiser::Placement {
            rect,
            bars: v.bars,
            center_gap: v.center_gap,
            color: s.scheme.primary,
        }));
    }

    /// Plays the moving wallpaper while plugged in and some monitor shows its
    /// desktop.
    fn sync_live_wallpaper(&mut self) {
        let s = &self.services;
        let on_battery = s.system.battery.is_some() && !s.system.charging;
        let clients = wm::latest_clients();
        let busy = |workspace: u8| {
            clients.iter().any(|c| {
                !c.floating && c.special_workspace.is_none() && c.workspace_id == workspace
            })
        };
        let shown = wm::latest_monitors();
        let covered = !self.session_visible
            || s.fullscreen
            || if shown.is_empty() {
                busy(s.wm.active_workspace)
            } else {
                shown.iter().all(|m| busy(m.active_workspace))
            };
        let p = &self.params;
        let left = self.left_inset_dp();
        let (thickness, rounding) = if p.outer_frame {
            (p.frame_thickness, p.frame_rounding)
        } else {
            (0, 0)
        };
        let screens: Vec<Screen> = std::iter::once((s.monitor, s.scale))
            .chain(s.others.iter().map(|m| (m.rect, m.scale)))
            .map(|(monitor, scale)| {
                // Solid panels hide what is behind them, so nothing to blur.
                let (left, thickness, rounding) = if backdrop::is_on() {
                    (left, thickness, rounding)
                } else {
                    (0, 0, 0)
                };
                let (opening, radius) = frame::opening(monitor, scale, left, thickness, rounding);
                Screen {
                    monitor,
                    opening,
                    radius: radius as i32,
                }
            })
            .collect();
        self.live
            .sync(!on_battery && !game_mode(), covered, &screens);
        backdrop::set_live(self.live.picture(), self.live.is_behind());
    }

    /// Starts or stops following the microphone, as `osd.enableMicrophone`
    /// asks; nothing is watched while it is off.
    fn sync_mic_watch(&mut self) {
        if !self.params.osd_microphone {
            self.mic_watcher = None;
            self.mic = None;
            return;
        }
        // Follows a new default microphone; a no-op otherwise.
        match watch_mic(&mut self.mic_watcher, self.mic_notify.clone()) {
            Ok(Some(name)) if self.params.status_toasts.audio_input => {
                notifications::push_status_toast("Audio input changed", name);
            }
            Ok(_) => {}
            Err(error) => eprintln!("microphone change events unavailable: {error}"),
        }
        self.mic = crate::bar::volume::try_query_mic().ok();
    }

    /// Follows network interfaces while the VPN toast is on.
    fn sync_net_watch(&mut self) {
        if !self.params.status_toasts.vpn {
            self.net_watcher = None;
            return;
        }
        if self.net_watcher.is_none() {
            self.net_watcher = vpn::NetWatcher::start(self.thread_id);
            self.vpn = vpn::active_vpn();
        }
    }

    /// Follows Wi-Fi, LAN and offline while the bar shows the network icon.
    fn sync_link_watch(&mut self) {
        if !self.params.status_icons.network {
            self.link_watcher = None;
            return;
        }
        if self.link_watcher.is_none() {
            let thread_id = self.thread_id;
            let started = link::LinkWatcher::start(move || unsafe {
                let _ = PostThreadMessageW(thread_id, MSG_LINK_CHANGED, WPARAM(0), LPARAM(0));
            });
            match started {
                Ok(watcher) => self.link_watcher = Some(watcher),
                Err(error) => eprintln!("network link thread: {error}"),
            }
        }
    }

    fn network_link(&self) -> link::NetworkLink {
        self.link_watcher
            .as_ref()
            .map(link::LinkWatcher::link)
            .unwrap_or_default()
    }

    /// Follows track changes while the now-playing toast is on.
    fn sync_now_playing(&mut self) {
        let toast = self.params.status_toasts.now_playing;
        let Ok(mut slot) = self.now_playing.lock() else {
            return;
        };
        if !toast && !self.island_on() {
            *slot = None;
            return;
        }
        if let Some(watch) = slot.as_ref() {
            watch.set_toast(toast);
            return;
        }
        drop(slot);
        let target = Arc::clone(&self.now_playing);
        let _ = std::thread::Builder::new()
            .name("caelestia-now-playing".into())
            .spawn(move || {
                let _apartment = crate::apartment::Apartment::new(
                    windows::Win32::System::WinRT::RO_INIT_MULTITHREADED,
                );
                let started = now_playing::NowPlaying::start(toast);
                if let Ok(mut slot) = target.lock() {
                    if slot.is_none() {
                        *slot = started;
                    }
                }
            });
    }

    fn on_net_changed(&mut self) {
        if self.net_watcher.is_none() {
            return;
        }
        let now = vpn::active_vpn();
        if now != self.vpn {
            match (&self.vpn, &now) {
                (_, Some(name)) => notifications::push_status_toast("VPN connected", name.clone()),
                (Some(name), None) => {
                    notifications::push_status_toast("VPN disconnected", name.clone())
                }
                (None, None) => {}
            }
            self.vpn = now;
        }
    }

    fn on_mic_changed(&mut self) {
        let before = self.mic;
        self.sync_mic_watch();
        if self.mic.is_some() && self.mic != before {
            self.show_volume_osd();
        }
    }

    /// Opens the volume pill and (re)starts its hold time.
    fn show_volume_osd(&mut self) {
        if !self.params.details.panel_enabled("osd") {
            return;
        }
        if !self.panel_open {
            self.services.follow_pointer();
        }
        if self.island_on() {
            let now = (self.services.volume, self.mic, self.brightness);
            let level = island::changed_level(self.island_levels, now);
            self.island_levels = now;
            if let Some(i) = self.island.as_mut() {
                i.set_level(level);
            }
            if let Some(o) = self.vol_osd.as_mut() {
                o.hide();
            }
            self.sync_island();
            // Passing the running id restarts the hold time.
            self.osd_timer =
                unsafe { SetTimer(None, self.osd_timer, self.params.details.osd_hold_ms, None) };
            return;
        }
        let right = self.edge_offset_dp();
        let s = &self.services;
        let (Some(osd), Some(vol)) = (self.vol_osd.as_mut(), s.volume) else {
            return;
        };
        osd.show(
            vol,
            self.mic,
            self.brightness,
            s.panel.0,
            s.panel.1,
            right,
            s.scheme,
        );
        // Passing the running id restarts the hold time.
        self.osd_timer =
            unsafe { SetTimer(None, self.osd_timer, self.params.details.osd_hold_ms, None) };
    }

    fn on_notification_input(&mut self) {
        let (popups, suppressed, edge) =
            (!self.island_on(), self.suppressed(), self.edge_offset_dp());
        let s = &self.services;
        if let Some(n) = self.notifs.as_mut() {
            let mut dirty = false;
            for ev in drain_notif_events() {
                dirty |= n.handle_event(ev);
            }
            if dirty {
                n.poll_and_render(
                    popups, suppressed, s.panel.0, s.panel.1, edge, s.scheme, true,
                );
            }
        }
        self.sync_anim_timer(false);
    }

    fn on_launcher_input(&mut self) {
        let (left, bottom) = (self.left_inset_dp(), self.launcher_bottom_dp());
        let s = &self.services;
        let mut pending_launch = None;
        if let Some(l) = self.launcher.as_mut() {
            let mut dirty = launcher::take_thumbs_ready();
            dirty |= l.take_file_results();
            for ev in drain_launcher_events() {
                dirty |= l.handle_event(ev);
            }
            pending_launch = l.take_pending_launch();
            if dirty && l.is_visible() {
                l.present(s.panel.0, s.panel.1, left, bottom, s.scheme, false);
            }
        }
        if let Some(before) = pending_launch {
            self.begin_launch_handoff(before);
        }
        self.sync_anim_timer(false);
    }

    fn begin_launch_handoff(&mut self, before: Option<HWND>) {
        self.launch_handoff = Some(LaunchHandoff {
            known: snapshot_visible_windows(),
            before,
            deadline: Instant::now() + Duration::from_millis(LAUNCH_HANDOFF_MS as u64),
        });
        LAUNCH_HANDOFF_ACTIVE.store(true, Ordering::Relaxed);
        self.launch_timer = unsafe { SetTimer(None, self.launch_timer, LAUNCH_HANDOFF_MS, None) };
    }

    fn cancel_launch_handoff(&mut self) {
        self.launch_handoff = None;
        LAUNCH_HANDOFF_ACTIVE.store(false, Ordering::Relaxed);
        if self.launch_timer != 0 {
            unsafe {
                let _ = KillTimer(None, self.launch_timer);
            }
            self.launch_timer = 0;
        }
    }

    fn on_launch_timer(&mut self) {
        let before = self.launch_handoff.as_ref().and_then(|h| h.before);
        self.cancel_launch_handoff();
        let fg = unsafe { GetForegroundWindow() };
        let own_pid = unsafe { GetCurrentProcessId() };
        let mut fg_pid = 0u32;
        if !fg.is_invalid() {
            unsafe { GetWindowThreadProcessId(fg, Some(&raw mut fg_pid)) };
        }
        if (fg.is_invalid() || fg_pid == own_pid)
            && let Some(prev) = before
            && unsafe { IsWindow(Some(prev)).as_bool() && IsWindowVisible(prev).as_bool() }
        {
            let _ = crate::runtime::layered::force_foreground(prev);
        }
    }

    fn on_slow_tick(&mut self) {
        self.slow_ticks = self.slow_ticks.wrapping_add(1);
        if self.slow_ticks % DOTFILE_CHECK_TICKS == 0 {
            if self.dir_watcher.is_none() {
                self.check_dotfiles();
            }
            self.live.check_files(self.services.clock.hour);
        }
        if let Some(clear_at) = self.swatch_clear_at
            && Instant::now() >= clear_at
        {
            self.swatch_clear_at = None;
            if let Some(i) = self.island.as_mut() {
                i.set_swatch(None);
            }
        }
        if let Some((started, total, ref label)) = self.active_timer {
            let elapsed = started.elapsed().as_secs();
            if elapsed >= total {
                let done_label = label.clone();
                self.active_timer = None;
                TIMER_ACTIVE.store(false, Ordering::Relaxed);
                if let Some(i) = self.island.as_mut() {
                    i.set_timer(None);
                    i.hop();
                }
                push_notification("Timer Finished", done_label);
            }
        }
        self.repaint(Changes::TICK);
        self.check_status();
    }

    fn bar_tooltip_anchor(&self) -> Option<(String, i32)> {
        if self.suppressed() || self.any_panel_open() || self.bar_popout_anchor().is_some() {
            return None;
        }
        let c = self.services.clock;
        let date = format!("{:04}-{:02}-{:02}", c.year, c.month, c.day);
        self.vbar
            .iter()
            .chain(self.others.iter().map(|m| &m.bar))
            .find_map(|b| b.tooltip_anchor(&self.services.wm, &date))
    }

    fn stop_tooltip_timer(&mut self) {
        if self.tooltip_timer != 0 {
            unsafe {
                let _ = KillTimer(None, self.tooltip_timer);
            }
            self.tooltip_timer = 0;
        }
    }

    fn sync_tooltip(&mut self) {
        if self.bar_tooltip_anchor().is_some() {
            if self.tooltip_timer == 0 && !self.tooltip.as_ref().is_some_and(Tooltip::is_open) {
                self.tooltip_timer = unsafe { SetTimer(None, 0, TOOLTIP_DELAY_MS, None) };
            } else if self.tooltip.as_ref().is_some_and(Tooltip::is_open) {
                self.on_tooltip_timer();
            }
        } else {
            self.stop_tooltip_timer();
            if let Some(tt) = self.tooltip.as_mut()
                && tt.is_open()
            {
                tt.close();
                self.sync_anim_timer(false);
            }
        }
    }

    fn on_tooltip_timer(&mut self) {
        self.stop_tooltip_timer();
        let Some((text, anchor_y)) = self.bar_tooltip_anchor() else {
            if let Some(tt) = self.tooltip.as_mut() {
                tt.close();
            }
            return;
        };
        let left = self.left_inset_dp();
        let s = &self.services;
        if let Some(tt) = self.tooltip.as_mut() {
            if tt.show(text, anchor_y) {
                tt.render(s.panel.0, s.panel.1, left, s.scheme);
            }
        }
        self.sync_anim_timer(false);
    }

    fn on_glow_timer(&mut self) {
        let playing = self.island.as_ref().is_some_and(Island::is_playing);
        if !playing {
            if self.glow_timer != 0 {
                unsafe {
                    let _ = KillTimer(None, self.glow_timer);
                }
                self.glow_timer = 0;
            }
            self.peak_meter.reset();
            if let Some(i) = self.island.as_mut() {
                i.set_audio_energy(0.0);
            }
            return;
        }
        let peak = self.peak_meter.peak().unwrap_or(0.0);
        if let Some(i) = self.island.as_mut() {
            i.set_audio_energy(peak);
        }
    }

    fn on_privacy_changed(&mut self) {
        let Some(state) = PRIVACY_LATEST.lock().ok().and_then(|mut s| s.take()) else {
            return;
        };
        self.privacy_state = state.clone();
        let others = self.others.iter_mut().map(|c| &mut c.bar);
        for bar in self.vbar.iter_mut().chain(others) {
            bar.set_privacy(state.clone());
        }
        self.repaint(Changes::ALL);
    }

    fn on_picker_events(&mut self) {
        let events: Vec<PickerEvent> = PICKER_QUEUE
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        for ev in events {
            match ev {
                PickerEvent::Move { bgra, .. } => {
                    self.swatch_clear_at = None;
                    if let Some(i) = self.island.as_mut() {
                        i.set_swatch(Some((bgra, format_hex(bgra), true)));
                    }
                }
                PickerEvent::Picked { bgra, .. } => {
                    let hex = format_hex(bgra);
                    let _ = ClipboardHistory::write_text(&hex);
                    self.color_picker = None;
                    self.swatch_clear_at = Some(Instant::now() + Duration::from_millis(2200));
                    if let Some(i) = self.island.as_mut() {
                        i.set_swatch(Some((bgra, hex.clone(), false)));
                    }
                    push_notification("Color Copied", hex);
                }
                PickerEvent::Cancelled => {
                    self.color_picker = None;
                    self.swatch_clear_at = None;
                    if let Some(i) = self.island.as_mut() {
                        i.set_swatch(None);
                    }
                }
            }
        }
        self.sync_island();
        self.sync_anim_timer(false);
    }

    fn on_overview_input(&mut self) {
        let left = self.left_inset_dp();
        let s = &self.services;
        if let Some(ov) = self.overview.as_mut() {
            let mut dirty = false;
            for ev in drain_overview_events() {
                dirty |= ov.handle_event(ev);
            }
            if dirty && ov.is_visible() {
                ov.present(s.panel.0, s.panel.1, left, s.scheme, false);
            }
        }
        self.sync_anim_timer(false);
    }

    /// Starts or refreshes the kernel directory watcher for dotfiles, seeding
    /// the initial fingerprint baseline so existing files do not trigger reload.
    fn sync_dir_watcher(&mut self) {
        self.dir_watcher = None;
        if !self.params.watch_dotfiles {
            return;
        }
        let _ = self.watcher.poll_changed(&self.params.dotfiles);
        let dirs = watcher::watched_dirs(&self.params.dotfiles);
        let tid = self.thread_id;
        self.dir_watcher = watcher::DirChangeWatcher::start(dirs, move || unsafe {
            let _ = PostThreadMessageW(tid, MSG_DOTFILES_CHANGED, WPARAM(0), LPARAM(0));
        });
    }

    /// Picks up edited dotfiles when signaled by `dir_watcher` (or fallback poll).
    /// System wallpaper and theme changes arrive via `WM_SETTINGCHANGE`.
    fn check_dotfiles(&mut self) {
        if self.params.watch_dotfiles {
            let changed = self.watcher.poll_changed(&self.params.dotfiles);
            if changed.config {
                hot_reload_dotfiles();
            }
            if changed.scheme {
                if let Err(error) = theming::adopt_scheme_file() {
                    push_notification("Theme Not Applied", error);
                }
            }
            if changed.wallpaper {
                theming::spawn_apply_wallpaper_file();
            }
        }
    }

    /// Shows a status toast for each lock key or charger change since the
    /// last look.
    fn check_status(&mut self) {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CAPITAL, VK_NUMLOCK};
        let lock_on = |vk: u16| unsafe { GetKeyState(i32::from(vk)) } & 1 != 0;
        let stats = self.services.system;
        let now = StatusState {
            caps: lock_on(VK_CAPITAL.0),
            num: lock_on(VK_NUMLOCK.0),
            charging: stats.battery.map(|level| (stats.charging, level)),
            layout: focused_layout(),
        };
        if let Some(prev) = self.status {
            for (title, body) in status_toasts(prev, now, self.params.status_toasts) {
                notifications::push_status_toast(title, body);
            }
        }
        if let Some(warning) =
            battery_warning(self.status, now, &self.params.details.battery_warnings)
        {
            notifications::push_status_toast(&warning.title, warning.message.clone());
        }
        let locks_changed = self
            .status
            .is_none_or(|p| (p.caps, p.num) != (now.caps, now.num));
        self.status = Some(now);
        if locks_changed {
            let others = self.others.iter_mut().map(|c| &mut c.bar);
            for bar in self.vbar.iter_mut().chain(others) {
                bar.set_locks(now.caps, now.num);
            }
            self.repaint(Changes::ALL);
        }
    }

    fn on_osd_timer(&mut self) {
        unsafe {
            let _ = KillTimer(None, self.osd_timer);
        }
        self.osd_timer = 0;
        if let Some(osd) = self.vol_osd.as_mut() {
            osd.expire();
        }
        if let Some(i) = self.island.as_mut() {
            i.set_level(None);
        }
        self.sync_island();
        self.sync_anim_timer(false);
    }

    /// 60 Hz: steps drawer slides and fades without redrawing them, and
    /// redraws the bar only while its workspace pills morph.
    fn on_anim_tick(&mut self) {
        let mut any_anim = false;
        if let Some(d) = self.dash.as_mut() {
            any_anim |= d.step_anim();
        }
        if let Some(s) = self.session.as_mut() {
            any_anim |= s.step_anim();
        }
        if let Some(w) = self.window_info.as_mut() {
            any_anim |= w.step_anim();
        }
        if let Some(p) = self.popout.as_mut() {
            any_anim |= p.step_anim();
        }
        if let Some(tt) = self.tooltip.as_mut() {
            any_anim |= tt.step_anim();
        }
        if let Some(ov) = self.overview.as_mut() {
            any_anim |= ov.step_anim();
        }
        if let Some(g) = self.focus_glide.as_mut() {
            any_anim |= g.step();
        }
        if let Some(sb) = self.sidebar.as_mut() {
            any_anim |= sb.step_anim();
        }
        if let Some(st) = self.settings.as_mut() {
            any_anim |= st.step_anim();
        }
        if let Some(q) = self.quick_settings.as_mut() {
            any_anim |= q.step_anim();
        }
        if let Some(n) = self.notifs.as_mut() {
            any_anim |= n.step_anim();
        }
        if let Some(l) = self.launcher.as_mut() {
            any_anim |= l.step_anim();
        }
        if let Some(o) = self.vol_osd.as_mut() {
            any_anim |= o.step_anim();
        }
        if let Some(i) = self.island.as_mut() {
            any_anim |= i.step_anim();
        }
        let suppressed = self.suppressed();
        any_anim |= self.render_others();
        let shown = wm::latest_monitors();
        let link = self.network_link();
        let p = &self.params;
        let s = &self.services;
        if let Some(bar) = self.vbar.as_mut() {
            any_anim |= bar.render(&bar::BarInput {
                fullscreen_suppressed: suppressed,
                reserve_appbar: p.reserve_space,
                monitor: s.monitor,
                scale: s.scale,
                width_dp: p.bar_width,
                wm_snap: &monitor_view(&s.wm, shown.iter().find(|m| m.primary)),
                scheme: s.scheme,
                clock: s.clock,
                system: s.system,
                title: &s.active.title,
                icons: p.status_icons,
                bar_clock: p.bar_clock,
                link,
            });
        }
        if !any_anim && self.anim_timer != 0 {
            unsafe {
                let _ = KillTimer(None, self.anim_timer);
            }
            self.anim_timer = 0;
        }
    }

    fn shutdown(&mut self) {
        // Hands the tray back to Explorer.
        self.tray = None;
        self.privacy_monitor = None;
        self.clipboard_history = None;
        self.color_picker = None;
        self.net_watcher = None;
        self.link_watcher = None;
        if let Ok(mut slot) = self.now_playing.lock() {
            *slot = None;
        }
        self.end_hover();
        self.stop_tooltip_timer();
        if self.glow_timer != 0 {
            unsafe {
                let _ = KillTimer(None, self.glow_timer);
            }
            self.glow_timer = 0;
        }
        if self.taskbar_cover_timer != 0 {
            unsafe {
                let _ = KillTimer(None, self.taskbar_cover_timer);
            }
            self.taskbar_cover_timer = 0;
        }
        self.cancel_launch_handoff();
        self.dir_watcher = None;
        self.edges = None;
        unsafe {
            if !self.focus_hook.is_invalid() {
                let _ = UnhookWinEvent(self.focus_hook);
            }
            if !self.show_hook.is_invalid() {
                let _ = UnhookWinEvent(self.show_hook);
            }
            let _ = KillTimer(None, self.slow_timer);
            if self.osd_timer != 0 {
                let _ = KillTimer(None, self.osd_timer);
            }
            if self.anim_timer != 0 {
                let _ = KillTimer(None, self.anim_timer);
            }
            if self.popout_timer != 0 {
                let _ = KillTimer(None, self.popout_timer);
            }
        }
        if let Some(mut f) = self.outer_frame.take() {
            f.hide();
        }
        if let Some(mut b) = self.vbar.take() {
            b.hide();
        }
        for mut c in self.others.drain(..) {
            c.bar.hide();
            c.frame.hide();
        }
        if let Some(mut d) = self.dash.take() {
            d.hide();
        }
        if let Some(mut s) = self.session.take() {
            s.hide();
        }
        if let Some(mut q) = self.quick_settings.take() {
            q.hide();
        }
        if let Some(mut w) = self.window_info.take() {
            w.hide();
        }
        if let Some(mut p) = self.popout.take() {
            p.hide();
        }
        if let Some(mut tt) = self.tooltip.take() {
            tt.hide();
        }
        if let Some(mut ov) = self.overview.take() {
            ov.hide_immediate();
        }
        if let Some(mut sb) = self.sidebar.take() {
            sb.hide();
        }
        if let Some(mut st) = self.settings.take() {
            st.hide();
        }
        if let Some(mut n) = self.notifs.take() {
            n.hide();
        }
        if let Some(mut o) = self.vol_osd.take() {
            o.hide();
        }
        if let Some(mut l) = self.launcher.take() {
            l.hide_immediate();
        }
        if let Ok(mut guard) = handle_slot().lock() {
            *guard = None;
        }
        self.peak_meter.reset();
        self.volume_watcher = None;
        self.mic_watcher = None;
    }
}

/// Shortens `s` to at most `max` characters, ending in `…` when cut.
fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn hot_reload_dotfiles() {
    let paths = crate::paths::RuntimePaths::current();
    let Some(cfg_path) = paths.config_path() else {
        return;
    };
    let mut cfg = load_config(&cfg_path).unwrap_or_default();
    if let Ok(report) = dotfiles::apply_synced_dotfiles(&mut cfg) {
        if report.loaded_any() {
            let _ = save_config_atomic(&cfg_path, &cfg);
            let _ = wm::dispatch(WmCommand::Reconfigure(Box::new(cfg.island.wm.clone())));
            let _ = wm::dispatch(WmCommand::RefreshTheme);
            notify_wm_or_theme_changed();
            push_notification(
                "Dotfiles Synced",
                format!(
                    "{} keybinds · {} rules loaded",
                    report.import.keybinds.len(),
                    report.import.rules.len()
                ),
            );
        }
    }
}

struct LaunchHandoff {
    known: HashSet<isize>,
    before: Option<HWND>,
    deadline: Instant,
}

impl LaunchHandoff {
    fn should_promote(&self, hwnd: isize, now: Instant) -> bool {
        now <= self.deadline && !self.known.contains(&hwnd)
    }
}

fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    unsafe {
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
    cloaked != 0
}

fn is_promotable_window(hwnd: HWND) -> bool {
    unsafe {
        if hwnd.is_invalid()
            || !IsWindow(Some(hwnd)).as_bool()
            || !IsWindowVisible(hwnd).as_bool()
            || GetAncestor(hwnd, GA_ROOT) != hwnd
            || is_window_cloaked(hwnd)
        {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&raw mut pid));
        if pid == 0 || pid == GetCurrentProcessId() {
            return false;
        }
        let ex = WINDOW_EX_STYLE(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32);
        if ex.contains(WS_EX_TRANSPARENT | WS_EX_LAYERED) || ex.contains(WS_EX_NOACTIVATE) {
            return false;
        }
        if ex.contains(WS_EX_TOOLWINDOW) && !ex.contains(WS_EX_APPWINDOW) {
            return false;
        }
        let mut buf = [0u16; 64];
        let len = GetClassNameW(hwnd, &mut buf).max(0) as usize;
        !matches!(
            String::from_utf16_lossy(&buf[..len]).as_str(),
            "Progman"
                | "WorkerW"
                | "Shell_TrayWnd"
                | "Shell_SecondaryTrayWnd"
                | "XamlExplorerHostIslandWindow"
        )
    }
}

fn snapshot_visible_windows() -> HashSet<isize> {
    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        if is_promotable_window(hwnd) {
            // SAFETY: `lparam` points to the stack `HashSet<isize>` for the duration of `EnumWindows`.
            unsafe {
                (*(lparam.0 as *mut HashSet<isize>)).insert(hwnd.0 as isize);
            }
        }
        true.into()
    }
    let mut set = HashSet::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&raw mut set as isize));
    }
    set
}

/// Another app window took focus: refresh the title and fullscreen state now
/// instead of on the next tick.
unsafe extern "system" fn on_foreground(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: windows::Win32::Foundation::HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    unsafe {
        let _ = PostThreadMessageW(GetCurrentThreadId(), MSG_FOREGROUND, WPARAM(0), LPARAM(0));
    }
}

unsafe extern "system" fn on_object_show(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: windows::Win32::Foundation::HWND,
    object: i32,
    child: i32,
    _thread: u32,
    _time: u32,
) {
    if object != OBJID_WINDOW.0 || child != 0 || hwnd.is_invalid() {
        return;
    }
    if crate::bar::appbar::is_explorer_taskbar_window(hwnd) {
        unsafe {
            let _ = PostThreadMessageW(
                GetCurrentThreadId(),
                MSG_TASKBAR_SHOWN,
                WPARAM(hwnd.0 as usize),
                LPARAM(0),
            );
        }
        return;
    }
    if bubble::is_explorer_bubble(hwnd) {
        unsafe {
            let _ = PostThreadMessageW(
                GetCurrentThreadId(),
                MSG_BUBBLE_SHOWN,
                WPARAM(hwnd.0 as usize),
                LPARAM(0),
            );
        }
        return;
    }
    if LAUNCH_HANDOFF_ACTIVE.load(Ordering::Relaxed) && is_promotable_window(hwnd) {
        unsafe {
            let _ = PostThreadMessageW(
                GetCurrentThreadId(),
                MSG_LAUNCH_WINDOW,
                WPARAM(hwnd.0 as usize),
                LPARAM(0),
            );
        }
    }
}

#[cfg(test)]
mod status_tests {
    use super::{MonitorId, MonitorSnapshot, StatusState, WmSnapshot, monitor_view, status_toasts};
    use termielle_wm::dotfiles::StatusToasts;

    #[test]
    fn each_bar_shows_its_own_monitors_workspace() {
        use termielle_wm::snapshot::WorkspaceInfo;
        let ws = |id, active| WorkspaceInfo {
            id,
            active,
            occupied: false,
            window_count: 0,
            layout: termielle_wm::snapshot::LayoutMode::default(),
        };
        let wm = WmSnapshot {
            active_workspace: 2,
            workspaces: vec![ws(1, false), ws(2, true)],
            active_special_workspace: Some("special".into()),
            ..Default::default()
        };
        let monitor = |active_workspace, focused| MonitorSnapshot {
            id: MonitorId(1),
            primary: true,
            focused,
            active_workspace,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let left = monitor_view(&wm, Some(&monitor(1, false)));
        assert_eq!(left.active_workspace, 1);
        assert_eq!(
            left.workspaces
                .iter()
                .filter(|w| w.active)
                .map(|w| w.id)
                .collect::<Vec<_>>(),
            [1]
        );
        assert_eq!(
            left.active_special_workspace, None,
            "the scratchpad shows on the focused monitor only"
        );
        let right = monitor_view(&wm, Some(&monitor(2, true)));
        assert_eq!(right.active_special_workspace.as_deref(), Some("special"));
        assert_eq!(monitor_view(&wm, None), wm, "unknown monitor: shown as is");
    }

    #[test]
    fn game_mode_drops_gaps_rounding_and_animations_only_while_on() {
        let mut island = termielle_core::IslandConfig::default();
        island.wm.gaps_in = 5;
        island.wm.gaps_out = 10;
        island.wm.frame_rounding = 25;
        assert_eq!(
            super::with_game_mode(&island).wm.gaps_out,
            10,
            "off: config as is"
        );
        super::GAME_MODE.store(true, std::sync::atomic::Ordering::Relaxed);
        let game = super::with_game_mode(&island).into_owned();
        super::GAME_MODE.store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            (
                game.wm.gaps_in,
                game.wm.gaps_out,
                game.wm.frame_rounding,
                game.wm.border_radius
            ),
            (0, 0, 0, 0)
        );
        assert!(game.wm.minimal_animations);
        assert_eq!(
            super::with_game_mode(&island).wm.gaps_out,
            10,
            "restored when off"
        );
    }

    #[test]
    fn toasts_name_each_change_and_respect_the_switches() {
        let base = StatusState {
            caps: false,
            num: true,
            charging: Some((false, 40)),
            layout: 0x0409,
        };
        let all = StatusToasts::default();
        assert!(status_toasts(base, base, all).is_empty());
        let now = StatusState {
            caps: true,
            num: false,
            charging: Some((true, 41)),
            layout: 0x0407,
        };
        let got = status_toasts(base, now, all);
        assert_eq!(
            got,
            vec![
                ("Caps Lock", "On".to_string()),
                ("Num Lock", "Off".to_string()),
                ("Charger plugged in", "Battery at 41%".to_string()),
                ("Keyboard layout changed", "German (Germany)".to_string()),
            ]
        );
        let caps_only = StatusToasts {
            charging: false,
            num_lock: false,
            kb_layout: false,
            ..all
        };
        assert_eq!(status_toasts(base, now, caps_only).len(), 1);
        let desktop = StatusState {
            charging: None,
            ..base
        };
        assert!(
            status_toasts(
                desktop,
                StatusState {
                    charging: None,
                    ..base
                },
                all
            )
            .is_empty()
        );
        // An unknown layout (no focused window) is no change.
        assert!(status_toasts(base, StatusState { layout: 0, ..base }, all).is_empty());
    }

    #[test]
    fn each_battery_warning_shows_once_on_the_way_down() {
        let levels = [5, 20].map(|level| termielle_wm::dotfiles::BatteryWarning {
            level,
            title: String::new(),
            message: String::new(),
        });
        let at = |plugged, level| StatusState {
            caps: false,
            num: false,
            charging: Some((plugged, level)),
            layout: 0,
        };
        let warned = |prev, now| super::battery_warning(prev, now, &levels).map(|w| w.level);
        assert_eq!(warned(Some(at(false, 21)), at(false, 20)), Some(20));
        assert_eq!(warned(Some(at(false, 20)), at(false, 19)), None);
        assert_eq!(warned(Some(at(false, 30)), at(false, 4)), Some(5));
        assert_eq!(warned(Some(at(true, 15)), at(false, 15)), Some(20));
        assert_eq!(warned(Some(at(false, 21)), at(true, 20)), None);
        assert_eq!(warned(None, at(false, 12)), Some(20), "low at the start");
    }

    #[test]
    fn launch_handoff_promotes_only_new_windows_before_deadline() {
        let now = std::time::Instant::now();
        let handoff = super::LaunchHandoff {
            known: std::collections::HashSet::from([10]),
            before: None,
            deadline: now + std::time::Duration::from_millis(2500),
        };
        assert!(handoff.should_promote(20, now + std::time::Duration::from_millis(100)));
        assert!(!handoff.should_promote(10, now + std::time::Duration::from_millis(100)));
        assert!(!handoff.should_promote(20, now + std::time::Duration::from_millis(2600)));
    }
}
