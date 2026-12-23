//! Caelestia bottom-edge Launcher drawer
//! (`TermielleCaelestiaLauncher`).
//!
//! Anchored cleanly at the bottom center edge inside the concave screen frame,
//! matching upstream `caelestia-dots/shell`'s `Launcher.qml`:
//! - Results list stacked cleanly above the bottom pill search bar
//! - Instant fuzzy search over installed Windows apps (`FOLDERID_AppsFolder`)
//! - Live arithmetic calculator (`= 128*4` or `128*4`, Enter copies to clipboard)
//! - Built-in Caelestia/Hyprland commands (`>scheme ...`, `>retile`, `>sync`,
//!   `>layout`, `>dashboard`, `>session`, `>reload`)

use std::cell::RefCell;
use std::collections::HashMap;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::animation::FrameBuffer;
use crate::animation::notch::{blit_rounded, draw_rounded_rect};
use crate::launcher::calc;
use crate::launcher::files::{FileSearch, FolderSettings};
use crate::runtime::layered::present_layered;
use crate::runtime::wm::{self, WmCommand};
use crate::theme::wallpaper::CaelestiaScheme;
use std::os::windows::ffi::OsStrExt as _;
use termielle_core::{load_config, save_config_atomic};
use termielle_wm::dotfiles::LauncherSize;
use termielle_wm::schemes::PRESETS;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GLOBAL_ALLOC_FLAGS, GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_BACK, VK_DOWN, VK_ESCAPE, VK_RETURN, VK_TAB,
    VK_UP,
};
use windows::Win32::UI::Shell::{
    BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, ILGetSize, IShellItem, KF_FLAG_DEFAULT,
    SEE_MASK_FLAG_NO_UI, SEE_MASK_IDLIST, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW,
    SHGetIDListFromObject, SHGetKnownFolderItem, SIGDN_NORMALDISPLAY, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetWindowRect, HC_ACTION, HHOOK, MSLLHOOKSTRUCT, SetWindowsHookExW,
    UnhookWindowsHookEx, WH_MOUSE_LL, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_RBUTTONDOWN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetForegroundWindow, HWND_TOPMOST, IDC_HAND,
    LoadCursorW, PostThreadMessageW, RegisterClassW, SW_HIDE, SW_SHOW, SW_SHOWNORMAL, SWP_NOMOVE,
    SWP_NOSIZE, SWP_SHOWWINDOW, SetCursor, SetForegroundWindow, SetWindowPos, ShowWindow,
    WA_INACTIVE, WM_ACTIVATE, WM_APP, WM_CHAR, WM_KEYDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_SETCURSOR, WNDCLASSW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use super::anim::{DrawerAnimator, slide_offset_px};
use super::ui::{self, icon};

const LAUNCHER_CLASS: PCWSTR = w!("TermielleCaelestiaLauncher");
const LAUNCHER_SLIDE_DP: f32 = 20.0;
const WM_MOUSELEAVE: u32 = 0x02A3;
pub(crate) const MSG_LAUNCHER_INPUT: u32 = WM_APP + 45;

const SEARCH_BAR_H_DP: u32 = 46;
const PAD_DP: u32 = 14;
/// Rows kept for matching files below the apps.
const MAX_FILE_ROWS: usize = 3;

#[derive(Clone, Debug)]
struct InstalledApp {
    name: String,
    lower: String,
    idlist: Vec<u8>,
}

#[derive(Clone, Debug)]
enum LauncherAction {
    App(Vec<u8>),
    CalcCopy(String),
    Scheme(&'static str),
    SyncWallpaper,
    /// Sets the Windows wallpaper; a dynamic theme follows it.
    SetWallpaper(PathBuf),
    /// Replaces the query, keeping the launcher open.
    Query(&'static str),
    Retile,
    CycleLayout,
    SyncDotfiles,
    ToggleDashboard,
    ToggleQuickSettings,
    ToggleSession,
    ToggleSettings,
    /// A Windows shell action: lock, sleep, restart, shut down.
    Shell(crate::bar::shell::ShellAction),
    SignOut,
    /// Sets a random image from the wallpaper folder.
    RandomWallpaper,
    /// Runs a program with arguments.
    Run(Vec<String>),
    /// Opens a document found by the file index.
    OpenFile(PathBuf),
    /// Switches Windows to light (`true`) or dark mode.
    SetLightMode(bool),
}

/// What a `shell.json` launcher action's `command` does here: Caelestia's
/// own Linux commands map to their Windows equivalents, anything else runs
/// as a program.
fn map_command(command: &[String]) -> Option<LauncherAction> {
    use crate::bar::shell::ShellAction;
    let words: Vec<&str> = command.iter().map(String::as_str).collect();
    Some(match words.as_slice() {
        [] => return None,
        ["autocomplete", "wallpaper"] => LauncherAction::Query(">wallpaper "),
        ["autocomplete", "calc"] => LauncherAction::Query("= "),
        ["autocomplete", "scheme"] => LauncherAction::Query(">theme "),
        ["setMode", "light"] => LauncherAction::SetLightMode(true),
        ["setMode", "dark"] => LauncherAction::SetLightMode(false),
        // Scheme variants have no equivalent here.
        ["autocomplete", ..] | ["setMode", ..] => return None,
        ["poweroff"] => LauncherAction::Shell(ShellAction::Shutdown),
        ["reboot"] => LauncherAction::Shell(ShellAction::Restart),
        ["logout"] => LauncherAction::SignOut,
        ["loginctl", "lock-session"] => LauncherAction::Shell(ShellAction::Lock),
        ["suspendThenHibernate"] | ["systemctl", "suspend" | "suspend-then-hibernate"] => {
            LauncherAction::Shell(ShellAction::Sleep)
        }
        ["caelestia", "wallpaper", "-r"] => LauncherAction::RandomWallpaper,
        ["caelestia", "shell", "nexus", "open"] => LauncherAction::ToggleSettings,
        _ => LauncherAction::Run(command.to_vec()),
    })
}

#[derive(Clone, Debug)]
struct LauncherEntry {
    title: String,
    subtitle: String,
    badge: &'static str,
    action: LauncherAction,
}

#[derive(Clone, Debug)]
pub(crate) enum LauncherEvent {
    Char(char),
    Backspace,
    Clear,
    MoveSelection(i32),
    Activate,
    Dismiss,
    Hover(i32, i32),
    Leave,
    Click(i32, i32),
}

thread_local! {
    static LAUNCHER_TID: RefCell<u32> = const { RefCell::new(0) };
    /// The launcher window, for the outside-click watcher.
    static LAUNCHER_HWND: RefCell<HWND> = RefCell::new(HWND::default());
    static LAUNCHER_EVENTS: RefCell<Vec<LauncherEvent>> = const { RefCell::new(Vec::new()) };
    static LAUNCHER_TRACKING: RefCell<bool> = const { RefCell::new(false) };
}

pub(crate) fn set_launcher_thread_id(tid: u32) {
    LAUNCHER_TID.with(|c| *c.borrow_mut() = tid);
}

pub(crate) fn drain_launcher_events() -> Vec<LauncherEvent> {
    LAUNCHER_EVENTS.with(|c| std::mem::take(&mut *c.borrow_mut()))
}

fn push_launcher_event(ev: LauncherEvent) {
    LAUNCHER_EVENTS.with(|c| c.borrow_mut().push(ev));
    LAUNCHER_TID.with(|c| {
        let tid = *c.borrow();
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, MSG_LAUNCHER_INPUT, WPARAM(0), LPARAM(0));
            }
        }
    });
}

