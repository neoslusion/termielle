//! Win32 Hyprland-style tiling window manager runtime.
//!
//! Bridges the pure [`termielle_wm::WindowManager`] state machine to Windows 11:
//! - Tracks window lifecycle & focus with a single `SetWinEventHook` range.
//! - Applies tiled rectangles atomically with `DeferWindowPos` and DWM invisible
//!   border compensation (`DWMWA_EXTENDED_FRAME_BOUNDS`), with zero animation lag.
//! - Slides live pictures of the windows over a workspace switch ([`slide`]),
//!   and animates windows opening, closing and moving ([`morph`]).
//! - Implements virtual workspaces by hiding other workspaces' windows, backed by a
//!   crash-safe journal (`~/.termielle/wm-cloaked.json`) replayed on startup and shutdown.
//! - Intercepts Hyprland keybindings via a dedicated `WH_KEYBOARD_LL` thread
//!   ([`hotkeys::HotkeyHook`], GlazeWM / `whkd` architecture) with dummy menu-mask
//!   injection so Explorer, Start Menu, and Game Bar never interfere.
//! - Renders a native Windows 11 DWM accent border via [`border::ActiveBorder`].

mod blur;
pub(crate) mod border;
mod hotkeys;
mod morph;
mod mouse;
mod opacity;
mod slide;
mod tabs;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::os::windows::process::CommandExt as _;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock, RwLock, mpsc};

use border::ActiveBorder;
use hotkeys::HotkeyHook;
use morph::{Change, Closing, Morpher, Motions, Move, Snapshot};
use mouse::AltMouseHook;
use slide::{Slider, Switch};
use termielle_core::{IslandConfig, WmConfig};
use termielle_platform::window::{WindowFacts, WindowKind, class_name, is_cloaked, is_fullscreen};
use termielle_wm::dotfiles::{BindAction, WorkspacePlace, resolve_cross_env_command};
use termielle_wm::geometry::{Direction, Rect};
use termielle_wm::groupbar::TabBar;
use termielle_wm::rules::{IdleInhibit, WindowAlphas, WindowDescriptor};
use termielle_wm::snapshot::{
    ClientInfo, LayoutMode, MonitorId, MonitorSnapshot, WindowId, WmSnapshot,
};
use termielle_wm::tree::{Corner, dragged_edge};
use termielle_wm::{MasterCommand, MonitorWorkArea, WindowManager};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BeginDeferWindowPos, CreateWindowExW, DefWindowProcW, DeferWindowPos, DestroyWindow,
    DispatchMessageW, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_CREATE, EVENT_OBJECT_DESTROY,
    EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_SHOW,
    EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZESTART,
    EndDeferWindowPos, EnumWindows, FindWindowExW, GA_ROOT, GetAncestor, GetForegroundWindow,
    GetMessageW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
    IsIconic, IsWindow, IsWindowVisible, IsZoomed, MSG, OBJID_WINDOW, PostThreadMessageW,
    RegisterClassW, SW_HIDE, SW_RESTORE, SW_SHOWNA, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE,
    SWP_NOZORDER, SetWindowPos, ShowWindow, ShowWindowAsync, TranslateMessage, WINDOW_EX_STYLE,
    WINDOW_STYLE, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_DISPLAYCHANGE,
    WM_DPICHANGED, WM_TIMER, WNDCLASSW, WS_CAPTION, WS_MAXIMIZEBOX, WS_THICKFRAME,
};
use windows::core::{BOOL, PCWSTR, w};

use super::layered::force_foreground;
use super::worker::{MessageThread, Worker};

const MSG_COMMAND: u32 = WM_APP + 10;
const MSG_WINEVENT: u32 = WM_APP + 11;
/// A workspace slide has settled; `wParam` is its id.
const MSG_SLIDE_SETTLED: u32 = WM_APP + 12;
const MSG_MORPH_SETTLED: u32 = WM_APP + 13;
/// The left button went down at `lParam`, x in its low half and y in its high.
const MSG_PRESS: u32 = WM_APP + 14;
const CLOAK_JOURNAL_NAME: &str = "wm-cloaked.json";

/// Commands accepted by the live WM thread from hotkeys, the bar, or `--ctl`.
#[derive(Clone, Debug)]
pub(crate) enum WmCommand {
    SwitchWorkspace(u8),
    SwitchWorkspaceRelative(i8),
    MoveToWorkspace {
        target: u8,
        follow: bool,
    },
    MoveToWorkspaceRelative {
        delta: i8,
        follow: bool,
    },
    ToggleSpecialWorkspace(String),
    MoveToSpecialWorkspace(String),
    FocusMonitor(Direction),
    /// Focus this monitor: a bar on it was clicked.
    FocusMonitorId(MonitorId),
    MoveWindowToMonitor(Direction),
    MoveWorkspaceToMonitor(Direction),
    FocusWindow(WindowId),
    /// The pointer moved onto this window (`input:follow_mouse`).
    HoverWindow(WindowId),
    Focus(Direction),
    Swap(Direction),
    CycleWindow(i8),
    ToggleGroup,
    LockGroup(Option<bool>),
    Ungroup,
    CycleGroup(i8),
    ToggleFloat,
    /// Caelestia's `wsaction`; see [`BindAction::GroupedWorkspace`].
    GroupedWorkspace {
        n: u8,
        group: bool,
        carry: Option<bool>,
    },
    WorkspacePlace {
        place: WorkspacePlace,
        carry: Option<bool>,
    },
    MoveIntoGroup(Direction),
    CenterWindow,
    ResizeExact(u8, u8),
    PictureInPicture,
    /// Several binds on one chord, run in order.
    Sequence(Vec<WmCommand>),
    Pin,
    ToggleMonocle,
    ToggleSplit,
    Master(MasterCommand),
    CycleLayout,
    SetLayout(LayoutMode),
    Resize(f32),
    CloseFocused,
    LaunchTerminal,
    Exec(String),
    ToggleLauncher,
    ToggleOverview,
    OpenClipboard,
    DeleteClipboard,
    ToggleDashboard,
    ToggleSession,
    Lock,
    Sleep,
    ToggleSidebar,
    ClearNotifs,
    MediaToggle,
    MediaNext,
    MediaPrev,
    AudioToggleMute,
    Brightness(i8),
    MouseDropMove {
        window: WindowId,
        x: i32,
        y: i32,
    },
    MouseDropResize {
        window: WindowId,
        by: (i32, i32),
        corner: Corner,
    },
    /// Starts a drag that lasts until `ReleaseDrag`.
    HoldDrag {
        resize: bool,
    },
    ReleaseDrag,
    Retile,
    Reconfigure(Box<WmConfig>),
    RefreshTheme,
    WallpaperChanged,
    /// The blurred wallpapers a numbered request asked for.
    BlurPictures(u64, blur::Pictures),
}

#[derive(Clone)]
struct DispatchHandle {
    thread_id: u32,
    tx: mpsc::Sender<WmCommand>,
}

impl DispatchHandle {
    fn send(&self, cmd: WmCommand) -> bool {
        if self.tx.send(cmd).is_ok() {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, MSG_COMMAND, WPARAM(0), LPARAM(0));
            }
            true
        } else {
            false
        }
    }
}

type NotifyFn = Box<dyn Fn() + Send>;

/// Process-wide bridge between the WM thread, the Caelestia bar, and `--ctl` IPC.
struct WmHub {
    snapshot: RwLock<WmSnapshot>,
    clients: RwLock<Vec<ClientInfo>>,
    monitors: RwLock<Vec<MonitorSnapshot>>,
    dispatch: Mutex<Option<DispatchHandle>>,
    bar_notify: Mutex<Option<NotifyFn>>,
    launcher_toggle: Mutex<Option<NotifyFn>>,
}

static HUB: OnceLock<Arc<WmHub>> = OnceLock::new();

fn hub() -> &'static Arc<WmHub> {
    HUB.get_or_init(|| {
        Arc::new(WmHub {
            snapshot: RwLock::new(WmSnapshot::default()),
            clients: RwLock::new(Vec::new()),
            monitors: RwLock::new(Vec::new()),
            dispatch: Mutex::new(None),
            bar_notify: Mutex::new(None),
            launcher_toggle: Mutex::new(None),
        })
    })
}

/// Registers a callback invoked when a Hyprland dotfile launcher bind fires.
pub(crate) fn set_launcher_toggle(callback: impl Fn() + Send + 'static) {
    if let Ok(mut guard) = hub().launcher_toggle.lock() {
        *guard = Some(Box::new(callback));
    }
}

/// Returns the latest immutable WM workspace/layout snapshot (lock-free read fast path).
pub(crate) fn latest_snapshot() -> WmSnapshot {
    hub().snapshot.read().map(|s| s.clone()).unwrap_or_default()
}

/// Returns Hyprland-compatible client info for all currently managed windows.
pub(crate) fn latest_clients() -> Vec<ClientInfo> {
    hub().clients.read().map(|c| c.clone()).unwrap_or_default()
}

/// Returns Hyprland-compatible monitor snapshots.
pub(crate) fn latest_monitors() -> Vec<MonitorSnapshot> {
    hub().monitors.read().map(|m| m.clone()).unwrap_or_default()
}

/// Number of managed windows, read without copying the snapshot.
pub(crate) fn client_count() -> usize {
    hub().clients.read().map_or(0, |c| c.len())
}

/// Number of monitors, read without copying the snapshot.
pub(crate) fn monitor_count() -> usize {
    hub().monitors.read().map_or(0, |m| m.len())
}

/// Fast-path membership check for the low-level `Alt`+drag mouse hook.
pub(crate) fn is_window_managed(window: WindowId) -> bool {
    hub()
        .clients
        .read()
        .is_ok_and(|clients| clients.iter().any(|c| c.window == window))
}

/// Sends a command to the active WM worker thread (from bar clicks or `--ctl`).
pub(crate) fn dispatch(cmd: WmCommand) -> bool {
    let handle = hub().dispatch.lock().ok().and_then(|g| g.clone());
    handle.is_some_and(|h| h.send(cmd))
}