/// A button press outside the open launcher closes it. The click still
/// reaches what was clicked.
unsafe extern "system" fn outside_click_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let press = matches!(
        wparam.0 as u32,
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN
    );
    if code == HC_ACTION as i32 && press {
        let pt = unsafe { (*(lparam.0 as *const MSLLHOOKSTRUCT)).pt };
        let hwnd = LAUNCHER_HWND.with(|c| *c.borrow());
        let mut rect = RECT::default();
        let inside = unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok()
            && (rect.left..rect.right).contains(&pt.x)
            && (rect.top..rect.bottom).contains(&pt.y);
        if !inside {
            push_launcher_event(LauncherEvent::Dismiss);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

#[inline]
fn signed_lo(v: usize) -> i32 {
    (v as u16) as i16 as i32
}

#[inline]
fn signed_hi(v: usize) -> i32 {
    ((v >> 16) as u16) as i16 as i32
}

unsafe extern "system" fn launcher_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_SETCURSOR => {
            if let Ok(cursor) = unsafe { LoadCursorW(None, IDC_HAND) } {
                unsafe {
                    SetCursor(Some(cursor));
                }
            }
            LRESULT(1)
        }
        WM_ACTIVATE => {
            let state = (wparam.0 & 0xFFFF) as u32;
            if state == WA_INACTIVE {
                push_launcher_event(LauncherEvent::Dismiss);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            if vk == VK_ESCAPE.0 {
                push_launcher_event(LauncherEvent::Dismiss);
                return LRESULT(0);
            }
            if vk == VK_UP.0 {
                push_launcher_event(LauncherEvent::MoveSelection(-1));
                return LRESULT(0);
            }
            if vk == VK_DOWN.0 || vk == VK_TAB.0 {
                push_launcher_event(LauncherEvent::MoveSelection(1));
                return LRESULT(0);
            }
            if vk == VK_RETURN.0 {
                push_launcher_event(LauncherEvent::Activate);
                return LRESULT(0);
            }
            if vk == VK_BACK.0 {
                push_launcher_event(LauncherEvent::Backspace);
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CHAR => {
            let ch = wparam.0 as u32;
            if ch == 0x15 {
                // Ctrl+U clears the input line.
                push_launcher_event(LauncherEvent::Clear);
            } else if ch >= 0x20 {
                if let Some(c) = char::from_u32(ch) {
                    push_launcher_event(LauncherEvent::Char(c));
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            LAUNCHER_TRACKING.with(|cell| {
                if !*cell.borrow() {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    if unsafe { TrackMouseEvent(&raw mut tme) }.is_ok() {
                        *cell.borrow_mut() = true;
                    }
                }
            });
            push_launcher_event(LauncherEvent::Hover(
                signed_lo(lparam.0 as usize),
                signed_hi(lparam.0 as usize),
            ));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            LAUNCHER_TRACKING.with(|cell| *cell.borrow_mut() = false);
            push_launcher_event(LauncherEvent::Leave);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            push_launcher_event(LauncherEvent::Click(
                signed_lo(lparam.0 as usize),
                signed_hi(lparam.0 as usize),
            ));
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[derive(Clone, Debug)]
struct RowHit {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    index: usize,
}

/// Native bottom-edge Caelestia Launcher drawer.
pub(crate) struct CaelestiaLauncher {
    hwnd: HWND,
    visible: bool,
    anim: DrawerAnimator,
    target_origin: (i32, i32),
    last_scale: f32,
    previous_fg: Option<HWND>,
    /// Watches for clicks outside while open: the launcher closes on them
    /// even when Windows did not let it take focus.
    outside_click_hook: Option<HHOOK>,
    /// When a click outside closed it: the bar's launcher button, pressed to
    /// close it, must not open it again.
    clicked_away_at: Option<Instant>,
    /// Focus requests made so far for this opening; 0 once it has focus.
    focus_tries: u8,
    query: String,
    selected: usize,
    hovered: Option<usize>,
    apps: Arc<Mutex<Vec<InstalledApp>>>,
    results: Vec<LauncherEntry>,
    row_hits: Vec<RowHit>,
    frame: FrameBuffer,
    backdrop: super::backdrop::PanelBackdrop,
    /// Wallpaper images, listed once per opening on the first `>wallpaper`.
    walls: Option<Vec<PathBuf>>,
    /// Wallpaper thumbnails by path; `None` while loading or when Windows
    /// has none. Emptied when the launcher closes.
    thumbs: Thumbs,
    /// Actions from `shell.json` `launcher.actions`.
    user_actions: Vec<LauncherEntry>,
    /// The document index, started by the first search.
    files: Option<FileSearch>,
    folders: FolderSettings,
    /// The query files were last asked for, and that request's number:
    /// replies for an older one are dropped.
    file_query: String,
    file_generation: u64,
    file_hits: Vec<(String, PathBuf)>,
    /// Row width, row height and row count, from the dotfiles.
    size: LauncherSize,
}

/// A search's generation and the name and path of each match.
type FileReply = (u64, Vec<(String, PathBuf)>);

/// The newest file index reply, taken by the shell thread when woken.
static FILE_REPLY: Mutex<Option<FileReply>> = Mutex::new(None);

type Thumbs = Arc<Mutex<HashMap<ThumbKey, Option<FrameBuffer>>>>;

/// What a row's picture shows: a wallpaper image or an app's icon.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ThumbKey {
    Wallpaper(PathBuf),
    /// The app's shell item ID list.
    App(Vec<u8>),
}

impl LauncherAction {
    fn thumb_key(&self) -> Option<ThumbKey> {
        match self {
            Self::SetWallpaper(p) => Some(ThumbKey::Wallpaper(p.clone())),
            Self::App(idlist) => Some(ThumbKey::App(idlist.clone())),
            _ => None,
        }
    }
}

/// App icon size in a launcher row.
const APP_ICON_DP: u32 = 24;
const APP_ICON_PX: i32 = 48;

/// Set by the thumbnail thread when new thumbnails are ready to draw.
static THUMBS_READY: AtomicBool = AtomicBool::new(false);

/// Thumbnail size asked of Windows, in device pixels (16:9).
const THUMB_PX: (i32, i32) = (192, 108);
/// Thumbnail size in a launcher row, in dp.
const THUMB_DP: (u32, u32) = (52, 30);

impl CaelestiaLauncher {
    pub(crate) fn new() -> windows::core::Result<Self> {
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None)?.into() };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(launcher_wndproc),
            hInstance: instance,
            lpszClassName: LAUNCHER_CLASS,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }
        // Notice: NO WS_EX_NOACTIVATE — launcher takes keyboard focus cleanly when opened!
        let ex_style = WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                LAUNCHER_CLASS,
                w!("Caelestia Launcher"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(instance),
                None,
            )?
        };

        let apps = Arc::new(Mutex::new(Vec::new()));
        spawn_app_indexer(apps.clone());

        Ok(Self {
            hwnd,
            visible: false,
            anim: DrawerAnimator::default(),
            target_origin: (0, 0),
            last_scale: 1.0,
            previous_fg: None,
            outside_click_hook: None,
            clicked_away_at: None,
            focus_tries: 0,
            query: String::new(),
            selected: 0,
            hovered: None,
            apps,
            results: Vec::new(),
            row_hits: Vec::new(),
            frame: FrameBuffer::default(),
            backdrop: Default::default(),
            walls: None,
            user_actions: Vec::new(),
            thumbs: Arc::new(Mutex::new(HashMap::new())),
            files: None,
            folders: FolderSettings::default(),
            file_query: String::new(),
            file_generation: 0,
            file_hits: Vec::new(),
            size: LauncherSize::default(),
        })
    }

    pub(crate) fn set_size(&mut self, size: LauncherSize) {
        self.size = size.clamped();
    }

    fn max_rows(&self) -> usize {
        usize::from(self.size.max_shown)
    }

    /// The folders the file index covers, from the launcher settings.
    pub(crate) fn set_folders(&mut self, folders: &FolderSettings) {
        self.folders = folders.clone();
        if let Some(files) = self.files.as_mut() {
            files.configure(folders);
        }
    }

    /// Asks the file index for `query` when it changed; matches arrive later
    /// through [`Self::take_file_results`].
    fn request_files(&mut self, query: &str) {
        if query == self.file_query {
            return;
        }
        self.file_query = query.to_owned();
        self.file_hits.clear();
        self.file_generation = self.file_generation.wrapping_add(1);
        if query.is_empty() {
            return;
        }
        let tid = LAUNCHER_TID.with(|c| *c.borrow());
        let folders = &self.folders;
        let files = self.files.get_or_insert_with(|| {
            FileSearch::spawn(folders.clone(), move |generation, hits| {
                if let Ok(mut reply) = FILE_REPLY.lock() {
                    *reply = Some((generation, hits));
                }
                if tid != 0 {
                    unsafe {
                        let _ = PostThreadMessageW(tid, MSG_LAUNCHER_INPUT, WPARAM(0), LPARAM(0));
                    }
                }
            })
        });
        files.search(self.file_generation, query);
    }

    /// Shows the newest file matches; returns whether the list changed.
    pub(crate) fn take_file_results(&mut self) -> bool {
        let Some((generation, hits)) = FILE_REPLY.lock().ok().and_then(|mut r| r.take()) else {
            return false;
        };
        if !self.visible || generation != self.file_generation || hits == self.file_hits {
            return false;
        }
        self.file_hits = hits;
        self.rebuild_results();
        true
    }

    pub(crate) fn is_visible(&self) -> bool {
        self.visible
    }

    pub(crate) fn is_animating(&self) -> bool {
        self.anim.is_animating()
    }

    pub(crate) fn step_anim(&mut self) -> bool {
        self.keep_asking_for_focus();
        if !self.anim.is_active() || self.frame.pixels_pbgra.is_empty() {
            return false;
        }
        let s = self.anim.sample();
        if s.just_closed || !s.active {
            // Fully closed: free the image; the next open redraws it.
            self.frame = FrameBuffer::default();
            self.backdrop.clear();
            self.release_thumbs();
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            return false;
        }
        let dy = slide_offset_px(s.progress, LAUNCHER_SLIDE_DP, self.last_scale);
        let _ = present_layered(
            self.hwnd,
            &self.frame,
            (self.target_origin.0, self.target_origin.1 + dy),
            s.alpha,
        );
        s.animating
    }

    pub(crate) fn toggle(&mut self) -> bool {
        let just_clicked_away = self
            .clicked_away_at
            .is_some_and(|at| at.elapsed() < Duration::from_millis(400));
        if !self.visible && just_clicked_away {
            return false;
        }
        if self.visible {
            self.hide(true);
        } else {
            self.open();
        }
        self.visible
    }

    pub(crate) fn open(&mut self) {
        let fg = unsafe { GetForegroundWindow() };
        self.previous_fg = if !fg.0.is_null() && fg != self.hwnd {
            Some(fg)
        } else {
            None
        };
        self.query.clear();
        self.selected = 0;
        self.hovered = None;
        self.walls = None;
        self.rebuild_results();
        self.visible = true;
        self.anim.open();
        if self.outside_click_hook.is_none() {
            LAUNCHER_HWND.with(|c| *c.borrow_mut() = self.hwnd);
            self.outside_click_hook =
                unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(outside_click_proc), None, 0) }.ok();
        }
    }

    fn remove_outside_click_hook(&mut self) {
        if let Some(hook) = self.outside_click_hook.take() {
            let _ = unsafe { UnhookWindowsHookEx(hook) };
        }
    }

    /// While opening: asks again for focus if Windows refused it, and logs
    /// when it never came.
    fn keep_asking_for_focus(&mut self) {
        const MAX_TRIES: u8 = 8;
        if self.focus_tries == 0 || !self.visible {
            return;
        }
        if unsafe { GetForegroundWindow() } == self.hwnd {
            self.focus_tries = 0;
        } else if self.focus_tries >= MAX_TRIES {
            crate::runtime::log_window_error(
                crate::log::LogEvent::FocusFailed,
                i32::from(MAX_TRIES),
            );
            self.focus_tries = 0;
        } else {
            self.focus_tries += 1;
            let _ = crate::runtime::layered::force_foreground(self.hwnd);
        }
    }

    pub(crate) fn hide(&mut self, restore_focus: bool) {
        if !self.visible {
            return;
        }
        self.visible = false;
        self.hovered = None;
        self.anim.close();
        self.focus_tries = 0;
        self.remove_outside_click_hook();
        // Late file replies are for a closed launcher.
        self.file_query.clear();
        self.file_hits.clear();
        self.file_generation = self.file_generation.wrapping_add(1);
        unsafe {
            if restore_focus {
                if let Some(prev) = self.previous_fg.take() {
                    let _ = SetForegroundWindow(prev);
                }
            } else {
                self.previous_fg = None;
            }
        }
    }

    pub(crate) fn hide_immediate(&mut self) {
        self.visible = false;
        self.hovered = None;
        self.previous_fg = None;
        self.anim.snap_closed();
        self.frame = FrameBuffer::default();
        self.backdrop.clear();
        self.release_thumbs();
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }

    /// Processes a queued keyboard/mouse event. Returns `true` if a repaint is needed.
    pub(crate) fn handle_event(&mut self, ev: LauncherEvent) -> bool {
        if !self.visible {
            return false;
        }
        match ev {
            // Focus stays with whatever was clicked.
            LauncherEvent::Dismiss => {
                if self.visible {
                    self.clicked_away_at = Some(Instant::now());
                }
                self.hide(false);
                false
            }
            LauncherEvent::Char(c) => {
                if self.query.len() < 120 {
                    self.query.push(c);
                    self.selected = 0;
                    self.rebuild_results();
                }
                true
            }
            LauncherEvent::Backspace => {
                if self.query.pop().is_some() {
                    self.selected = 0;
                    self.rebuild_results();
                    true
                } else {
                    false
                }
            }
            LauncherEvent::Clear => {
                if !self.query.is_empty() {
                    self.query.clear();
                    self.selected = 0;
                    self.rebuild_results();
                    true
                } else {
                    false
                }
            }
            LauncherEvent::MoveSelection(delta) => {
                let len = self.results.len();
                if len == 0 {
                    return false;
                }
                let next = (self.selected as i32 + delta).rem_euclid(len as i32) as usize;
                if next != self.selected {
                    self.selected = next;
                    true
                } else {
                    false
                }
            }
            LauncherEvent::Hover(x, y) => {
                let inv = 1.0 / self.last_scale.max(0.5);
                let lx = (x as f32 * inv).round() as i32;
                let ly = (y as f32 * inv).round() as i32;
                let hit = self
                    .row_hits
                    .iter()
                    .find(|r| lx >= r.x && lx < r.x + r.w && ly >= r.y && ly < r.y + r.h)
                    .map(|r| r.index);
                if hit != self.hovered {
                    self.hovered = hit;
                    if let Some(idx) = hit {
                        self.selected = idx;
                    }
                    true
                } else {
                    false
                }
            }
            LauncherEvent::Leave => {
                if self.hovered.is_some() {
                    self.hovered = None;
                    true
                } else {
                    false
                }
            }
            LauncherEvent::Click(x, y) => {
                let inv = 1.0 / self.last_scale.max(0.5);
                let lx = (x as f32 * inv).round() as i32;
                let ly = (y as f32 * inv).round() as i32;
                if let Some(hit) = self
                    .row_hits
                    .iter()
                    .find(|r| lx >= r.x && lx < r.x + r.w && ly >= r.y && ly < r.y + r.h)
                {
                    self.selected = hit.index;
                    return self.execute_selected();
                }
                false
            }
            LauncherEvent::Activate => self.execute_selected(),
        }
    }

    /// Starts loading thumbnails for the wallpaper rows in `rows` that have
    /// none yet, on one short-lived thread.
    fn load_thumbs(&self, rows: &[LauncherEntry]) {
        let todo: Vec<ThumbKey> = {
            let Ok(mut cache) = self.thumbs.lock() else {
                return;
            };
            let todo: Vec<ThumbKey> = rows
                .iter()
                .filter_map(|r| r.action.thumb_key())
                .filter(|k| !cache.contains_key(k))
                .collect();
            for p in &todo {
                cache.insert(p.clone(), None);
            }
            todo
        };
        if todo.is_empty() {
            return;
        }
        let cache = Arc::clone(&self.thumbs);
        let tid = LAUNCHER_TID.with(|c| *c.borrow());
        let _ = std::thread::Builder::new()
            .name("termielle-thumbs".into())
            .spawn(move || {
                let _com = crate::apartment::Apartment::new(
                    windows::Win32::System::WinRT::RO_INIT_SINGLETHREADED,
                );
                for key in todo {
                    let thumb = match &key {
                        ThumbKey::Wallpaper(path) => read_thumbnail(path),
                        ThumbKey::App(idlist) => read_app_icon(idlist),
                    };
                    if let Ok(mut c) = cache.lock() {
                        c.insert(key, thumb);
                    }
                }
                THUMBS_READY.store(true, Ordering::Release);
                if tid != 0 {
                    unsafe {
                        let _ = PostThreadMessageW(tid, MSG_LAUNCHER_INPUT, WPARAM(0), LPARAM(0));
                    }
                }
            });
    }

    fn release_thumbs(&self) {
        if let Ok(mut c) = self.thumbs.lock() {
            *c = HashMap::new();
        }
    }

    /// Runs the selected entry. Returns `true` when the launcher stays open
    /// and must redraw.
    fn execute_selected(&mut self) -> bool {
        let Some(entry) = self.results.get(self.selected).cloned() else {
            self.hide(true);
            return false;
        };
        if let LauncherAction::Query(query) = entry.action {
            self.query = query.to_owned();
            self.selected = 0;
            self.rebuild_results();
            return true;
        }
        let restores_focus = matches!(
            entry.action,
            LauncherAction::CalcCopy(_)
                | LauncherAction::Scheme(_)
                | LauncherAction::SyncWallpaper
                | LauncherAction::SetWallpaper(_)
                | LauncherAction::Retile
                | LauncherAction::CycleLayout
                | LauncherAction::SyncDotfiles
        );
        self.hide(restores_focus);
        match entry.action {
            LauncherAction::App(idlist) => {
                std::thread::spawn(move || {
                    let _ = launch_app_idlist(&idlist);
                });
            }
            LauncherAction::OpenFile(path) => {
                if let Some(files) = self.files.as_ref() {
                    files.opened(path.clone());
                }
                std::thread::spawn(move || {
                    let _ = open_file(&path);
                });
            }
            LauncherAction::CalcCopy(formatted) => {
                copy_text_to_clipboard(&formatted);
            }
            LauncherAction::Scheme(id) => match super::theming::choose_scheme(id) {
                Ok(_) => {
                    super::push_notification("Theme Applied", format!("Caelestia scheme: {id}"))
                }
                Err(error) => super::push_notification("Theme Not Applied", error),
            },
            LauncherAction::SyncWallpaper => {
                super::theming::spawn_sync_wallpaper();
            }
            LauncherAction::SetWallpaper(path) => super::theming::spawn_pick_wallpaper(path),
            LauncherAction::Query(_) => {}
            LauncherAction::Retile => {
                let _ = wm::dispatch(WmCommand::Retile);
            }
            LauncherAction::CycleLayout => {
                let _ = wm::dispatch(WmCommand::CycleLayout);
            }
            LauncherAction::SyncDotfiles => {
                let paths = crate::paths::RuntimePaths::current();
                if let Some(cfg_path) = paths.config_path() {
                    if let Ok(mut cfg) = load_config(&cfg_path) {
                        if crate::runtime::dotfiles::apply_synced_dotfiles(&mut cfg).is_ok() {
                            let _ = save_config_atomic(&cfg_path, &cfg);
                        }
                    }
                }
            }
            LauncherAction::ToggleDashboard => {
                super::toggle_dashboard();
            }
            LauncherAction::ToggleQuickSettings => {
                super::toggle_quick_settings();
            }
            LauncherAction::ToggleSession => {
                super::toggle_session();
            }
            LauncherAction::ToggleSettings => {
                super::toggle_settings();
            }
            LauncherAction::Shell(crate::bar::shell::ShellAction::Lock) => super::lock_screen(),
            LauncherAction::Shell(action) => crate::bar::shell::activate(action),
            LauncherAction::SignOut => {
                let _ = std::process::Command::new("shutdown.exe").arg("/l").spawn();
            }
            LauncherAction::RandomWallpaper => {
                let walls = list_wallpapers();
                if walls.is_empty() {
                    super::push_notification(
                        "No wallpapers found",
                        "Put images in Pictures\\Wallpapers",
                    );
                } else {
                    let pick = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.subsec_nanos() as usize)
                        % walls.len();
                    super::theming::spawn_pick_wallpaper(walls[pick].clone());
                }
            }
            LauncherAction::SetLightMode(light) => set_light_mode(light),
            LauncherAction::Run(command) => {
                if let Some((program, args)) = command.split_first() {
                    if let Err(err) = std::process::Command::new(program).args(args).spawn() {
                        super::push_notification(
                            "Launcher action failed",
                            format!("{program}: {err}"),
                        );
                    }
                }
            }
        }
        false
    }

    /// Takes the launcher actions `shell.json` defines.
    pub(crate) fn set_user_actions(&mut self, defs: &[termielle_wm::dotfiles::LauncherActionDef]) {
        self.user_actions = defs
            .iter()
            .filter_map(|d| {
                Some(LauncherEntry {
                    title: d.name.clone(),
                    subtitle: d.description.clone(),
                    badge: "Action",
                    action: map_command(&d.command)?,
                })
            })
            .collect();
    }

    /// `shell.json` actions first, then the built-in commands.
    fn commands(&self) -> Vec<LauncherEntry> {
        let mut list = self.user_actions.clone();
        list.extend(builtin_commands());
        list
    }

    fn rebuild_results(&mut self) {
        let max_rows = self.max_rows();
        let raw = self.query.trim();
        let mut out: Vec<LauncherEntry> = Vec::new();

        // 1. Arithmetic evaluator (either `= 2+2` or direct `128 * 4`).
        let calc_expr = raw.strip_prefix('=').unwrap_or(raw).trim();
        if let Some(val) = calc::evaluate(calc_expr) {
            let formatted = calc::format(val);
            out.push(LauncherEntry {
                title: format!("= {formatted}"),
                subtitle: format!("Copy result of {calc_expr} to clipboard"),
                badge: "Result",
                action: LauncherAction::CalcCopy(formatted),
            });
        }

        // 2. Shell / Hyprland commands (`>cmd` mode or explicit command prefix).
        let cmd_mode = raw.starts_with('>');
        let cmd_query = raw.strip_prefix('>').unwrap_or(raw).trim().to_lowercase();
        if cmd_mode {
            // `>wallpaper [filter]` lists wallpaper images, as in Caelestia.
            if let Some(filter) = cmd_query.strip_prefix("wallpaper") {
                let filter = filter.trim();
                let walls = self.walls.get_or_insert_with(list_wallpapers);
                for path in walls.iter() {
                    let name = path
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if filter.is_empty() || fuzzy_score(filter, &name.to_lowercase()).is_some() {
                        out.push(LauncherEntry {
                            title: name,
                            subtitle: path
                                .parent()
                                .map(|p| p.display().to_string())
                                .unwrap_or_default(),
                            badge: "Wallpaper",
                            action: LauncherAction::SetWallpaper(path.clone()),
                        });
                        if out.len() >= max_rows {
                            break;
                        }
                    }
                }
                let none_found = walls.is_empty();
                self.load_thumbs(&out);
                if none_found {
                    out.push(LauncherEntry {
                        title: "No wallpapers found".to_string(),
                        subtitle: "Put images in Pictures\\Wallpapers".to_string(),
                        badge: "Wallpaper",
                        action: LauncherAction::Query(">wallpaper "),
                    });
                }
                self.results = out;
                self.selected = self.selected.min(self.results.len().saturating_sub(1));
                return;
            }
            for cmd in self.commands() {
                if cmd_query.is_empty()
                    || fuzzy_score(&cmd_query, &cmd.title.to_lowercase()).is_some()
                    || fuzzy_score(&cmd_query, &cmd.subtitle.to_lowercase()).is_some()
                {
                    out.push(cmd);
                }
            }
            out.truncate(max_rows);
            self.results = out;
            self.selected = self.selected.min(self.results.len().saturating_sub(1));
            return;
        }

        // 3. Installed Windows applications (fuzzy ranked), leaving rows for
        // matching files.
        let q_lower = raw.to_lowercase();
        let typed = raw.to_owned();
        self.request_files(&typed);
        let app_rows = max_rows - self.file_hits.len().min(MAX_FILE_ROWS.min(max_rows / 2));
        let apps_guard = self.apps.lock().unwrap_or_else(|e| e.into_inner());
        let mut scored: Vec<(i32, &InstalledApp)> = if q_lower.is_empty() {
            apps_guard
                .iter()
                .take(max_rows)
                .map(|app| (0, app))
                .collect()
        } else {
            let mut matches: Vec<(i32, &InstalledApp)> = apps_guard
                .iter()
                .filter_map(|app| fuzzy_score(&q_lower, &app.lower).map(|s| (s, app)))
                .collect();
            matches.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.lower.cmp(&b.1.lower)));
            matches.truncate(max_rows);
            matches
        };

        for (_, app) in scored.drain(..) {
            if out.len() >= app_rows {
                break;
            }
            out.push(LauncherEntry {
                title: app.name.clone(),
                subtitle: "Application".to_string(),
                badge: "App",
                action: LauncherAction::App(app.idlist.clone()),
            });
        }
        drop(apps_guard);

        // If user typed something matching a shell command when apps are sparse, append commands.
        if !q_lower.is_empty() && out.len() < max_rows {
            for cmd in self.commands() {
                if out.len() >= app_rows {
                    break;
                }
                if fuzzy_score(&q_lower, &cmd.title.to_lowercase()).is_some() {
                    out.push(cmd);
                }
            }
        }

        // 4. Documents from the file index, best first.
        for (name, path) in &self.file_hits {
            if out.len() >= max_rows {
                break;
            }
            out.push(LauncherEntry {
                title: name.clone(),
                subtitle: path
                    .parent()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
                badge: "File",
                action: LauncherAction::OpenFile(path.clone()),
            });
        }

        self.load_thumbs(&out);
        self.results = out;
        self.selected = self.selected.min(self.results.len().saturating_sub(1));
    }

    /// Renders and positions the bottom-edge Launcher drawer.
    pub(crate) fn present(
        &mut self,
        monitor: RECT,
        scale: f32,
        left_inset_dp: u32,
        bottom_inset_dp: u32,
        scheme: CaelestiaScheme,
        activate_focus: bool,
    ) {
        if !self.visible {
            return;
        }
        let rows = self.results.len().max(1);
        let w_dp = self.size.item_width + PAD_DP * 2;
        let row_h = self.size.item_height;
        let h_dp = PAD_DP * 2 + (rows as u32) * row_h + 10 + SEARCH_BAR_H_DP;
        let w_px = (w_dp as f32 * scale).round() as u32;
        let h_px = (h_dp as f32 * scale).round() as u32;
        self.last_scale = scale;

        let left_px = (left_inset_dp as f32 * scale).round() as i32;
        let edge_px = (bottom_inset_dp as f32 * scale).round() as i32;
        let avail_w = (monitor.right - monitor.left - left_px - edge_px).max(w_px as i32);
        let gap_px = (6.0 * scale).round() as i32;
        let win_x = monitor.left + left_px + (avail_w - w_px as i32) / 2;
        let win_y = monitor.bottom - edge_px - h_px as i32 - gap_px;

        paint_launcher_surface(
            &mut self.frame,
            &mut self.row_hits,
            &self.results,
            &self.query,
            self.selected,
            self.hovered,
            &self.thumbs.lock().unwrap_or_else(|e| e.into_inner()),
            w_dp,
            h_dp,
            row_h,
            scale,
            scheme,
        );
        self.target_origin = (win_x, win_y);
        self.backdrop.put_under(&mut self.frame, (win_x, win_y));
        let s = self.anim.sample();
        let dy = slide_offset_px(s.progress, LAUNCHER_SLIDE_DP, scale);
        let _ = present_layered(self.hwnd, &self.frame, (win_x, win_y + dy), s.alpha);

        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE,
            );
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            // A plain request is refused while another app has the keyboard,
            // so the launcher would show but not take typing.
            if activate_focus {
                let _ = crate::runtime::layered::force_foreground(self.hwnd);
                self.focus_tries = 1;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_launcher_surface(
    frame: &mut FrameBuffer,
    row_hits: &mut Vec<RowHit>,
    results: &[LauncherEntry],
    query: &str,
    selected: usize,
    hovered: Option<usize>,
    thumbs: &HashMap<ThumbKey, Option<FrameBuffer>>,
    w_dp: u32,
    h_dp: u32,
    row_h: u32,
    scale: f32,
    scheme: CaelestiaScheme,
) {
    let w_px = (w_dp as f32 * scale).round() as u32;
    let h_px = (h_dp as f32 * scale).round() as u32;
    frame.resize_cleared(w_px, h_px, scale);
    row_hits.clear();

    // NOTE: `draw_rounded_rect` and the `ui` text functions accept logical dp
    // coordinates and scale internally by `frame.scale` — never pre-scale here!
    let pad = PAD_DP as i32;
    ui::panel(frame, w_dp, h_dp, scheme);
    let inner_w = w_dp.saturating_sub(PAD_DP * 2);

    if results.is_empty() {
        let empty_msg = if query.trim().is_empty() {
            "Looking for your apps\u{2026}"
        } else {
            "Nothing found. Try a sum like 12*4, or > for commands"
        };
        ui::text(
            frame,
            empty_msg,
            (pad + 10, pad, inner_w.saturating_sub(20), row_h),
            ui::TITLE,
            false,
            scheme.secondary,
        );
    } else {
        for (idx, entry) in results.iter().enumerate() {
            let ry = pad + (idx as i32) * (row_h as i32);
            let is_sel = idx == selected;
            let is_hov = hovered == Some(idx);

            if is_sel || is_hov {
                let bg = if is_sel {
                    scheme.selection
                } else {
                    scheme.surface
                };
                ui::fill(
                    frame,
                    (pad, ry + 2, inner_w, row_h.saturating_sub(4)),
                    14,
                    bg,
                );
            }

            let badge_w = 72u32;
            let badge_x = pad + inner_w as i32 - badge_w as i32 - 16;
            ui::right(
                frame,
                entry.badge,
                (badge_x, ry, badge_w, row_h),
                ui::CAPTION,
                false,
                scheme.secondary,
            );

            // Wallpaper rows lead with the image's thumbnail.
            let mut text_x = pad + 14;
            if let LauncherAction::SetWallpaper(path) = &entry.action {
                let (tw, th) = THUMB_DP;
                let ty = ry + ((row_h - th) / 2) as i32;
                match thumbs.get(&ThumbKey::Wallpaper(path.clone())) {
                    Some(Some(thumb)) => blit_rounded(frame, thumb, text_x, ty, tw, th, 6),
                    _ => draw_rounded_rect(frame, text_x, ty, tw, th, 6, scheme.raised, ui::CLEAR),
                }
                text_x += tw as i32 + 10;
            } else if let LauncherAction::App(idlist) = &entry.action {
                // App rows lead with the app's icon once it has loaded.
                let ty = ry + ((row_h - APP_ICON_DP) / 2) as i32;
                match thumbs.get(&ThumbKey::App(idlist.clone())) {
                    Some(Some(image)) => crate::animation::notch::blit_scaled(
                        frame,
                        image,
                        text_x,
                        ty,
                        APP_ICON_DP,
                        APP_ICON_DP,
                    ),
                    // The app has no icon of its own.
                    Some(None) => ui::centred(
                        frame,
                        icon::WINDOW,
                        (text_x, ry, APP_ICON_DP, row_h),
                        ui::ICON_ROW,
                        false,
                        scheme.accent,
                    ),
                    None => {}
                }
                text_x += APP_ICON_DP as i32 + 12;
            } else {
                ui::centred(
                    frame,
                    badge_icon(entry.badge),
                    (text_x, ry, APP_ICON_DP, row_h),
                    ui::ICON_ROW,
                    false,
                    scheme.accent,
                );
                text_x += APP_ICON_DP as i32 + 12;
            }

            let text_w = (badge_x - text_x - 8).max(40) as u32;
            let line = ry + row_h as i32 / 2;
            ui::text(
                frame,
                &entry.title,
                (text_x, line - 19, text_w, 20),
                ui::TITLE,
                is_sel,
                scheme.primary,
            );
            ui::text(
                frame,
                &entry.subtitle,
                (text_x, line + 1, text_w, 17),
                ui::CAPTION,
                false,
                scheme.secondary,
            );

            row_hits.push(RowHit {
                x: pad,
                y: ry,
                w: inner_w as i32,
                h: row_h as i32,
                index: idx,
            });
        }
    }

    let search_y = h_dp as i32 - pad - SEARCH_BAR_H_DP as i32;
    let bar = (pad, search_y, inner_w, SEARCH_BAR_H_DP);
    ui::fill(frame, bar, SEARCH_BAR_H_DP / 2, scheme.surface);
    ui::centred(
        frame,
        icon::SEARCH,
        (pad + 12, search_y, 24, SEARCH_BAR_H_DP),
        ui::ICON_ROW,
        false,
        scheme.accent,
    );
    let input = (pad + 48, search_y, inner_w - 68, SEARCH_BAR_H_DP);
    if query.is_empty() {
        ui::text(
            frame,
            "Search apps and files, or type > for commands",
            input,
            ui::TITLE,
            false,
            scheme.secondary,
        );
    } else {
        ui::text(
            frame,
            &format!("{query}|"),
            input,
            ui::TITLE,
            false,
            scheme.primary,
        );
    }
}

/// The icon a row without an image of its own leads with.
fn badge_icon(badge: &str) -> &'static str {
    match badge {
        "App" => icon::WINDOW,
        "Result" => icon::CALCULATOR,
        "File" => icon::FILE,
        "Theme" | "Wallpaper" => icon::PALETTE,
        "Session" => icon::POWER,
        _ => icon::COMMAND,
    }
}

impl Drop for CaelestiaLauncher {
    fn drop(&mut self) {
        self.remove_outside_click_hook();
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

/// Whether thumbnails arrived since the last call; the launcher redraws then.
pub(crate) fn take_thumbs_ready() -> bool {
    THUMBS_READY.swap(false, Ordering::AcqRel)
}

/// A wallpaper's thumbnail from the Windows shell, which keeps its own cache.
/// An installed app's icon from its shell item.
fn read_app_icon(idlist: &[u8]) -> Option<FrameBuffer> {
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromIDList, SIIGBF_ICONONLY,
    };
    let factory: IShellItemImageFactory =
        unsafe { SHCreateItemFromIDList(idlist.as_ptr().cast::<ITEMIDLIST>()) }.ok()?;
    let size = SIZE {
        cx: APP_ICON_PX,
        cy: APP_ICON_PX,
    };
    let bitmap = unsafe { factory.GetImage(size, SIIGBF_ICONONLY) }.ok()?;
    crate::tasks::frame_from_bitmap(bitmap, APP_ICON_PX)
}

fn read_thumbnail(path: &Path) -> Option<FrameBuffer> {
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_RESIZETOFIT,
    };
    let wide = crate::win_util::encode_wide(&path.to_string_lossy());
    let factory: IShellItemImageFactory =
        unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }.ok()?;
    let size = SIZE {
        cx: THUMB_PX.0,
        cy: THUMB_PX.1,
    };
    let bitmap = unsafe { factory.GetImage(size, SIIGBF_RESIZETOFIT) }.ok()?;
    let frame = crate::tasks::frame_from_bitmap(bitmap, 512)?;
    Some(crop_to_aspect(&frame, THUMB_DP.0, THUMB_DP.1))
}