/// Replays the crash-recovery cloak journal at process startup so no window can
/// ever stay hidden across crashes or restarts, even if WM is now turned off.
pub(crate) fn recover_cloaked_windows() {
    opacity::recover();
    let Some(path) = journal_path() else {
        return;
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    if let Ok(hwnds) = serde_json::from_slice::<Vec<isize>>(&bytes) {
        for raw in hwnds {
            set_cloaked(HWND(raw as *mut c_void), false);
        }
    }
    let _ = std::fs::remove_file(path);
}

/// Runtime owner living inside `run_gui`, matching Termielle's other features.
#[derive(Default)]
pub(crate) struct TilingManager {
    worker: Worker,
    last_config: Option<WmConfig>,
}

impl TilingManager {
    pub(crate) fn configure(&mut self, config: &IslandConfig) {
        let wanted = config.wm.enabled;
        if !wanted {
            self.last_config = None;
            self.worker.run_while(false, "Tiling WM", || unreachable!());
            publish_snapshot(WmSnapshot::default());
            return;
        }
        let wm_cfg = config.wm.clone();
        if self.last_config.as_ref() != Some(&wm_cfg) {
            let already_running = self.last_config.is_some();
            self.last_config = Some(wm_cfg.clone());
            if already_running && dispatch(WmCommand::Reconfigure(Box::new(wm_cfg.clone()))) {
                return;
            }
            self.worker
                .run_while(true, "Tiling WM", move || spawn_wm_thread(wm_cfg));
        }
    }
}

thread_local! {
    static WINEVENT_THREAD: RefCell<u32> = const { RefCell::new(0) };
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    time: u32,
) {
    if id_object != OBJID_WINDOW.0 || id_child != 0 || hwnd.0.is_null() {
        return;
    }
    let relevant = matches!(
        event,
        EVENT_SYSTEM_FOREGROUND
            | EVENT_SYSTEM_MINIMIZESTART
            | EVENT_SYSTEM_MINIMIZEEND
            | EVENT_SYSTEM_MOVESIZESTART
            | EVENT_SYSTEM_MOVESIZEEND
            | EVENT_OBJECT_SHOW
            | EVENT_OBJECT_HIDE
            | EVENT_OBJECT_DESTROY
            | EVENT_OBJECT_LOCATIONCHANGE
            | EVENT_OBJECT_NAMECHANGE
            | EVENT_OBJECT_CLOAKED
            | EVENT_OBJECT_UNCLOAKED
    ) || (event == EVENT_OBJECT_CREATE
        // Every button and text box is created too.
        && unsafe { GetAncestor(hwnd, GA_ROOT) } == hwnd);
    if !relevant {
        return;
    }
    WINEVENT_THREAD.with(|tid| {
        let tid = *tid.borrow();
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(
                    tid,
                    MSG_WINEVENT,
                    WPARAM(event as usize | (time as usize) << 32),
                    LPARAM(hwnd.0 as isize),
                );
            }
        }
    });
}

const DISPLAY_WATCH_CLASS: PCWSTR = w!("TermielleWmDisplayWatch");

unsafe extern "system" fn display_watch_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // A work area change (bars reserving or giving back space) moves where
    // tiled windows fit, as a display change does.
    let work_area = msg == windows::Win32::UI::WindowsAndMessaging::WM_SETTINGCHANGE
        && wparam.0 as u32 == windows::Win32::UI::WindowsAndMessaging::SPI_SETWORKAREA.0;
    if msg == WM_DISPLAYCHANGE || msg == WM_DPICHANGED || work_area {
        let _ = dispatch(WmCommand::Retile);
        crate::runtime::caelestia::notify_wm_or_theme_changed();
        return LRESULT(0);
    }
    if msg == windows::Win32::UI::WindowsAndMessaging::WM_SETTINGCHANGE
        && wparam.0 as u32 == windows::Win32::UI::WindowsAndMessaging::SPI_SETDESKWALLPAPER.0
    {
        let _ = dispatch(WmCommand::WallpaperChanged);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn create_display_watch_window() -> Option<HWND> {
    let instance: HINSTANCE = unsafe { GetModuleHandleW(None).ok()?.into() };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(display_watch_wndproc),
        hInstance: instance,
        lpszClassName: DISPLAY_WATCH_CLASS,
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&wc);
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            DISPLAY_WATCH_CLASS,
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
        .ok()
    }
}