/// The centre of `src` cut to the `aw`:`ah` shape, so a thumbnail fills its
/// slot without stretching.
fn crop_to_aspect(src: &FrameBuffer, aw: u32, ah: u32) -> FrameBuffer {
    let (w, h) = (src.width, src.height);
    let (cw, ch) = if u64::from(w) * u64::from(ah) > u64::from(h) * u64::from(aw) {
        ((h * aw / ah).max(1), h)
    } else {
        (w, (w * ah / aw).max(1))
    };
    let (x0, y0) = ((w - cw) / 2, (h - ch) / 2);
    let mut out = FrameBuffer::default();
    out.resize_cleared(cw, ch, src.scale);
    for row in 0..ch {
        let s = (((y0 + row) * w + x0) * 4) as usize;
        let d = (row * cw * 4) as usize;
        out.pixels_pbgra[d..d + cw as usize * 4]
            .copy_from_slice(&src.pixels_pbgra[s..s + cw as usize * 4]);
    }
    out
}

const WALLPAPER_EXTENSIONS: [&str; 5] = ["jpg", "jpeg", "png", "bmp", "webp"];
const MAX_WALLPAPERS: usize = 500;

/// Caelestia's wallpaper folder (`~/Pictures/Wallpapers`), or Windows' own
/// wallpapers while that folder holds no images.
fn list_wallpapers() -> Vec<PathBuf> {
    let mine = std::env::var_os("USERPROFILE")
        .map(|home| images_in(&PathBuf::from(home).join("Pictures").join("Wallpapers")))
        .unwrap_or_default();
    if !mine.is_empty() {
        return mine;
    }
    let windir =
        std::env::var_os("WINDIR").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    images_in(&windir.join("Web").join("Wallpaper"))
}