fn spawn_wm_thread(initial_cfg: WmConfig) -> windows::core::Result<MessageThread> {
    MessageThread::spawn("termielle-wm", move || {
        unsafe {
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        let thread_id = unsafe { GetCurrentThreadId() };
        WINEVENT_THREAD.with(|tid| *tid.borrow_mut() = thread_id);

        let (tx, rx) = mpsc::channel::<WmCommand>();
        if let Ok(mut guard) = hub().dispatch.lock() {
            *guard = Some(DispatchHandle { thread_id, tx });
        }

        let hook_sys = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_MINIMIZEEND,
                None,
                Some(win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        let hook_obj = unsafe {
            SetWinEventHook(
                EVENT_OBJECT_CREATE,
                EVENT_OBJECT_LOCATIONCHANGE,
                None,
                Some(win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        // Store apps (Settings, Calculator) open cloaked, and close by cloaking.
        let hook_cloak = unsafe {
            SetWinEventHook(
                EVENT_OBJECT_CLOAKED,
                EVENT_OBJECT_UNCLOAKED,
                None,
                Some(win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };

        let display_watch = create_display_watch_window();
        let mut border = ActiveBorder::new().ok();
        let mut mouse_hook = AltMouseHook::new(
            initial_cfg.alt_mouse_drag,
            &initial_cfg.modifier,
            &initial_cfg.keybinds,
            initial_cfg.focus_follows_mouse,
        );
        let mut runtime = WmRuntime::new(initial_cfg);
        let hotkey_hook = HotkeyHook::spawn(&runtime.config);

        // Run Hyprland `exec-once` startup commands once per WM session.
        runtime.run_exec_once();

        // Initial scan + tile existing eligible windows cleanly.
        runtime.scan_existing_windows();
        runtime.apply_and_publish(&mut border);

        Ok(Box::new(move || {
            let mut msg = MSG::default();
            while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
                match msg.message {
                    MSG_COMMAND => {
                        let mut hotkeys_changed = false;
                        while let Ok(cmd) = rx.try_recv() {
                            if let WmCommand::Reconfigure(ref next) = cmd {
                                if next.modifier != runtime.config.modifier
                                    || next.keybinds != runtime.config.keybinds
                                {
                                    hotkeys_changed = true;
                                }
                                mouse_hook.configure(
                                    next.alt_mouse_drag,
                                    &next.modifier,
                                    &next.keybinds,
                                    next.focus_follows_mouse,
                                );
                            }
                            runtime.handle_command(cmd, &mut border);
                            runtime.just_resized = None;
                        }
                        if hotkeys_changed {
                            hotkey_hook.reconfigure(&runtime.config);
                        }
                    }
                    MSG_WINEVENT => {
                        let event = msg.wParam.0 as u32;
                        let time = (msg.wParam.0 >> 32) as u32;
                        let hwnd = HWND(msg.lParam.0 as *mut c_void);
                        runtime.handle_winevent(event, time, hwnd, &mut border);
                        if runtime.went_fullscreen(event, hwnd) {
                            hotkey_hook.go_first();
                        }
                    }
                    MSG_PRESS => {
                        let (x, y) = (msg.lParam.0 as i32, (msg.lParam.0 >> 32) as i32);
                        runtime.expect_close(windows::Win32::Foundation::POINT { x, y });
                    }
                    MSG_SLIDE_SETTLED => {
                        runtime.hide_left_windows(msg.wParam.0);
                        runtime.sync_tabs();
                        runtime.sync_blur();
                    }
                    MSG_MORPH_SETTLED => {
                        if runtime.morph == Some(msg.wParam.0) {
                            runtime.morph = None;
                            runtime.sync_border(&mut border);
                        }
                    }
                    WM_TIMER
                        if msg.hwnd.is_invalid()
                            && border.as_mut().is_some_and(|b| b.on_timer(msg.wParam.0)) => {}
                    _ => unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    },
                }
            }

            // Clean teardown: uncloak all managed windows, remove border & hooks!
            drop(hotkey_hook);
            drop(mouse_hook);
            if let Some(hw) = display_watch {
                unsafe {
                    let _ = DestroyWindow(hw);
                }
            }
            if !hook_sys.is_invalid() {
                unsafe {
                    let _ = UnhookWinEvent(hook_sys);
                }
            }
            if !hook_obj.is_invalid() {
                unsafe {
                    let _ = UnhookWinEvent(hook_obj);
                }
            }
            if !hook_cloak.is_invalid() {
                unsafe {
                    let _ = UnhookWinEvent(hook_cloak);
                }
            }
            if let Some(mut b) = border {
                b.hide();
            }
            runtime.uncloak_all();
            if let Ok(mut guard) = hub().dispatch.lock() {
                *guard = None;
            }
            WINEVENT_THREAD.with(|tid| *tid.borrow_mut() = 0);
        }))
    })
}

/// How long before its close a window may have lost the focus because of it.
const CLOSE_FOCUS_MS: u32 = 200;

struct WmRuntime {
    config: WmConfig,
    wm: WindowManager,
    cloaked: HashSet<isize>,
    opacity: opacity::Opacity,
    /// The windows `opacity` made see-through that may have a blur.
    see_through: HashSet<isize>,
    blur: blur::Blur,
    /// What the rules say about each window: matching them is slow.
    looks: HashMap<isize, Look>,
    /// Whether a window's `idle_inhibit` rule keeps the screen on now.
    awake: bool,
    /// Windows seen since they were created: rules place only new ones.
    known: HashSet<isize>,
    /// Windows put on their tile before they were shown: the place they chose
    /// themselves, and the tile.
    early: HashMap<isize, (Rect, Rect)>,
    slider: Slider,
    /// Counts the slides asked for, so each has its own id.
    slide_count: usize,
    /// The slide whose end hides `leaving`: the latest one that got its cover.
    slide_id: usize,
    /// Whether that slide is still on screen.
    sliding: bool,
    morpher: Morpher,
    /// The window animation on screen; the border waits for its end.
    morph: Option<usize>,
    morph_count: usize,
    /// The window that opened with the change being applied.
    opened: Option<isize>,
    /// The window that closed with it, if we have its picture.
    closed: Option<Snapshot>,
    closing: Closing,
    /// Where the last plan put its windows. Not where they are: some apps
    /// refuse their size, and must not be animated again on every change.
    placed: HashMap<isize, Rect>,
    /// The window being dragged by its title bar or edge, and where it was.
    dragged: Option<(WindowId, Rect)>,
    /// The tab bars of the last plan.
    bars: Vec<TabBar>,
    tabs: tabs::Tabs,
    /// Members of `cloaked` still shown, because the slide needs their picture.
    leaving: HashSet<isize>,
    /// When windows were last hidden, on the clock window events use.
    hidden_at: u32,
    /// The window that had focus before the present one, and when it lost it.
    unfocused: Option<(WindowId, u32)>,
    /// What each monitor showed before the workspace switch being applied.
    before_switch: Option<(Vec<MonitorSnapshot>, Option<String>)>,
    /// Every scratchpad that has slid; its place here is its page number.
    scratchpads: Vec<String>,
    /// The window the previous command of a sequence resized, with its new place.
    just_resized: Option<(WindowId, Rect)>,
    /// The focused window, if it fills the screen.
    fullscreen: Option<isize>,
    /// The focused window when it last moved, and whether it was full screen,
    /// maximized and minimized.
    focused_shape: Option<(isize, bool, bool, bool)>,
    own_pid: u32,
}

impl WmRuntime {
    fn new(config: WmConfig) -> Self {
        let monitors = enumerate_monitors(&config);
        let wm = WindowManager::new(config.to_tiling_settings(), monitors);
        Self {
            config,
            wm,
            cloaked: HashSet::new(),
            opacity: opacity::Opacity::default(),
            see_through: HashSet::new(),
            blur: blur::Blur::default(),
            looks: HashMap::new(),
            awake: false,
            known: HashSet::new(),
            early: HashMap::new(),
            slider: Slider::default(),
            slide_count: 0,
            slide_id: 0,
            sliding: false,
            morpher: Morpher::default(),
            morph: None,
            morph_count: 0,
            opened: None,
            closed: None,
            closing: Closing::default(),
            placed: HashMap::new(),
            dragged: None,
            bars: Vec::new(),
            tabs: tabs::Tabs::default(),
            leaving: HashSet::new(),
            hidden_at: 0,
            unfocused: None,
            before_switch: None,
            scratchpads: Vec::new(),
            just_resized: None,
            fullscreen: None,
            focused_shape: None,
            own_pid: unsafe { GetCurrentProcessId() },
        }
    }

    fn run_exec_once(&self) {
        for cmd in &self.config.exec_once {
            spawn_cross_env(cmd);
        }
    }

    fn scan_existing_windows(&mut self) {
        let mut found: Vec<HWND> = Vec::new();
        unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let list = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
            list.push(hwnd);
            BOOL(1)
        }
        unsafe {
            let _ = EnumWindows(Some(collect), LPARAM((&raw mut found) as isize));
        }
        // A window not managed yet joins the workspace shown on the monitor it
        // is already on; focus then goes back to the monitor that had it.
        let focused = self
            .wm
            .monitors_snapshot()
            .into_iter()
            .find(|m| m.focused)
            .map(|m| m.id);
        for hwnd in found {
            if !self.wm.is_managed(WindowId(hwnd.0 as isize)) {
                let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
                self.wm.focus_monitor_id(MonitorId(monitor.0 as isize));
                // It was open before us, so it keeps its place.
                self.known.insert(hwnd.0 as isize);
                self.try_manage(hwnd);
            }
        }
        if let Some(id) = focused {
            self.wm.focus_monitor_id(id);
        }
        let fg = unsafe { GetForegroundWindow() };
        if !fg.0.is_null() {
            self.wm.set_focused(WindowId(fg.0 as isize));
        }
    }

    fn try_manage(&mut self, hwnd: HWND) -> bool {
        let id = WindowId(hwnd.0 as isize);
        if self.wm.is_managed(id) || self.wm.is_ignored(id) {
            return false;
        }
        if !self.is_eligible_toplevel(hwnd) {
            return false;
        }
        let desc = inspect_window(hwnd);
        let managed = self.wm.manage_window(id, &desc);
        let own_place = (!managed || self.wm.is_floating(id))
            .then(|| self.leave_early_tile(hwnd))
            .flatten();
        self.early.remove(&id.0);
        if !managed {
            return false;
        }
        // Rules may size or place a new floating window (`size`, `move`, `center`).
        let fills = unsafe { IsZoomed(hwnd) }.as_bool() || is_fullscreen(hwnd);
        if self.known.insert(id.0)
            && !fills
            && let Some(now) = own_place.or_else(|| current_visible_rect(hwnd))
            && let Some(rect) = self.wm.rule_float_rect(id, now)
        {
            apply_placements(&[termielle_wm::snapshot::WindowPlacement { window: id, rect }]);
        }
        true
    }

    /// Puts a window that was just created on the tile it will get, so that it
    /// doesn't first show where the app wanted it.
    fn place_early(&mut self, hwnd: HWND) {
        let id = WindowId(hwnd.0 as isize);
        let facts = WindowFacts::read(hwnd);
        let app_frame = WS_CAPTION.0 | WS_THICKFRAME.0;
        if !self.config.enabled
            || self.wm.is_managed(id)
            || facts.owned
            || facts.style & app_frame != app_frame
            || !facts.may_join_layout()
            || unsafe { IsWindowVisible(hwnd).as_bool() || IsZoomed(hwnd).as_bool() }
        {
            return;
        }
        // Many windows are created and never shown, so only a copy takes it in.
        let mut trial = self.wm.clone();
        if !trial.manage_window(id, &inspect_window(hwnd)) || trial.is_floating(id) {
            return;
        }
        let plan = trial.compute_plan();
        if let Some(tile) = plan.placements.into_iter().find(|p| p.window == id)
            && let Some(own) = raw_rect(hwnd)
        {
            self.early.insert(id.0, (own, tile.rect));
            apply_placements(&[tile]);
        }
    }

    /// Sends a window that won't be tiled after all back to its own place, and
    /// returns where it is drawn there, unless the app has moved it since.
    fn leave_early_tile(&mut self, hwnd: HWND) -> Option<Rect> {
        let (own, tile) = self.early.remove(&(hwnd.0 as isize))?;
        let (now, drawn) = (raw_rect(hwnd)?, current_visible_rect(hwnd)?);
        // Still at `own` means our first move is yet to land, before this one.
        if !same_but_frame(now, tile) && !same_but_frame(now, own) {
            return None;
        }
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                own.left,
                own.top,
                own.width(),
                own.height(),
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_ASYNCWINDOWPOS,
            );
        }
        Some(Rect::new(
            own.left + drawn.left - now.left,
            own.top + drawn.top - now.top,
            own.right + drawn.right - now.right,
            own.bottom + drawn.bottom - now.bottom,
        ))
    }

    /// Pictures the window whose close button is being pressed.
    fn expect_close(&self, at: windows::Win32::Foundation::POINT) {
        let Some((hwnd, _)) = mouse::target_root_window(at) else {
            return;
        };
        let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) };
        if self.wm.is_managed(WindowId(hwnd.0 as isize))
            && current_visible_rect(hwnd).is_some_and(|r| morph::near_close_button(r, dpi, at))
            && self.animates()
            && Motions::from_settings(&self.config.animations).closes()
        {
            self.closing.expect(hwnd, at);
        }
    }

    fn is_eligible_toplevel(&self, hwnd: HWND) -> bool {
        if hwnd.0.is_null() {
            return false;
        }
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() {
                return false;
            }
            if IsIconic(hwnd).as_bool() {
                return false;
            }
            if GetAncestor(hwnd, GA_ROOT) != hwnd {
                return false;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == self.own_pid {
                return false;
            }
            if !WindowFacts::read(hwnd).may_join_layout() {
                return false;
            }
            // Skip already-cloaked UWP/shell background windows (unless WE cloaked them).
            if !self.cloaked.contains(&(hwnd.0 as isize)) && is_cloaked(hwnd) {
                return false;
            }
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_err() {
                return false;
            }
            (rect.right - rect.left) >= 80 && (rect.bottom - rect.top) >= 60
        }
    }

    /// Whether `event` made `hwnd` the focused app that fills the screen.
    fn went_fullscreen(&mut self, event: u32, hwnd: HWND) -> bool {
        if !matches!(event, EVENT_SYSTEM_FOREGROUND | EVENT_OBJECT_LOCATIONCHANGE)
            || hwnd != unsafe { GetForegroundWindow() }
        {
            return false;
        }
        let now = is_fullscreen(hwnd).then_some(hwnd.0 as isize);
        let before = std::mem::replace(&mut self.fullscreen, now);
        // The shell hears of a new focus itself, but not of F11 in a browser.
        if now != before && event == EVENT_OBJECT_LOCATIONCHANGE {
            crate::runtime::caelestia::notify_wm_or_theme_changed();
        }
        now.is_some() && (event == EVENT_SYSTEM_FOREGROUND || now != before)
    }

    /// Moves a flyout that placed itself where the taskbar would be, such as
    /// OneDrive's, out from under the bar. One on top of all windows covers it.
    fn clear_of_the_bar(&self, hwnd: HWND) {
        let id = WindowId(hwnd.0 as isize);
        if self.wm.is_managed(id)
            || !unsafe { IsWindowVisible(hwnd) }.as_bool()
            || unsafe { GetAncestor(hwnd, GA_ROOT) } != hwnd
            || !WindowFacts::read(hwnd).may_be_under_the_bar()
        {
            return;
        }
        let Some(now) = current_visible_rect(hwnd).filter(|r| r.width() >= 80 && r.height() >= 60)
        else {
            return;
        };
        let monitor =
            MonitorId(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }.0 as isize);
        let gap = self.wm.scaled(monitor, self.config.gaps_out);
        let area = self.wm.monitor_work_area(monitor).inset(gap);
        if let Some(rect) = now.moved_into(area) {
            apply_placements(&[termielle_wm::snapshot::WindowPlacement { window: id, rect }]);
        }
    }

    fn handle_winevent(
        &mut self,
        event: u32,
        time: u32,
        hwnd: HWND,
        border: &mut Option<ActiveBorder>,
    ) {
        if hwnd.0.is_null() {
            return;
        }
        let id = WindowId(hwnd.0 as isize);
        match event {
            EVENT_OBJECT_CREATE => self.place_early(hwnd),
            EVENT_OBJECT_LOCATIONCHANGE => {
                // GlazeWM/Komorebi behavior: if a managed tiled window gets maximized
                // (e.g. titlebar double-click, maximize button, or Aero Snap), immediately
                // restore and snap it right back into its tile so the layout never breaks.
                if self.wm.is_managed(id)
                    && !self.wm.is_floating(id)
                    && unsafe { IsZoomed(hwnd).as_bool() }
                {
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                    }
                    self.apply_and_publish(border);
                    return;
                }
                let tabs = &self.tabs;
                self.blur.follow(id.0, |hwnd| tabs.lowest_part(hwnd));
                if self.wm.focused_window() == Some(id) {
                    // A plain move changes nothing but the place; these do.
                    let shape = (
                        id.0,
                        is_fullscreen(hwnd),
                        unsafe { IsZoomed(hwnd) }.as_bool(),
                        unsafe { IsIconic(hwnd) }.as_bool(),
                    );
                    if self.focused_shape.replace(shape) != Some(shape) {
                        self.sync_border(border);
                    } else if let Some(border) = border.as_mut() {
                        border.moved(hwnd);
                    }
                }
            }
            EVENT_OBJECT_NAMECHANGE => {
                if self.bars.iter().any(|bar| bar.windows.contains(&id)) {
                    self.sync_tabs();
                }
            }
            EVENT_SYSTEM_FOREGROUND => {
                if !self.wm.is_managed(id) && self.try_manage(hwnd) {
                    self.opened = Some(id.0);
                    self.apply_and_publish(border);
                    return;
                }
                // Focus from before we hid the window: following it would undo
                // a workspace switch made right after another.
                if self.cloaked.contains(&id.0) && !is_after(time, self.hidden_at) {
                    return;
                }
                if let Some(before) = self.wm.focused_window().filter(|&w| w != id) {
                    self.unfocused = Some((before, time));
                }
                if self.wm.set_focused(id) {
                    self.apply_and_publish(border);
                } else {
                    self.sync_border(border);
                }
                self.clear_of_the_bar(hwnd);
            }
            EVENT_OBJECT_SHOW | EVENT_OBJECT_UNCLOAKED | EVENT_SYSTEM_MINIMIZEEND => {
                if self.try_manage(hwnd) {
                    self.opened = Some(id.0);
                    self.apply_and_publish(border);
                } else if !self.wm.is_managed(id) && !is_cloaked(hwnd) {
                    self.leave_early_tile(hwnd);
                }
                self.clear_of_the_bar(hwnd);
            }
            EVENT_OBJECT_DESTROY | EVENT_OBJECT_HIDE | EVENT_SYSTEM_MINIMIZESTART => {
                if event == EVENT_OBJECT_DESTROY {
                    self.known.remove(&id.0);
                    self.early.remove(&id.0);
                }
                // Ignore hide events caused by our own cloaking.
                if self.cloaked.contains(&id.0) && event == EVENT_OBJECT_HIDE {
                    return;
                }
                // Windows may move the focus on before it reports the close.
                let had_focus = self.wm.focused_window() == Some(id)
                    || self.unfocused.is_some_and(|(window, at)| {
                        window == id && time.wrapping_sub(at) < CLOSE_FOCUS_MS
                    });
                let next_tab = self.wm.next_tab(id);
                if self.wm.unmanage_window(id) {
                    self.cloaked.remove(&id.0);
                    self.closed = self.closing.take(id.0);
                    self.apply_and_publish(border);
                    if had_focus {
                        self.focus_after_close(next_tab, border);
                    }
                }
            }
            // A closed Store app keeps its window, cloaked. Other windows are
            // cloaked by a virtual desktop switch and keep their place.
            EVENT_OBJECT_CLOAKED
                if !self.cloaked.contains(&id.0)
                    && class_name(hwnd) == STORE_FRAME_CLASS
                    && is_cloaked(hwnd) =>
            {
                if self.wm.unmanage_window(id) {
                    self.closed = self.closing.take(id.0);
                    self.apply_and_publish(border);
                }
            }
            EVENT_SYSTEM_MOVESIZESTART => {
                self.dragged = current_visible_rect(hwnd).map(|r| (id, r));
            }
            EVENT_SYSTEM_MOVESIZEEND if self.wm.is_managed(id) => {
                let before = self.dragged.take().filter(|d| d.0 == id);
                let resized = before
                    .filter(|_| self.config.resize_on_border && !self.wm.is_floating(id))
                    .zip(current_visible_rect(hwnd))
                    .and_then(|((_, before), after)| dragged_edge(before, after));
                if let Some((by, corner)) = resized {
                    self.wm.resize_tile(id, by, corner);
                    self.apply_and_publish(border);
                    return;
                }
                // A title-bar drag ends like a Win+Alt drag: onto another monitor
                // the window moves there; on its own, a tiled one swaps.
                if self.wm.is_floating(id) {
                    if let Some(r) = current_visible_rect(hwnd) {
                        self.wm.record_float_rect(id, r);
                    }
                }
                if let Some(pt) = current_cursor_point() {
                    let _ = self.wm.drop_window_at(id, pt.0, pt.1);
                }
                self.wm.update_monitors(enumerate_monitors(&self.config));
                self.apply_and_publish(border);
            }
            _ => {}
        }
    }

    fn handle_command(&mut self, cmd: WmCommand, border: &mut Option<ActiveBorder>) {
        let mut focus_target: Option<WindowId> = None;
        // A resize lands a moment later, so a `centerwindow` right after it
        // can't read the new size from the window.
        let just_resized = self.just_resized.take();
        let cmd = match cmd {
            WmCommand::Sequence(cmds) => {
                for cmd in cmds {
                    self.handle_command(cmd, border);
                }
                return;
            }
            WmCommand::GroupedWorkspace { n, group, carry } => {
                let target = self.wm.grouped_workspace(n, group);
                match carry {
                    None => WmCommand::SwitchWorkspace(target),
                    Some(follow) => WmCommand::MoveToWorkspace { target, follow },
                }
            }
            WmCommand::WorkspacePlace { place, carry } => {
                let Some(target) = self.wm.workspace_at(place) else {
                    return;
                };
                match carry {
                    None => WmCommand::SwitchWorkspace(target),
                    Some(follow) => WmCommand::MoveToWorkspace { target, follow },
                }
            }
            WmCommand::SwitchWorkspace(ws) => {
                WmCommand::SwitchWorkspace(self.wm.back_and_forth(ws))
            }
            cmd => cmd,
        };
        let changed = match cmd {
            // Replaced above.
            WmCommand::Sequence(_)
            | WmCommand::GroupedWorkspace { .. }
            | WmCommand::WorkspacePlace { .. } => false,
            WmCommand::SwitchWorkspace(ws) => {
                let before = self.shown_workspaces();
                let ok = self.wm.switch_workspace(ws);
                if ok {
                    self.before_switch = Some(before);
                    focus_target = self.wm.focused_window();
                }
                ok
            }
            WmCommand::SwitchWorkspaceRelative(delta) => {
                let before = self.shown_workspaces();
                let ok = self.wm.switch_workspace_relative(delta);
                if ok {
                    self.before_switch = Some(before);
                    focus_target = self.wm.focused_window();
                }
                ok
            }
            WmCommand::MoveToWorkspace { target, follow } => {
                let ok = self.wm.move_to_workspace(None, target, follow);
                if ok {
                    focus_target = self.wm.focused_window();
                }
                ok
            }
            WmCommand::MoveToWorkspaceRelative { delta, follow } => {
                let ok = self.wm.move_to_workspace_relative(delta, follow);
                if ok {
                    focus_target = self.wm.focused_window();
                }
                ok
            }
            WmCommand::ToggleSpecialWorkspace(name) => {
                let before = self.shown_workspaces();
                let ok = self.wm.toggle_special_workspace(&name);
                if ok {
                    self.before_switch = Some(before);
                    focus_target = self.wm.focused_window();
                }
                ok
            }
            WmCommand::MoveToSpecialWorkspace(name) => {
                let ok = self.wm.move_to_special_workspace(None, &name);
                if ok {
                    focus_target = self.wm.focused_window();
                }
                ok
            }
            WmCommand::FocusMonitor(dir) => {
                focus_target = self.wm.focus_monitor(dir);
                true
            }
            WmCommand::FocusMonitorId(id) => {
                let moved = self.wm.focus_monitor_id(id);
                if moved {
                    focus_target = self.wm.focused_window();
                }
                moved
            }
            WmCommand::FocusWindow(win) => {
                let ok = self.wm.focus_window(win);
                if ok {
                    focus_target = Some(win);
                }
                ok
            }
            WmCommand::HoverWindow(win) => {
                let ok = self.may_follow_mouse_to(win) && self.wm.focus_window(win);
                if ok {
                    focus_target = Some(win);
                }
                ok
            }
            WmCommand::MoveWindowToMonitor(dir) => {
                let ok = self.wm.move_window_to_monitor(dir);
                if ok {
                    focus_target = self.wm.focused_window();
                }
                ok
            }
            WmCommand::MoveWorkspaceToMonitor(dir) => {
                let ok = self.wm.move_workspace_to_monitor(dir);
                if ok {
                    focus_target = self.wm.focused_window();
                }
                ok
            }
            WmCommand::Focus(dir) => {
                focus_target = self.wm.focus_direction(dir);
                focus_target.is_some()
            }
            WmCommand::Swap(dir) => self.wm.swap_direction(dir),
            WmCommand::CycleWindow(delta) => {
                focus_target = self.wm.cycle_window(delta);
                focus_target.is_some()
            }
            WmCommand::LockGroup(lock) => self.wm.lock_group(lock),
            WmCommand::ToggleGroup => {
                let ok = self.wm.toggle_group();
                if ok {
                    focus_target = self.wm.focused_window();
                }
                ok
            }
            WmCommand::MoveIntoGroup(dir) => {
                let ok = self.wm.move_into_group(dir);
                if ok {
                    focus_target = self.wm.focused_window();
                }
                ok
            }
            WmCommand::Ungroup => {
                let ok = self.wm.ungroup_focused();
                if ok {
                    focus_target = self.wm.focused_window();
                }
                ok
            }
            WmCommand::CycleGroup(delta) => {
                focus_target = self.wm.cycle_group(delta);
                focus_target.is_some()
            }
            WmCommand::ToggleFloat => {
                let focused = self.wm.focused_window();
                let was_floating = focused.is_some_and(|w| self.wm.is_floating(w));
                if let Some(win) = focused {
                    if was_floating {
                        if let Some(r) = current_visible_rect(HWND(win.0 as *mut c_void)) {
                            self.wm.record_float_rect(win, r);
                        }
                    }
                }
                let ok = self.wm.toggle_float(focused);
                if ok && !was_floating {
                    if let Some(win) = focused {
                        let rect = self.wm.float_rect_for(win);
                        apply_placements(&[termielle_wm::snapshot::WindowPlacement {
                            window: win,
                            rect,
                        }]);
                    }
                }
                ok
            }
            WmCommand::CenterWindow => {
                let focused = self.wm.focused_window();
                let current = just_resized
                    .filter(|&(w, _)| Some(w) == focused)
                    .map(|(_, rect)| rect)
                    .or_else(|| {
                        focused.and_then(|w| current_visible_rect(HWND(w.0 as *mut c_void)))
                    });
                match self.wm.center_floating(focused, current) {
                    Some((window, rect)) => {
                        apply_placements(&[termielle_wm::snapshot::WindowPlacement {
                            window,
                            rect,
                        }]);
                        true
                    }
                    None => false,
                }
            }
            command @ (WmCommand::ResizeExact(..) | WmCommand::PictureInPicture) => {
                let current = self
                    .wm
                    .focused_window()
                    .and_then(|w| current_visible_rect(HWND(w.0 as *mut c_void)));
                self.just_resized = match command {
                    WmCommand::ResizeExact(w, h) => self.wm.resize_floating(current, (w, h)),
                    _ => self.wm.shrink_to_corner(current),
                };
                if let Some((window, rect)) = self.just_resized {
                    apply_placements(&[termielle_wm::snapshot::WindowPlacement { window, rect }]);
                }
                self.just_resized.is_some()
            }
            WmCommand::Pin => self.wm.toggle_pin(None),
            WmCommand::ToggleMonocle => self.wm.toggle_monocle(),
            WmCommand::ToggleSplit => self.wm.toggle_split(),
            WmCommand::Master(command) => {
                focus_target = self.wm.master_command(command);
                focus_target.is_some()
            }
            WmCommand::CycleLayout => {
                let _ = self.wm.cycle_layout();
                true
            }
            WmCommand::SetLayout(mode) => self.wm.set_layout(mode),
            WmCommand::Resize(delta) => self.wm.resize_focused(delta),
            WmCommand::CloseFocused => {
                if let Some(win) = self.wm.focused_window() {
                    let hwnd = HWND(win.0 as *mut c_void);
                    if self.animates() && Motions::from_settings(&self.config.animations).closes() {
                        self.closing.close(hwnd);
                    } else {
                        morph::ask_to_close(hwnd);
                    }
                }
                false
            }
            WmCommand::LaunchTerminal => {
                spawn_cross_env(&self.config.terminal);
                false
            }
            WmCommand::Exec(cmd_line) => {
                spawn_cross_env(&cmd_line);
                false
            }
            WmCommand::ToggleLauncher => {
                if !crate::runtime::caelestia::toggle_launcher() {
                    if let Ok(guard) = hub().launcher_toggle.lock() {
                        if let Some(toggle) = guard.as_ref() {
                            toggle();
                        }
                    }
                }
                false
            }
            WmCommand::ToggleOverview => {
                let _ = crate::runtime::caelestia::toggle_overview();
                false
            }
            command @ (WmCommand::OpenClipboard | WmCommand::DeleteClipboard) => {
                let delete = matches!(command, WmCommand::DeleteClipboard);
                let _ = crate::runtime::caelestia::open_clipboard_launcher(delete);
                false
            }
            WmCommand::ToggleDashboard => {
                let _ = crate::runtime::caelestia::toggle_dashboard();
                false
            }
            WmCommand::ToggleSession => {
                let _ = crate::runtime::caelestia::toggle_session();
                false
            }
            WmCommand::Lock => {
                crate::runtime::caelestia::lock_screen();
                false
            }
            WmCommand::Sleep => {
                crate::bar::shell::activate(crate::bar::shell::ShellAction::Sleep);
                false
            }
            WmCommand::ToggleSidebar => {
                let _ = crate::runtime::caelestia::toggle_sidebar();
                false
            }
            WmCommand::ClearNotifs => {
                crate::runtime::caelestia::clear_notifications();
                false
            }
            WmCommand::MediaToggle => {
                spawn_media_control(crate::tasks::transport::Command::Toggle);
                false
            }
            WmCommand::MediaNext => {
                spawn_media_control(crate::tasks::transport::Command::Next);
                false
            }
            WmCommand::MediaPrev => {
                spawn_media_control(crate::tasks::transport::Command::Previous);
                false
            }
            WmCommand::AudioToggleMute => {
                let _ = crate::bar::volume::toggle_mute();
                false
            }
            WmCommand::Brightness(delta) => {
                crate::runtime::caelestia::step_brightness(delta);
                false
            }
            WmCommand::MouseDropMove { window, x, y } => {
                let floating = self.wm.is_floating(window);
                if floating {
                    if let Some(r) = current_visible_rect(HWND(window.0 as *mut c_void)) {
                        self.wm.record_float_rect(window, r);
                    }
                }
                // Onto another monitor it moves there; else a tiled window
                // swaps, and is laid out again either way so it snaps back.
                let changed = self.wm.drop_window_at(window, x, y);
                if floating && !changed {
                    self.sync_border(border);
                }
                changed || !floating
            }
            WmCommand::HoldDrag { resize } => {
                mouse::hold_drag(resize);
                false
            }
            WmCommand::ReleaseDrag => {
                mouse::release_held_drag();
                false
            }
            WmCommand::MouseDropResize { window, by, corner } => {
                if self.wm.is_floating(window) {
                    if let Some(r) = current_visible_rect(HWND(window.0 as *mut c_void)) {
                        self.wm.record_float_rect(window, r);
                    }
                    self.sync_border(border);
                    false
                } else {
                    let _ = self.wm.set_focused(window);
                    self.wm.resize_tile(window, by, corner);
                    // Laid out again either way, so it snaps back into place.
                    true
                }
            }
            WmCommand::Retile => {
                self.blur.outdated();
                self.wm.update_monitors(enumerate_monitors(&self.config));
                self.prune_dead_windows();
                self.scan_existing_windows();
                true
            }
            WmCommand::Reconfigure(next) => {
                self.config = *next;
                self.wm.update_settings(self.config.to_tiling_settings());
                self.wm.update_monitors(enumerate_monitors(&self.config));
                self.looks.clear();
                true
            }
            WmCommand::WallpaperChanged => {
                self.blur.outdated();
                self.sync_blur();
                false
            }
            WmCommand::BlurPictures(request, pictures) => {
                self.blur.set_pictures(request, &pictures);
                self.sync_blur();
                false
            }
            WmCommand::RefreshTheme => {
                self.sync_border(border);
                crate::runtime::caelestia::notify_wm_or_theme_changed();
                false
            }
        };

        if changed {
            self.apply_and_publish(border);
        }
        if let Some(target) = focus_target {
            force_foreground(HWND(target.0 as *mut c_void));
            self.sync_border(border);
        }
    }

    fn prune_dead_windows(&mut self) {
        let plan = self.wm.compute_plan();
        for win in plan.visible.into_iter().chain(plan.cloaked) {
            let hwnd = HWND(win.0 as *mut c_void);
            if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
                self.wm.unmanage_window(win);
                self.cloaked.remove(&win.0);
            }
        }
    }

    fn apply_and_publish(&mut self, border: &mut Option<ActiveBorder>) {
        self.wm.update_monitors(enumerate_monitors(&self.config));
        let plan = self.wm.compute_plan();

        let sliding = self.start_slide(&plan);
        if sliding && let Some(border) = border.as_mut() {
            // Else its ring glides across the slide.
            border.hide();
        }
        let (opened, closed) = (self.opened.take(), self.closed.take());
        if !self.sliding {
            self.start_morph(&plan, opened, closed);
        }
        self.placed = plan
            .placements
            .iter()
            .map(|p| (p.window.0, p.rect))
            .collect();

        // 1. Uncloak visible windows first, cloak inactive workspace windows.
        let mut cloak_changed = false;
        for &win in &plan.visible {
            if self.cloaked.remove(&win.0) {
                if !self.leaving.remove(&win.0) {
                    set_cloaked(HWND(win.0 as *mut c_void), false);
                }
                cloak_changed = true;
            }
        }
        for &win in &plan.cloaked {
            if self.cloaked.insert(win.0) {
                self.hidden_at = unsafe { GetTickCount() };
                if sliding {
                    self.leaving.insert(win.0);
                } else {
                    set_cloaked(HWND(win.0 as *mut c_void), true);
                }
                cloak_changed = true;
            }
        }
        if cloak_changed {
            persist_cloak_journal(&self.cloaked);
        }

        // 2. Apply exact tiled placements atomically via DeferWindowPos.
        apply_placements(&plan.placements);
        self.bars = plan.tabs;

        // 3. Publish fresh snapshot, clients, and monitors to Caelestia bar + `--ctl`.
        if let Ok(mut guard) = hub().clients.write() {
            *guard = self.wm.clients();
        }
        if let Ok(mut guard) = hub().monitors.write() {
            *guard = self.wm.monitors_snapshot();
        }
        publish_snapshot(self.wm.snapshot());
        self.sync_border(border);
    }

    /// What each monitor shows, and the scratchpad that is open.
    fn shown_workspaces(&self) -> (Vec<MonitorSnapshot>, Option<String>) {
        let special = self.wm.active_special_workspace().map(str::to_owned);
        (self.wm.monitors_snapshot(), special)
    }

    /// The slide's page for a scratchpad, or for none being open.
    fn scratchpad_page(&mut self, name: Option<&str>) -> u8 {
        let Some(name) = name else {
            return slide::NO_SCRATCHPAD;
        };
        let known = self.scratchpads.iter().position(|n| n == name);
        let index = known.unwrap_or_else(|| {
            self.scratchpads.push(name.to_owned());
            self.scratchpads.len() - 1
        });
        slide::FIRST_SCRATCHPAD.saturating_add(u8::try_from(index).unwrap_or(u8::MAX))
    }

    /// Starts the slide for a workspace switch. `true` when the cover is up:
    /// the windows being hidden then stay shown until it has settled.
    fn start_slide(&mut self, plan: &termielle_wm::snapshot::LayoutPlan) -> bool {
        let Some((before, special_before)) = self.before_switch.take() else {
            return false;
        };
        if !self.animates() {
            return false;
        }
        let Some(now) = self.wm.monitors_snapshot().into_iter().find(|m| m.focused) else {
            return false;
        };
        let Some(from) = before.iter().find(|m| m.id == now.id) else {
            return false;
        };
        let raw = |windows: &[WindowId], hidden: bool| -> Vec<isize> {
            windows
                .iter()
                .map(|w| w.0)
                .filter(|w| self.cloaked.contains(w) == hidden)
                .collect()
        };
        let outgoing = raw(&plan.cloaked, false);
        let incoming = raw(&plan.visible, true);
        let (mut from, mut to) = (from.active_workspace, now.active_workspace);
        let mut leaves = ("workspacesIn", "workspacesOut");
        if from == to {
            // Only a scratchpad opens or closes, over a workspace that stays.
            let special_now = self.wm.active_special_workspace().map(str::to_owned);
            from = self.scratchpad_page(special_before.as_deref());
            to = self.scratchpad_page(special_now.as_deref());
            leaves = ("specialWorkspaceIn", "specialWorkspaceOut");
        }
        if from == to || (outgoing.is_empty() && incoming.is_empty()) {
            return false;
        }
        let motion = |leaf| slide::PageMotion::from_settings(&self.config.animations, leaf);
        let (motion_in, motion_out) = (motion(leaves.0), motion(leaves.1));
        if !motion_in.moves() && !motion_out.moves() {
            return false;
        }
        self.morpher.stop();
        // The cover pictures every window it finds, these layers too.
        self.blur.hide();
        self.slide_count += 1;
        let id = self.slide_count;
        let thread_id = unsafe { GetCurrentThreadId() };
        let covered = self.slider.start(
            Switch {
                id,
                area: Rect::new(now.x, now.y, now.x + now.width, now.y + now.height),
                gap: self.wm.scaled(now.id, self.config.gaps_workspaces),
                from,
                to,
                outgoing,
                incoming,
                motion_in,
                motion_out,
            },
            move |id| unsafe {
                let _ = PostThreadMessageW(thread_id, MSG_SLIDE_SETTLED, WPARAM(id), LPARAM(0));
            },
        );
        if covered {
            self.slide_id = id;
            self.sliding = true;
        }
        covered
    }

    /// A closed tab hands the focus to the next one. Otherwise Windows picks
    /// the window, unless `input:focus_on_close` wants the one at the pointer.
    fn focus_after_close(&mut self, next_tab: Option<WindowId>, border: &mut Option<ActiveBorder>) {
        let target = next_tab.or_else(|| {
            let (x, y) = current_cursor_point().filter(|_| self.config.focus_on_close_cursor)?;
            mouse::target_root_window(windows::Win32::Foundation::POINT { x, y })
                .map(|(hwnd, _)| WindowId(hwnd.0 as isize))
        });
        if let Some(target) = target {
            self.wm.set_focused(target);
            force_foreground(HWND(target.0 as *mut c_void));
            self.sync_border(border);
        }
    }

    /// Whether pointing at `win` may focus it. Launchers, dialogs and open menus
    /// keep the focus. Windows also raises what it focuses, so a tile under a
    /// floating window waits for a click instead of covering it.
    fn may_follow_mouse_to(&mut self, win: WindowId) -> bool {
        let front = WindowId(unsafe { GetForegroundWindow() }.0 as isize);
        if front == win || !self.wm.is_managed(front) || mouse::menu_or_drag_active() {
            return false;
        }
        if self.wm.is_floating(win) {
            return true;
        }
        let Some(tile) = mouse::window_rect(win) else {
            return false;
        };
        let visible = self.wm.compute_plan().visible;
        !visible.into_iter().any(|other| {
            self.wm.is_floating(other)
                && mouse::window_rect(other).is_some_and(|float| mouse::overlap(&tile, &float))
        })
    }

    fn animates(&self) -> bool {
        !self.config.minimal_animations && termielle_motion::animations_enabled()
    }

    /// Animates what `plan` changes, while the caller places the real windows.
    fn start_morph(
        &mut self,
        plan: &termielle_wm::snapshot::LayoutPlan,
        opened: Option<isize>,
        closed: Option<Snapshot>,
    ) {
        let shown = |id: isize| {
            let hwnd = HWND(id as *mut c_void);
            unsafe { IsWindowVisible(hwnd).as_bool() }
                .then(|| current_visible_rect(hwnd))
                .flatten()
        };
        // The cover would hide a game or video that fills the screen.
        if !self.animates()
            || plan
                .visible
                .iter()
                .any(|w| is_fullscreen(HWND(w.0 as *mut c_void)))
        {
            return;
        }
        let motions = Motions::from_settings(&self.config.animations);
        let opened = opened.filter(|_| motions.opens());
        let mut moves = Vec::new();
        for p in &plan.placements {
            let id = p.window.0;
            // A window coming back from another workspace has no old place.
            if self.cloaked.contains(&id) {
                continue;
            }
            let Some(from) = shown(id) else { continue };
            let shifted = motions.shifts()
                && self.placed.get(&id) != Some(&p.rect)
                && !nearly_same(from, p.rect);
            if opened == Some(id) || shifted {
                moves.push(Move {
                    window: id,
                    from,
                    to: p.rect,
                    opened: opened == Some(id),
                });
            }
        }
        // A floating window opens where it is.
        if let Some(id) = opened
            && plan.visible.contains(&WindowId(id))
            && !moves.iter().any(|m| m.window == id)
            && let Some(rect) = shown(id)
        {
            moves.push(Move {
                window: id,
                from: rect,
                to: rect,
                opened: true,
            });
        }
        let Some(place) = moves
            .first()
            .map(|m| m.to)
            .or(closed.as_ref().map(Snapshot::rect))
        else {
            return;
        };
        let (x, y) = (
            (place.left + place.right) / 2,
            (place.top + place.bottom) / 2,
        );
        let Some(area) = self
            .wm
            .monitors_snapshot()
            .into_iter()
            .map(|m| Rect::new(m.x, m.y, m.x + m.width, m.y + m.height))
            .find(|a| (a.left..a.right).contains(&x) && (a.top..a.bottom).contains(&y))
        else {
            return;
        };
        self.blur.hide();
        self.morph_count += 1;
        let id = self.morph_count;
        let thread_id = unsafe { GetCurrentThreadId() };
        let covered = self.morpher.start(
            Change {
                id,
                area,
                moves,
                closed,
                motions,
            },
            move |id| unsafe {
                let _ = PostThreadMessageW(thread_id, MSG_MORPH_SETTLED, WPARAM(id), LPARAM(0));
            },
        );
        self.morph = covered.then_some(id);
    }

    /// Hides the windows a slide kept shown, unless a newer slide needs them.
    fn hide_left_windows(&mut self, slide_id: usize) {
        if slide_id != self.slide_id {
            return;
        }
        self.sliding = false;
        for raw in self.leaving.drain() {
            if self.cloaked.contains(&raw) {
                let hwnd = HWND(raw as *mut c_void);
                // The cover goes as soon as they are hidden; a fade would show.
                slide::set_transitions(hwnd, false);
                set_cloaked(hwnd, true);
            }
        }
    }

    fn sync_opacity(&mut self) {
        let focused = self.wm.focused_window();
        let mut now = HashMap::new();
        let mut wanted = Vec::new();
        let mut keep_shape = Vec::new();
        let mut see_through = HashSet::new();
        let mut awake = false;
        for id in self.wm.managed_windows().filter(|_| self.config.enabled) {
            let look = self.looks.get(&id.0).copied().unwrap_or_else(|| Look {
                alphas: self.wm.window_alphas(id, self.config.window_opacity),
                rounding: self.wm.window_rule(id, |r| r.rounding),
                idle: self.wm.idle_inhibit(id),
                keep_shape: self.wm.window_rule(id, |r| r.keep_aspect_ratio) == Some(true),
                blur: self.wm.window_rule(id, |r| r.no_blur) != Some(true),
            });
            if look.keep_shape && self.wm.is_floating(id) {
                keep_shape.push(id);
            }
            awake |= match look.idle {
                IdleInhibit::None => false,
                IdleInhibit::Always => true,
                IdleInhibit::Focus => focused == Some(id),
                IdleInhibit::Fullscreen => {
                    !self.cloaked.contains(&id.0) && is_fullscreen(HWND(id.0 as *mut c_void))
                }
            };
            now.insert(id.0, look);
            let [active, inactive, fullscreen] = look.alphas;
            let usual = if focused == Some(id) {
                active
            } else {
                inactive
            };
            let alpha = if usual != fullscreen && is_fullscreen(HWND(id.0 as *mut c_void)) {
                fullscreen
            } else {
                usual
            };
            if alpha < 255 && look.blur && !self.cloaked.contains(&id.0) {
                see_through.insert(id.0);
            }
            wanted.push((id.0, alpha));
        }
        self.looks = now;
        self.opacity.sync(wanted.into_iter());
        see_through.retain(|&raw| opacity::is_ours(HWND(raw as *mut c_void)));
        self.see_through = see_through;
        mouse::set_keep_shape(keep_shape);
        self.set_awake(awake);
    }

    /// Windows drops the request by itself if this thread ends.
    fn set_awake(&mut self, on: bool) {
        if on == self.awake {
            return;
        }
        let flags = if on {
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        if unsafe { SetThreadExecutionState(flags) }.0 != 0 {
            self.awake = on;
        }
    }

    /// Moving pictures cover the windows during an animation; the tabs come
    /// back with the real ones.
    fn sync_tabs(&mut self) {
        let shown = self.config.enabled && !self.sliding && self.morph.is_none();
        let bars: &[TabBar] = if shown { &self.bars } else { &[] };
        self.tabs
            .sync(bars, self.wm.focused_window(), &self.config.groupbar);
    }

    /// The layers would show through the moving pictures as well.
    fn sync_blur(&mut self) {
        if self.sliding || self.morph.is_some() {
            self.blur.hide();
            return;
        }
        let (tabs, wm) = (&self.tabs, &self.wm);
        self.blur.sync(
            &self.see_through,
            self.config.window_blur,
            || {
                let monitors = wm.monitors_snapshot().into_iter();
                monitors.filter_map(|m| monitor_rect(m.id)).collect()
            },
            |hwnd| tabs.lowest_part(hwnd),
        );
    }

    /// The border colour the dotfiles give a window's group, if it is in one.
    fn group_border(&self, window: WindowId, active: bool) -> Option<[u8; 4]> {
        if !self.wm.is_group(window) {
            return None;
        }
        let locked = self.wm.is_group_locked(window);
        self.config.group_borders.pick(active, locked)
    }

    /// Brings the look of the windows, border, tabs, opacity and blur, up to date.
    fn sync_border(&mut self, border: &mut Option<ActiveBorder>) {
        self.sync_opacity();
        self.sync_tabs();
        self.sync_blur();
        let Some(border) = border.as_mut() else {
            return;
        };
        if self.morph.is_some() {
            // Its ring stands around the real window, not the moving picture.
            border.hide();
            return;
        }
        // Unlike the slides, no setting means no fade.
        let animations = &self.config.animations;
        border.set_timing(
            (self.animates() && animations.get("border").is_some())
                .then(|| slide::timing(animations, "border"))
                .flatten(),
        );
        let focused = self.wm.focused_window();
        let target = focused.map(|id| HWND(id.0 as *mut c_void));
        let mut scheme = crate::theme::wallpaper::current_scheme(false);
        if let Some((c1, c2)) = self.config.active_border_colors {
            scheme.accent = c1;
            scheme.accent_secondary = c2;
        }
        if let Some(color) = focused.and_then(|id| self.group_border(id, true)) {
            scheme.accent = color;
        }
        let enabled = self.config.enabled && self.config.active_border;
        let usual = self.config.inactive_border_color;
        border.sync_inactive(
            target,
            self.wm
                .managed_windows()
                .filter(|_| enabled && self.config.border_width > 0)
                .filter_map(|id| {
                    let color = self.group_border(id, false).or(usual)?;
                    let color = border::inactive_colorref(color, scheme.surface);
                    Some((HWND(id.0 as *mut c_void), color))
                }),
        );
        let radius = focused
            .and_then(|id| self.looks.get(&id.0)?.rounding)
            .map_or(self.config.border_radius, u32::from);
        border.sync(target, enabled, self.config.border_width, radius, scheme);
    }

    fn uncloak_all(&mut self) {
        for raw in self.cloaked.drain() {
            set_cloaked(HWND(raw as *mut c_void), false);
        }
        persist_cloak_journal(&self.cloaked);
    }
}