/// Image files in `root` and its direct subfolders, sorted by path.
fn images_in(root: &Path) -> Vec<PathBuf> {
    let is_image = |p: &Path| {
        p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            WALLPAPER_EXTENSIONS
                .iter()
                .any(|x| e.eq_ignore_ascii_case(x))
        })
    };
    let mut found = Vec::new();
    let mut dirs = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() && depth == 0 => dirs.push((path, 1)),
                Ok(t) if t.is_file() && is_image(&path) => found.push(path),
                _ => {}
            }
        }
    }
    found.sort();
    found.truncate(MAX_WALLPAPERS);
    found
}

/// Switches Windows apps and the system between light and dark, as the
/// Settings app does, and tells running apps.
fn set_light_mode(light: bool) {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, REG_DWORD, RegSetKeyValueW};
    use windows::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    };
    let value = u32::from(light).to_le_bytes();
    let key =
        windows::core::w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
    for name in [
        windows::core::w!("AppsUseLightTheme"),
        windows::core::w!("SystemUsesLightTheme"),
    ] {
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key,
                name,
                REG_DWORD.0,
                Some(value.as_ptr().cast()),
                4,
            )
        };
        if status.is_err() {
            super::push_notification("Could not change light/dark mode", format!("{status:?}"));
            return;
        }
    }
    let area = windows::core::w!("ImmersiveColorSet");
    unsafe {
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            windows::Win32::Foundation::WPARAM(0),
            windows::Win32::Foundation::LPARAM(area.as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            200,
            None,
        );
    }
}