/// How the rules make a window look and behave.
#[derive(Clone, Copy)]
struct Look {
    alphas: WindowAlphas,
    rounding: Option<u8>,
    idle: IdleInhibit,
    keep_shape: bool,
    blur: bool,
}

fn monitor_rect(id: MonitorId) -> Option<RECT> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(HMONITOR(id.0 as *mut c_void), &mut info) }
        .as_bool()
        .then_some(info.rcMonitor)
}

/// Whether event time `a` is later than `b`; the clock wraps every 49 days.
fn is_after(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) as i32 > 0
}

fn publish_snapshot(snapshot: WmSnapshot) {
    let changed = if let Ok(mut guard) = hub().snapshot.write() {
        if *guard != snapshot {
            *guard = snapshot;
            true
        } else {
            false
        }
    } else {
        false
    };
    if changed {
        if let Ok(guard) = hub().bar_notify.lock() {
            if let Some(notify) = guard.as_ref() {
                notify();
            }
        }
        crate::runtime::caelestia::notify_wm_or_theme_changed();
    }
}

/// Within 2px, which is not worth a move.
fn nearly_same(a: Rect, b: Rect) -> bool {
    (a.left - b.left).abs() <= 2
        && (a.top - b.top).abs() <= 2
        && (a.right - b.right).abs() <= 2
        && (a.bottom - b.bottom).abs() <= 2
}

/// Same place, whether or not the invisible frame around a window is counted.
fn same_but_frame(a: Rect, b: Rect) -> bool {
    const FRAME: i32 = 24;
    (a.left - b.left).abs() <= FRAME
        && (a.top - b.top).abs() <= FRAME
        && (a.right - b.right).abs() <= FRAME
        && (a.bottom - b.bottom).abs() <= FRAME
}

fn raw_rect(hwnd: HWND) -> Option<Rect> {
    let mut r = RECT::default();
    unsafe { GetWindowRect(hwnd, &raw mut r) }.ok()?;
    Some(Rect::new(r.left, r.top, r.right, r.bottom))
}

fn apply_placements(placements: &[termielle_wm::snapshot::WindowPlacement]) {
    if placements.is_empty() {
        return;
    }
    let mut pending: Vec<(HWND, RECT)> = Vec::with_capacity(placements.len());
    for p in placements {
        let hwnd = HWND(p.window.0 as *mut c_void);
        if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
            continue;
        }
        if unsafe { IsZoomed(hwnd).as_bool() } {
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
        }
        let adjusted = compensate_dwm_frame(hwnd, p.rect);
        // Skip redundant moves when already placed within 2px.
        let mut current = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut current) }.is_ok()
            && nearly_same(
                Rect::new(current.left, current.top, current.right, current.bottom),
                Rect::new(adjusted.left, adjusted.top, adjusted.right, adjusted.bottom),
            )
        {
            continue;
        }
        pending.push((hwnd, adjusted));
    }
    if pending.is_empty() {
        return;
    }

    let flags = SWP_NOACTIVATE | SWP_NOZORDER | SWP_ASYNCWINDOWPOS;
    let hdwp = unsafe { BeginDeferWindowPos(pending.len() as i32) };
    if let Ok(mut batch) = hdwp {
        let mut ok = true;
        for &(hwnd, r) in &pending {
            match unsafe {
                DeferWindowPos(
                    batch,
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    (r.right - r.left).max(1),
                    (r.bottom - r.top).max(1),
                    flags,
                )
            } {
                Ok(next) => batch = next,
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if ok && unsafe { EndDeferWindowPos(batch) }.is_ok() {
            return;
        }
    }

    // Fallback: move windows individually if any elevated/cross-integrity window rejected the batch.
    for (hwnd, r) in pending {
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                r.left,
                r.top,
                (r.right - r.left).max(1),
                (r.bottom - r.top).max(1),
                flags,
            );
        }
    }
}