fn builtin_commands() -> Vec<LauncherEntry> {
    let mut list = vec![
        LauncherEntry {
            title: "Retile Windows".to_string(),
            subtitle: "Recompute Hyprland layout on all monitors".to_string(),
            badge: "Command",
            action: LauncherAction::Retile,
        },
        LauncherEntry {
            title: "Cycle Layout (Dwindle / Master / Monocle)".to_string(),
            subtitle: "Switch active workspace tiling layout".to_string(),
            badge: "Command",
            action: LauncherAction::CycleLayout,
        },
        LauncherEntry {
            title: "Sync Hyprland & Caelestia Dotfiles".to_string(),
            subtitle: "Reload ~/.config/hypr and ~/.config/caelestia".to_string(),
            badge: "Command",
            action: LauncherAction::SyncDotfiles,
        },
        LauncherEntry {
            title: "Sync Wallpaper Palette (Matugen M3)".to_string(),
            subtitle: "Extract OKLCH palette from Windows wallpaper to scheme.json".to_string(),
            badge: "Theme",
            action: LauncherAction::SyncWallpaper,
        },
        LauncherEntry {
            title: "Choose Wallpaper".to_string(),
            subtitle: "Pick an image from Pictures\\Wallpapers (>wallpaper)".to_string(),
            badge: "Theme",
            action: LauncherAction::Query(">wallpaper "),
        },
        LauncherEntry {
            title: "Toggle Quick Settings (Audio / Network / DND)".to_string(),
            subtitle: "Open Caelestia bottom-left Quick Settings popout".to_string(),
            badge: "Session",
            action: LauncherAction::ToggleQuickSettings,
        },
        LauncherEntry {
            title: "Toggle Caelestia Dashboard".to_string(),
            subtitle: "Open top-edge telemetry & scheme drawer".to_string(),
            badge: "Command",
            action: LauncherAction::ToggleDashboard,
        },
        LauncherEntry {
            title: "Toggle Session / Power Menu".to_string(),
            subtitle: "Lock, Sleep, Sign Out, Reboot, Shutdown".to_string(),
            badge: "Command",
            action: LauncherAction::ToggleSession,
        },
    ];
    for preset in PRESETS {
        list.push(LauncherEntry {
            title: format!("Theme: {}", preset.label),
            subtitle: format!("Apply Caelestia scheme `{}` live", preset.id),
            badge: "Theme",
            action: LauncherAction::Scheme(preset.id),
        });
    }
    list
}