/// Compensates Windows 11's invisible drop-shadow border so the visible DWM
/// frame aligns pixel-perfectly with the target tiled rectangle.
fn compensate_dwm_frame(hwnd: HWND, target: Rect) -> RECT {
    let mut raw = RECT::default();
    let mut visible = RECT::default();
    let raw_ok = unsafe { GetWindowRect(hwnd, &mut raw) }.is_ok();
    let vis_ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut visible).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .is_ok();

    if raw_ok && vis_ok {
        let pad_left = (visible.left - raw.left).clamp(0, 24);
        let pad_top = (visible.top - raw.top).clamp(0, 24);
        let pad_right = (raw.right - visible.right).clamp(0, 24);
        let pad_bottom = (raw.bottom - visible.bottom).clamp(0, 24);
        RECT {
            left: target.left - pad_left,
            top: target.top - pad_top,
            right: target.right + pad_right,
            bottom: target.bottom + pad_bottom,
        }
    } else {
        RECT {
            left: target.left,
            top: target.top,
            right: target.right,
            bottom: target.bottom,
        }
    }
}

fn current_visible_rect(hwnd: HWND) -> Option<Rect> {
    let (_, r) = super::layered::visible_rect(hwnd)?;
    Some(Rect::new(r.left, r.top, r.right, r.bottom))
}