/// Lightweight fuzzy scorer: prefix match > word-boundary match > subsequence.
fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    if candidate == query {
        return Some(1000);
    }
    if candidate.starts_with(query) {
        return Some(800 - candidate.len() as i32);
    }
    if let Some(pos) = candidate.find(query) {
        let word_start = pos == 0
            || candidate.as_bytes()[pos - 1].is_ascii_whitespace()
            || candidate.as_bytes()[pos - 1] == b'-'
            || candidate.as_bytes()[pos - 1] == b'_';
        return Some(if word_start { 650 } else { 450 } - pos as i32);
    }
    // Subsequence match
    let mut score = 200i32;
    let mut q_chars = query.chars().peekable();
    let mut prev_matched = false;
    for (idx, c) in candidate.chars().enumerate() {
        if q_chars.peek() == Some(&c) {
            q_chars.next();
            if prev_matched {
                score += 12;
            }
            if idx == 0 {
                score += 20;
            }
            prev_matched = true;
        } else {
            prev_matched = false;
        }
    }
    if q_chars.peek().is_none() {
        Some(score - candidate.len() as i32)
    } else {
        None
    }
}

fn spawn_app_indexer(dest: Arc<Mutex<Vec<InstalledApp>>>) {
    std::thread::Builder::new()
        .name("caelestia-app-index".into())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            }
            if let Ok(list) = enumerate_apps_folder() {
                if let Ok(mut guard) = dest.lock() {
                    *guard = list;
                }
            }
            unsafe {
                CoUninitialize();
            }
        })
        .ok();
}

fn enumerate_apps_folder() -> windows::core::Result<Vec<InstalledApp>> {
    unsafe {
        let folder: IShellItem = SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)?;
        let items: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
        let mut apps = Vec::new();
        loop {
            let mut batch = [None];
            let mut fetched = 0;
            items.Next(&mut batch, Some(&mut fetched))?;
            let Some(item) = batch[0].take().filter(|_| fetched != 0) else {
                break;
            };
            let Ok(display) = item.GetDisplayName(SIGDN_NORMALDISPLAY) else {
                continue;
            };
            let name = display.to_string().unwrap_or_default();
            CoTaskMemFree(Some(display.0.cast()));
            let trimmed = name.trim();
            if trimmed.is_empty() || trimmed.to_lowercase().starts_with("uninstall") {
                continue;
            }
            let Ok(id) = SHGetIDListFromObject(&item) else {
                continue;
            };
            let idlist =
                std::slice::from_raw_parts(id.cast::<u8>(), ILGetSize(Some(id)) as usize).to_vec();
            CoTaskMemFree(Some(id.cast()));
            apps.push(InstalledApp {
                name: trimmed.to_string(),
                lower: trimmed.to_lowercase(),
                idlist,
            });
        }
        apps.sort_by(|a, b| a.lower.cmp(&b.lower));
        apps.dedup_by(|a, b| a.lower == b.lower);
        Ok(apps)
    }
}

/// Opens a document with its default app, if it is still there.
fn open_file(path: &Path) -> windows::core::Result<()> {
    if !crate::launcher::files::available(path) {
        return Err(windows::core::Error::from_hresult(
            windows::core::HRESULT::from_win32(2),
        ));
    }
    let file: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
            lpVerb: w!("open"),
            lpFile: PCWSTR(file.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        let res = ShellExecuteExW(&raw mut info);
        CoUninitialize();
        res
    }
}

fn launch_app_idlist(idlist: &[u8]) -> windows::core::Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_IDLIST | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
            lpIDList: idlist.as_ptr() as *mut _,
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        let res = ShellExecuteExW(&raw mut info);
        CoUninitialize();
        res
    }
}

fn copy_text_to_clipboard(text: &str) {
    let utf16: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let bytes = utf16.len() * size_of::<u16>();
    unsafe {
        if OpenClipboard(None).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(hmem) = GlobalAlloc(GLOBAL_ALLOC_FLAGS(GMEM_MOVEABLE.0), bytes) {
            let ptr = GlobalLock(hmem);
            if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr.cast::<u16>(), utf16.len());
                let _ = GlobalUnlock(hmem);
                // CF_UNICODETEXT = 13
                let _ = SetClipboardData(13, Some(windows::Win32::Foundation::HANDLE(hmem.0)));
            }
        }
        let _ = CloseClipboard();
    }
}

/// A launcher image with made-up results, for the design previews.
#[cfg(test)]
pub(super) fn sample_frame(scheme: CaelestiaScheme, scale: f32, query: &str) -> FrameBuffer {
    let entry = |title: &str, subtitle: &str, badge, action| LauncherEntry {
        title: title.to_owned(),
        subtitle: subtitle.to_owned(),
        badge,
        action,
    };
    let results = if query == "zzz" {
        Vec::new()
    } else {
        vec![
            entry(
                "Firefox",
                "Application",
                "App",
                LauncherAction::App(vec![1]),
            ),
            entry("Files", "Application", "App", LauncherAction::App(vec![2])),
            entry(
                "Retile windows",
                "Lay the current workspace out again",
                "Command",
                LauncherAction::Retile,
            ),
            entry(
                "Tokyo Night",
                "Colour scheme",
                "Theme",
                LauncherAction::Scheme("tokyonight"),
            ),
            entry(
                "quarterly-report.docx",
                "Documents",
                "File",
                LauncherAction::CalcCopy(String::new()),
            ),
        ]
    };
    let size = LauncherSize::default();
    let (w, row_h) = (size.item_width + PAD_DP * 2, size.item_height);
    let h = PAD_DP * 2 + results.len().max(1) as u32 * row_h + 10 + SEARCH_BAR_H_DP;
    let mut frame = FrameBuffer::default();
    paint_launcher_surface(
        &mut frame,
        &mut Vec::new(),
        &results,
        query,
        0,
        Some(2),
        &HashMap::new(),
        w,
        h,
        row_h,
        scale,
        scheme,
    );
    frame
}

#[cfg(test)]
mod tests {
    /// A launcher with no window, showing `apps`, with `files` as the file
    /// index's last reply for `query`.
    fn launcher_with(apps: &[&str], query: &str, files: &[&str]) -> super::CaelestiaLauncher {
        use super::*;
        let apps = apps
            .iter()
            .map(|name| InstalledApp {
                name: (*name).into(),
                lower: name.to_lowercase(),
                idlist: Vec::new(),
            })
            .collect();
        CaelestiaLauncher {
            hwnd: HWND::default(),
            visible: true,
            anim: DrawerAnimator::default(),
            target_origin: (0, 0),
            last_scale: 1.0,
            previous_fg: None,
            outside_click_hook: None,
            clicked_away_at: None,
            focus_tries: 0,
            query: query.into(),
            selected: 0,
            hovered: None,
            apps: Arc::new(Mutex::new(apps)),
            results: Vec::new(),
            row_hits: Vec::new(),
            frame: FrameBuffer::default(),
            backdrop: Default::default(),
            walls: None,
            // Fake apps have no shell item: their icon counts as already read.
            thumbs: Arc::new(Mutex::new(HashMap::from([(
                ThumbKey::App(Vec::new()),
                None,
            )]))),
            user_actions: Vec::new(),
            files: None,
            folders: FolderSettings::default(),
            file_query: query.into(),
            file_generation: 1,
            size: LauncherSize::default(),
            file_hits: files
                .iter()
                .map(|name| ((*name).into(), PathBuf::from(format!("C:\\Docs\\{name}"))))
                .collect(),
        }
    }

    #[test]
    fn matching_files_get_rows_below_the_apps() {
        let apps = [
            "Report Tool",
            "Report Viewer",
            "Reporter",
            "Reports",
            "Reportly",
            "Reporting",
            "Reportage",
        ];
        let mut l = launcher_with(
            &apps,
            "report",
            &["report.docx", "report-old.pdf", "report.xlsx", "report.txt"],
        );
        l.rebuild_results();
        let badges: Vec<&str> = l.results.iter().map(|e| e.badge).collect();
        assert_eq!(badges, ["App", "App", "App", "App", "File", "File", "File"]);
        assert!(
            matches!(&l.results[4].action, super::LauncherAction::OpenFile(p) if p.ends_with("report.docx"))
        );
        assert_eq!(l.results[4].subtitle, "C:\\Docs");

        // With no file matches the apps keep every row.
        let mut l = launcher_with(&apps, "report", &[]);
        l.rebuild_results();
        assert!(l.results.iter().all(|e| e.badge == "App") && l.results.len() == 7);
    }

    #[test]
    fn a_click_away_closes_it_and_the_same_press_does_not_reopen_it() {
        let mut l = launcher_with(&["Notepad"], "", &[]);
        l.handle_event(super::LauncherEvent::Dismiss);
        assert!(!l.is_visible());
        // The bar's launcher button, pressed to close it, toggles right after.
        assert!(!l.toggle());
        assert!(!l.is_visible());
    }

    #[test]
    fn a_file_reply_for_an_older_query_is_dropped() {
        let mut l = launcher_with(&["Notepad"], "note", &[]);
        *super::FILE_REPLY.lock().unwrap() =
            Some((0, vec![("notes.txt".into(), "C:\\notes.txt".into())]));
        assert!(!l.take_file_results(), "reply 0 is older than request 1");
        *super::FILE_REPLY.lock().unwrap() =
            Some((1, vec![("notes.txt".into(), "C:\\notes.txt".into())]));
        assert!(l.take_file_results());
        assert!(
            l.results
                .iter()
                .any(|e| e.badge == "File" && e.title == "notes.txt")
        );
    }

    #[test]
    fn caelestia_commands_map_to_windows_actions() {
        use super::{LauncherAction, map_command};
        use crate::bar::shell::ShellAction;
        let cmd = |w: &[&str]| map_command(&w.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(matches!(
            cmd(&["loginctl", "lock-session"]),
            Some(LauncherAction::Shell(ShellAction::Lock))
        ));
        assert!(matches!(
            cmd(&["poweroff"]),
            Some(LauncherAction::Shell(ShellAction::Shutdown))
        ));
        assert!(matches!(
            cmd(&["caelestia", "wallpaper", "-r"]),
            Some(LauncherAction::RandomWallpaper)
        ));
        assert!(matches!(
            cmd(&["autocomplete", "wallpaper"]),
            Some(LauncherAction::Query(">wallpaper "))
        ));
        assert!(matches!(
            cmd(&["autocomplete", "scheme"]),
            Some(LauncherAction::Query(">theme "))
        ));
        assert!(matches!(
            cmd(&["setMode", "dark"]),
            Some(LauncherAction::SetLightMode(false))
        ));
        assert!(cmd(&["autocomplete", "variant"]).is_none());
        assert!(
            matches!(cmd(&["notepad.exe", "a.txt"]), Some(LauncherAction::Run(c)) if c == ["notepad.exe", "a.txt"])
        );
        assert!(cmd(&[]).is_none());
    }

    use super::*;

    #[test]
    fn launcher_paints_bottom_search_bar_unclipped_at_hidpi() {
        let mut frame = FrameBuffer::default();
        let mut hits = Vec::new();
        let results = vec![LauncherEntry {
            title: "Alacritty".to_string(),
            subtitle: "Application".to_string(),
            badge: "App",
            action: LauncherAction::Retile,
        }];
        let size = termielle_wm::dotfiles::LauncherSize::default();
        let h_dp = PAD_DP * 2 + size.item_height + 10 + SEARCH_BAR_H_DP;
        paint_launcher_surface(
            &mut frame,
            &mut hits,
            &results,
            "ala",
            0,
            None,
            &HashMap::new(),
            size.item_width + PAD_DP * 2,
            h_dp,
            size.item_height,
            1.25,
            CaelestiaScheme::default(),
        );
        // Rightmost inner edge (just inside rounded border) must be painted, not cropped.
        let mid_y = frame.height / 2;
        let right_x = frame.width - 8;
        let idx = ((mid_y * frame.width + right_x) * 4) as usize;
        assert!(frame.pixels_pbgra[idx + 3] >= 200);
        // Bottom search pill center must be painted inside the frame.
        let search_y = frame.height - 28;
        let center_x = frame.width / 2;
        let sidx = ((search_y * frame.width + center_x) * 4) as usize;
        assert!(frame.pixels_pbgra[sidx + 3] >= 200);
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn fuzzy_ranks_exact_and_prefix_above_subsequence() {
        let exact = fuzzy_score("chrome", "chrome").unwrap();
        let prefix = fuzzy_score("chr", "chrome").unwrap();
        let sub = fuzzy_score("crm", "chrome").unwrap();
        assert!(exact > prefix);
        assert!(prefix > sub);
        assert!(fuzzy_score("xyz", "chrome").is_none());
    }

    #[test]
    fn wallpaper_listing_finds_images_one_folder_deep() {
        let root = std::env::temp_dir().join(format!("termielle-walls-{}", std::process::id()));
        let deep = root.join("sub").join("deeper");
        std::fs::create_dir_all(&deep).unwrap();
        for f in ["b.PNG", "a.jpg", "notes.txt"] {
            std::fs::write(root.join(f), b"x").unwrap();
        }
        std::fs::write(root.join("sub").join("c.webp"), b"x").unwrap();
        std::fs::write(deep.join("too-deep.jpg"), b"x").unwrap();
        let names: Vec<String> = images_in(&root)
            .iter()
            .map(|p| p.strip_prefix(&root).unwrap().display().to_string())
            .collect();
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(names, ["a.jpg", "b.PNG", "sub\\c.webp"]);
    }

    #[test]
    fn thumbnails_are_cropped_to_the_slot_shape_from_the_centre() {
        let mut tall = FrameBuffer::default();
        tall.resize_cleared(4, 10, 1.0);
        // Mark row 4, the middle row of the 2-row crop window (rows 4..6).
        let row = 4 * 4 * 4;
        tall.pixels_pbgra[row..row + 4].copy_from_slice(&[1, 2, 3, 255]);
        let out = crop_to_aspect(&tall, 2, 1);
        assert_eq!((out.width, out.height), (4, 2));
        assert_eq!(&out.pixels_pbgra[0..4], &[1, 2, 3, 255]);

        let mut wide = FrameBuffer::default();
        wide.resize_cleared(20, 5, 1.0);
        let out = crop_to_aspect(&wide, 2, 1);
        assert_eq!((out.width, out.height), (10, 5));
    }
}