fn current_cursor_point() -> Option<(i32, i32)> {
    let mut pt = windows::Win32::Foundation::POINT::default();
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&raw mut pt) }
        .ok()
        .map(|()| (pt.x, pt.y))
}

/// Hides or shows a window of another workspace. Windows refuses a DWM cloak
/// on another process's window (access denied), so this is a plain hide; async,
/// so a hung app can't stall the WM.
fn set_cloaked(hwnd: HWND, cloak: bool) {
    if hwnd.0.is_null() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return;
    }
    if !cloak {
        slide::set_transitions(hwnd, true);
    }
    unsafe {
        let _ = ShowWindowAsync(hwnd, if cloak { SW_HIDE } else { SW_SHOWNA });
    }
}

fn enumerate_monitors(cfg: &WmConfig) -> Vec<MonitorWorkArea> {
    let mut out: Vec<(HMONITOR, RECT, RECT, bool)> = Vec::new();
    unsafe extern "system" fn cb(
        monitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let list = unsafe { &mut *(lparam.0 as *mut Vec<(HMONITOR, RECT, RECT, bool)>) };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            list.push((
                monitor,
                info.rcMonitor,
                info.rcWork,
                (info.dwFlags & 1) != 0,
            ));
        }
        BOOL(1)
    }
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(cb), LPARAM((&raw mut out) as isize));
    }

    let (il_dp, it_dp, ir_dp, ib_dp) = crate::runtime::caelestia::wm_work_area_insets_dp(cfg);
    out.into_iter()
        .map(|(monitor, mon, work, primary)| {
            let scale = crate::runtime::layered::dpi_scale_for_monitor(monitor);
            let area = if il_dp > 0 || it_dp > 0 || ir_dp > 0 || ib_dp > 0 {
                let l_px = (il_dp as f32 * scale).round() as i32;
                let t_px = (it_dp as f32 * scale).round() as i32;
                let r_px = (ir_dp as f32 * scale).round() as i32;
                let b_px = (ib_dp as f32 * scale).round() as i32;
                Rect::new(
                    work.left.max(mon.left + l_px),
                    work.top.max(mon.top + t_px),
                    work.right.min(mon.right - r_px),
                    work.bottom.min(mon.bottom - b_px),
                )
            } else {
                Rect::new(work.left, work.top, work.right, work.bottom)
            };
            MonitorWorkArea {
                id: MonitorId(monitor.0 as isize),
                work_area: area,
                primary,
                scale,
            }
        })
        .collect()
}

/// The window class of a Store app's outer frame.
const STORE_FRAME_CLASS: &str = "ApplicationFrameWindow";

fn window_title(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    let got = unsafe { GetWindowTextW(hwnd, &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..got.min(buf.len())])
}

fn inspect_window(hwnd: HWND) -> WindowDescriptor {
    let facts = WindowFacts::read(hwnd);
    let title = window_title(hwnd);

    // Windows hosts a Store app's frame; the app itself owns the window inside.
    let app_window = if facts.class == STORE_FRAME_CLASS {
        unsafe { FindWindowExW(Some(hwnd), None, w!("Windows.UI.Core.CoreWindow"), None) }
            .unwrap_or(hwnd)
    } else {
        hwnd
    };
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(app_window, Some(&mut pid));
    }
    let process_name = termielle_platform::win_util::process_basename(pid).unwrap_or_default();

    let resizable = facts.style & (WS_THICKFRAME.0 | WS_MAXIMIZEBOX.0) != 0;

    WindowDescriptor {
        process_name,
        title,
        resizable,
        is_dialog: facts.class == "#32770",
        popup: facts.kind() == WindowKind::Popup,
        topmost: facts.topmost(),
        class_name: facts.class,
    }
}

fn journal_path() -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE")?;
    Some(
        PathBuf::from(home)
            .join(".termielle")
            .join(CLOAK_JOURNAL_NAME),
    )
}

fn persist_cloak_journal(cloaked: &HashSet<isize>) {
    let Some(path) = journal_path() else {
        return;
    };
    if cloaked.is_empty() {
        let _ = std::fs::remove_file(path);
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let list: Vec<isize> = cloaked.iter().copied().collect();
    if let Ok(bytes) = serde_json::to_vec(&list) {
        let _ = std::fs::write(path, bytes);
    }
}

fn spawn_media_control(command: crate::tasks::transport::Command) {
    std::thread::spawn(move || {
        if let Some(media) = crate::tasks::current_media() {
            if !media.app.is_empty() {
                let _ = crate::tasks::transport::execute(&crate::tasks::transport::Request {
                    app: media.app,
                    command,
                });
            }
        }
    });
}

fn spawn_cross_env(raw_cmd: &str) {
    let mut parts = raw_cmd.split_whitespace();
    let Some(exe) = parts.next() else {
        return;
    };
    let args: Vec<&str> = parts.collect();
    // Try literal command first (works if the user installed alacritty/wezterm/kitty on Windows),
    // otherwise fall back to the translated Windows equivalent (`wt.exe`, `explorer.exe`, etc.).
    // Words go through as written: some need their quotes (explorer.exe only
    // opens an `ms-screenclip://capture/video?...` link given in quotes).
    let mut literal = Command::new(exe);
    for arg in &args {
        literal.raw_arg(arg);
    }
    if literal.spawn().is_ok() {
        return;
    }
    let (mapped, mapped_args) = resolve_cross_env_command(raw_cmd);
    if mapped != exe {
        let _ = Command::new(mapped).args(mapped_args).spawn();
    }
}

pub(super) fn bind_action_to_cmd(action: &BindAction) -> WmCommand {
    match action {
        BindAction::Focus(d) => WmCommand::Focus(*d),
        BindAction::Swap(d) => WmCommand::Swap(*d),
        BindAction::Workspace(ws) => WmCommand::SwitchWorkspace(*ws),
        BindAction::WorkspaceRelative(delta) => WmCommand::SwitchWorkspaceRelative(*delta),
        BindAction::MoveToWorkspace(ws) => WmCommand::MoveToWorkspace {
            target: *ws,
            follow: true,
        },
        BindAction::MoveToWorkspaceSilent(ws) => WmCommand::MoveToWorkspace {
            target: *ws,
            follow: false,
        },
        BindAction::MoveToWorkspaceRelative(delta) => WmCommand::MoveToWorkspaceRelative {
            delta: *delta,
            follow: true,
        },
        BindAction::MoveToWorkspaceRelativeSilent(delta) => WmCommand::MoveToWorkspaceRelative {
            delta: *delta,
            follow: false,
        },
        BindAction::GroupedWorkspace { n, group, carry } => WmCommand::GroupedWorkspace {
            n: *n,
            group: *group,
            carry: *carry,
        },
        BindAction::WorkspacePlace { place, carry } => WmCommand::WorkspacePlace {
            place: *place,
            carry: *carry,
        },
        BindAction::MoveIntoGroup(dir) => WmCommand::MoveIntoGroup(*dir),
        BindAction::CenterWindow => WmCommand::CenterWindow,
        BindAction::ResizeExact(w, h) => WmCommand::ResizeExact(*w, *h),
        BindAction::PictureInPicture => WmCommand::PictureInPicture,
        BindAction::HoldDrag { resize } => WmCommand::HoldDrag { resize: *resize },
        BindAction::Pin => WmCommand::Pin,
        BindAction::ToggleSpecialWorkspace(name) => WmCommand::ToggleSpecialWorkspace(name.clone()),
        BindAction::MoveToSpecialWorkspace(name) => WmCommand::MoveToSpecialWorkspace(name.clone()),
        BindAction::FocusMonitor(d) => WmCommand::FocusMonitor(*d),
        BindAction::MoveWindowToMonitor(d) => WmCommand::MoveWindowToMonitor(*d),
        BindAction::FocusWindow(w) => WmCommand::FocusWindow(*w),
        BindAction::MoveWorkspaceToMonitor(d) => WmCommand::MoveWorkspaceToMonitor(*d),
        BindAction::CycleWindow(delta) => WmCommand::CycleWindow(*delta),
        BindAction::ToggleGroup => WmCommand::ToggleGroup,
        BindAction::LockGroup(lock) => WmCommand::LockGroup(*lock),
        BindAction::Ungroup => WmCommand::Ungroup,
        BindAction::CycleGroup(delta) => WmCommand::CycleGroup(*delta),
        BindAction::ToggleFloat => WmCommand::ToggleFloat,
        BindAction::ToggleMonocle => WmCommand::ToggleMonocle,
        BindAction::ToggleSplit => WmCommand::ToggleSplit,
        BindAction::Master(command) => WmCommand::Master(*command),
        BindAction::CycleLayout => WmCommand::CycleLayout,
        BindAction::SetLayout(m) => WmCommand::SetLayout(*m),
        BindAction::Resize(pct) => WmCommand::Resize(*pct as f32 / 100.0),
        BindAction::CloseActive => WmCommand::CloseFocused,
        BindAction::Retile => WmCommand::Retile,
        BindAction::Exec(cmd) => WmCommand::Exec(cmd.clone()),
        BindAction::ToggleLauncher => WmCommand::ToggleLauncher,
        BindAction::ToggleDashboard => WmCommand::ToggleDashboard,
        BindAction::ToggleSession => WmCommand::ToggleSession,
        BindAction::Lock => WmCommand::Lock,
        BindAction::Sleep => WmCommand::Sleep,
        BindAction::OpenClipboard => WmCommand::OpenClipboard,
        BindAction::DeleteClipboard => WmCommand::DeleteClipboard,
        BindAction::ToggleSidebar => WmCommand::ToggleSidebar,
        BindAction::ClearNotifs => WmCommand::ClearNotifs,
        BindAction::MediaToggle => WmCommand::MediaToggle,
        BindAction::MediaNext => WmCommand::MediaNext,
        BindAction::MediaPrev => WmCommand::MediaPrev,
        BindAction::AudioToggleMute => WmCommand::AudioToggleMute,
        BindAction::Brightness(d) => WmCommand::Brightness(*d),
    }
}
