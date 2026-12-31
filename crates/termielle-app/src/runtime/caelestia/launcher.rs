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

use std::cell::{Cell, RefCell};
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
use termielle_wm::dotfiles::{AppList, LauncherSize};
use termielle_wm::schemes::PRESETS;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::Ime::{
    CANDIDATEFORM, CFS_EXCLUDE, CFS_POINT, COMPOSITIONFORM, CPS_CANCEL, GCS_COMPSTR, GCS_RESULTSTR,
    HIMC, IME_COMPOSITION_STRING, ISC_SHOWUICOMPOSITIONWINDOW, ImmGetCompositionStringW,
    ImmGetContext, ImmNotifyIME, ImmReleaseContext, ImmSetCandidateWindow, ImmSetCompositionWindow,
    NI_COMPOSITIONSTR,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, SetFocus, VK_BACK, VK_DOWN, VK_ESCAPE, VK_PROCESSKEY, VK_RETURN, VK_TAB, VK_UP,
};
use windows::Win32::UI::Shell::{
    BHID_EnumItems, BHID_SFUIObject, FOLDERID_AppsFolder, GIL_FORSHELL, GIL_NOTFILENAME,
    IEnumShellItems, IExtractIconW, ILGetSize, IShellItem, KF_FLAG_DEFAULT, SEE_MASK_FLAG_NO_UI,
    SEE_MASK_IDLIST, SEE_MASK_NOASYNC, SHDefExtractIconW, SHELLEXECUTEINFOW, SHGetIDListFromObject,
    SHGetKnownFolderItem, SIGDN_NORMALDISPLAY, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, DefWindowProcW, DestroyWindow, GetForegroundWindow,
    HWND_TOPMOST, IDC_HAND, LoadCursorW, PostThreadMessageW, SW_HIDE, SW_SHOW, SW_SHOWNORMAL,
    SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetCursor, SetForegroundWindow, SetWindowPos,
    ShowWindow, WA_INACTIVE, WM_ACTIVATE, WM_APP, WM_CHAR, WM_IME_COMPOSITION,
    WM_IME_ENDCOMPOSITION, WM_IME_SETCONTEXT, WM_KEYDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCHITTEST,
    WM_SETCURSOR, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DestroyIcon, GetWindowRect, HC_ACTION, HHOOK, HICON, MSLLHOOKSTRUCT,
    SetWindowsHookExW, UnhookWindowsHookEx, WH_MOUSE_LL, WM_LBUTTONDOWN, WM_MBUTTONDOWN,
    WM_RBUTTONDOWN,
};
use windows::core::{Interface, PCWSTR, w};

use super::anim::{DrawerAnimator, slide_offset_px};
use super::compose::{self, ComposedPanel};
use super::input::InputQueue;
use super::panel_window::PanelWindow;
use super::space;
use super::ui::{self, icon};

const LAUNCHER_CLASS: PCWSTR = w!("TermielleCaelestiaLauncher");
const LAUNCHER_SLIDE_DP: f32 = 20.0;
const WM_MOUSELEAVE: u32 = 0x02A3;
pub(crate) const MSG_LAUNCHER_INPUT: u32 = WM_APP + 45;

const SEARCH_BAR_H_DP: u32 = 46;
/// The launcher's width and height in dp when it shows `rows` rows.
fn size_dp(size: &termielle_wm::dotfiles::LauncherSize, rows: usize) -> (u32, u32) {
    let pads = space::panel() as u32 * 2;
    let rows_h = rows.max(1) as u32 * size.item_height + space::gap(space::M) as u32;
    (size.item_width + pads, pads + rows_h + SEARCH_BAR_H_DP)
}

/// Rows kept for matching files below the apps.
const MAX_FILE_ROWS: usize = 3;

#[derive(Clone, Debug)]
struct InstalledApp {
    name: String,
    lower: String,
    idlist: Vec<u8>,
}

/// The apps to list for `query`, best match first and favourites ahead of
/// equal matches. Hidden apps never show.
fn matching_apps<'a>(
    apps: &'a [InstalledApp],
    query: &str,
    hidden: &AppList,
    favourites: &AppList,
) -> Vec<&'a InstalledApp> {
    let mut found: Vec<_> = apps
        .iter()
        .filter_map(|app| {
            let score = if query.is_empty() {
                0
            } else {
                fuzzy_score(query, &app.lower)?
            };
            let key = (std::cmp::Reverse(score), !favourites.contains(&app.name));
            (!hidden.contains(&app.name)).then_some((key, app))
        })
        .collect();
    if query.is_empty() {
        found.sort_by_key(|(key, _)| *key);
    } else {
        found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.lower.cmp(&b.1.lower)));
    }
    found.into_iter().map(|(_, app)| app).collect()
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
    /// Switches workspace & focuses an already-open window.
    FocusWindow(termielle_wm::snapshot::WindowId),
    /// Copies a previous clipboard history entry back to the clipboard.
    CopyClipboard(u64),
    /// Removes one entry from the clipboard history.
    DeleteClipboard(u64),
    /// Clears the in-memory clipboard history.
    ClearClipboard,
    /// Launches the non-blocking screen color picker.
    StartColorPicker,
    /// Starts a countdown timer in the Dynamic Island.
    StartTimer {
        seconds: u64,
        label: String,
    },
    /// Stops any active countdown timer.
    StopTimer,
    /// Opens the live workspace overview (`Super+Tab`).
    ToggleOverview,
    /// Toggles automatic Windows Light/Dark theme tracking.
    ToggleAutoLightDark,
    /// Toggles showing the desktop via Explorer's `Shell_TrayWnd`.
    ToggleDesktop,
    /// Opens Windows' Run dialog via Explorer's `Shell_TrayWnd`.
    RunDialog,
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
    ImePreedit(String),
    ImeCommit(String),
    ImeEnd,
    Backspace,
    Clear,
    MoveSelection(i32),
    Activate,
    Dismiss,
    Hover(i32, i32),
    Leave,
    Press(i32, i32),
    Click(i32, i32),
}

thread_local! {
    /// The launcher window, for the outside-click watcher.
    static LAUNCHER_HWND: RefCell<HWND> = RefCell::new(HWND::default());
    static HIGH_SURROGATE: Cell<u16> = const { Cell::new(0) };
    static INPUT: InputQueue<LauncherEvent> = const { InputQueue::new(MSG_LAUNCHER_INPUT) };
}

/// Decodes a `WM_CHAR` UTF-16 code unit, pairing high and low surrogates.
fn decode_wm_char(high: &mut u16, code_unit: u16) -> Option<char> {
    if (0xD800..0xDC00).contains(&code_unit) {
        *high = code_unit;
        return None;
    }
    if (0xDC00..0xE000).contains(&code_unit) {
        let hi = std::mem::take(high);
        if hi == 0 {
            return None;
        }
        return char::decode_utf16([hi, code_unit]).next()?.ok();
    }
    *high = 0;
    char::from_u32(u32::from(code_unit))
}

unsafe fn read_ime_string(ctx: HIMC, kind: IME_COMPOSITION_STRING) -> Option<String> {
    let bytes = unsafe { ImmGetCompositionStringW(ctx, kind, None, 0) };
    if bytes < 0 {
        return None;
    }
    if bytes == 0 {
        return Some(String::new());
    }
    let mut buf = vec![0u16; bytes as usize / 2];
    let got =
        unsafe { ImmGetCompositionStringW(ctx, kind, Some(buf.as_mut_ptr().cast()), bytes as u32) };
    if got < 0 {
        return None;
    }
    buf.truncate(got as usize / 2);
    Some(String::from_utf16_lossy(&buf))
}

fn cancel_ime(hwnd: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    unsafe {
        let ctx = ImmGetContext(hwnd);
        if !ctx.is_invalid() {
            let _ = ImmNotifyIME(ctx, NI_COMPOSITIONSTR, CPS_CANCEL, 0);
            let _ = ImmReleaseContext(hwnd, ctx);
        }
    }
}

fn place_ime_candidate(hwnd: HWND, x: i32, y: i32, height: i32) {
    if hwnd.0.is_null() {
        return;
    }
    unsafe {
        let ctx = ImmGetContext(hwnd);
        if !ctx.is_invalid() {
            let pt = POINT { x, y };
            let _ = ImmSetCompositionWindow(
                ctx,
                &COMPOSITIONFORM {
                    dwStyle: CFS_POINT,
                    ptCurrentPos: pt,
                    rcArea: RECT::default(),
                },
            );
            let _ = ImmSetCandidateWindow(
                ctx,
                &CANDIDATEFORM {
                    dwIndex: 0,
                    dwStyle: CFS_EXCLUDE,
                    ptCurrentPos: pt,
                    rcArea: RECT {
                        left: x,
                        top: y,
                        right: x + 1,
                        bottom: y + height + 3,
                    },
                },
            );
            let _ = ImmReleaseContext(hwnd, ctx);
        }
    }
}

pub(crate) fn drain_launcher_events() -> Vec<LauncherEvent> {
    INPUT.with(InputQueue::drain)
}

fn push_launcher_event(ev: LauncherEvent) {
    INPUT.with(|q| q.push(ev));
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
        let pad = compose::shadow_inset(hwnd);
        let inside = unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok()
            && (rect.left + pad..rect.right - pad).contains(&pt.x)
            && (rect.top + pad..rect.bottom - pad).contains(&pt.y);
        if !inside {
            push_launcher_event(LauncherEvent::Dismiss);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn launcher_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => {
            if let Some(hit) = compose::hit_test_shadow(hwnd, lparam) {
                return hit;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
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
            if vk == VK_PROCESSKEY.0 {
                // Handled by the active IME; do not fire launcher navigation keys.
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            }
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
        WM_IME_SETCONTEXT => {
            // Render preedit inline; keep the IME candidate list window visible.
            let flags = lparam.0 & !(ISC_SHOWUICOMPOSITIONWINDOW as isize);
            unsafe { DefWindowProcW(hwnd, msg, wparam, LPARAM(flags)) }
        }
        WM_IME_COMPOSITION => {
            let flags = lparam.0 as u32;
            unsafe {
                let ctx = ImmGetContext(hwnd);
                if !ctx.is_invalid() {
                    if flags & GCS_RESULTSTR.0 != 0 {
                        if let Some(s) = read_ime_string(ctx, GCS_RESULTSTR) {
                            push_launcher_event(LauncherEvent::ImeCommit(s));
                        }
                    }
                    if flags & GCS_COMPSTR.0 != 0 {
                        if let Some(s) = read_ime_string(ctx, GCS_COMPSTR) {
                            push_launcher_event(LauncherEvent::ImePreedit(s));
                        }
                    } else if flags == 0 {
                        push_launcher_event(LauncherEvent::ImePreedit(String::new()));
                    }
                    let _ = ImmReleaseContext(hwnd, ctx);
                }
            }
            LRESULT(0)
        }
        WM_IME_ENDCOMPOSITION => {
            push_launcher_event(LauncherEvent::ImeEnd);
            LRESULT(0)
        }
        WM_CHAR => {
            let unit = wparam.0 as u16;
            if unit == 0x15 {
                HIGH_SURROGATE.set(0);
                // Ctrl+U clears the input line.
                push_launcher_event(LauncherEvent::Clear);
            } else if let Some(c) = HIGH_SURROGATE.with(|cell| {
                let mut high = cell.get();
                let ch = decode_wm_char(&mut high, unit);
                cell.set(high);
                ch
            }) {
                if c >= ' ' {
                    push_launcher_event(LauncherEvent::Char(c));
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            INPUT.with(|q| q.track_leave(hwnd));
            let (x, y) = compose::content_xy(hwnd, lparam);
            push_launcher_event(LauncherEvent::Hover(x, y));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            INPUT.with(|q| q.left(LauncherEvent::Leave));
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = compose::content_xy(hwnd, lparam);
            push_launcher_event(LauncherEvent::Press(x, y));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = compose::content_xy(hwnd, lparam);
            push_launcher_event(LauncherEvent::Click(x, y));
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[derive(Clone, Copy, Debug)]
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
    last_accent: [u8; 4],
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
    ime_preedit: String,
    selected: usize,
    hovered: Option<usize>,
    apps: Arc<Mutex<Vec<InstalledApp>>>,
    results: Vec<LauncherEntry>,
    row_hits: Vec<RowHit>,
    frame: FrameBuffer,
    composed: Option<ComposedPanel>,
    /// Wallpaper images, listed once per opening on the first `>wallpaper`.
    walls: Option<Vec<PathBuf>>,
    /// Wallpaper thumbnails by path; `None` while loading or when Windows
    /// has none. Emptied when the launcher closes.
    thumbs: Thumbs,
    /// Actions from `shell.json` `launcher.actions`.
    user_actions: Vec<LauncherEntry>,
    hidden: AppList,
    favourites: AppList,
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
    /// When an app or file was just launched, stores the previous foreground
    /// window so the shell can promote the newly opened window (or restore
    /// focus if nothing appears).
    pending_launch: Option<Option<HWND>>,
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
        let (hwnd, composed) = PanelWindow {
            class: LAUNCHER_CLASS,
            wndproc: Some(launcher_wndproc),
            title: w!("Caelestia Launcher"),
            // Notice: NO WS_EX_NOACTIVATE — launcher takes keyboard focus cleanly when opened!
            ex_style: WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            shadow: true,
            mark_fallback: false,
        }
        .create()?;

        let apps = Arc::new(Mutex::new(Vec::new()));
        spawn_app_indexer(apps.clone());

        Ok(Self {
            hwnd,
            visible: false,
            anim: DrawerAnimator::default(),
            target_origin: (0, 0),
            last_scale: 1.0,
            last_accent: [255, 255, 255, 255],
            previous_fg: None,
            outside_click_hook: None,
            clicked_away_at: None,
            focus_tries: 0,
            query: String::new(),
            ime_preedit: String::new(),
            selected: 0,
            hovered: None,
            apps,
            results: Vec::new(),
            row_hits: Vec::new(),
            frame: FrameBuffer::default(),
            composed,
            walls: None,
            user_actions: Vec::new(),
            hidden: AppList::default(),
            favourites: AppList::default(),
            thumbs: Arc::new(Mutex::new(HashMap::new())),
            files: None,
            folders: FolderSettings::default(),
            file_query: String::new(),
            file_generation: 0,
            file_hits: Vec::new(),
            size: LauncherSize::default(),
            pending_launch: None,
        })
    }

    /// Takes any pending app/file launch handoff requested by [`Self::execute_selected`].
    pub(crate) fn take_pending_launch(&mut self) -> Option<Option<HWND>> {
        self.pending_launch.take()
    }

    pub(crate) fn set_app_lists(&mut self, hidden: &[String], favourites: &[String]) {
        self.hidden = AppList::new(hidden);
        self.favourites = AppList::new(favourites);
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
        let tid = unsafe { GetCurrentThreadId() };
        let folders = &self.folders;
        let files = self.files.get_or_insert_with(|| {
            FileSearch::spawn(folders.clone(), move |generation, hits| {
                if let Ok(mut reply) = FILE_REPLY.lock() {
                    *reply = Some((generation, hits));
                }
                unsafe {
                    let _ = PostThreadMessageW(tid, MSG_LAUNCHER_INPUT, WPARAM(0), LPARAM(0));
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
        self.focus_tries > 0
            || match self.composed.as_ref() {
                Some(panel) => panel.needs_tick(&self.anim),
                None => self.anim.is_animating(),
            }
    }

    pub(crate) fn step_anim(&mut self) -> bool {
        self.keep_asking_for_focus();
        if let Some(panel) = self.composed.as_mut() {
            if panel.check_close_done(&self.anim, (0.0, LAUNCHER_SLIDE_DP), self.last_scale) {
                self.anim.snap_closed();
                self.frame = FrameBuffer::default();
                panel.hide(&self.anim);
                self.release_thumbs();
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
                return false;
            }
            return self.focus_tries > 0 || panel.needs_tick(&self.anim);
        }
        if !self.anim.is_active() || self.frame.pixels_pbgra.is_empty() {
            return false;
        }
        let s = self.anim.sample();
        if s.just_closed || !s.active {
            // Fully closed: free the image; the next open redraws it.
            self.frame = FrameBuffer::default();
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
        self.focus_tries > 0 || s.animating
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
        self.open_with_query("");
    }

    pub(crate) fn open_with_query(&mut self, initial: &str) {
        let fg = unsafe { GetForegroundWindow() };
        self.previous_fg = if !fg.0.is_null() && fg != self.hwnd {
            Some(fg)
        } else {
            None
        };
        self.query = initial.to_owned();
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
            if unsafe { GetFocus() } != self.hwnd {
                let _ = unsafe { SetFocus(Some(self.hwnd)) };
            }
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
        self.ime_preedit.clear();
        cancel_ime(self.hwnd);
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
        self.ime_preedit.clear();
        cancel_ime(self.hwnd);
        self.anim.snap_closed();
        self.frame = FrameBuffer::default();
        if let Some(panel) = self.composed.as_mut() {
            panel.hide(&self.anim);
        }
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
                if self.query.chars().count() < 120 {
                    self.query.push(c);
                    self.selected = 0;
                    self.rebuild_results();
                }
                true
            }
            LauncherEvent::ImePreedit(s) => {
                if self.ime_preedit != s {
                    self.ime_preedit = s;
                    true
                } else {
                    false
                }
            }
            LauncherEvent::ImeCommit(s) => {
                self.ime_preedit.clear();
                let room = 120usize.saturating_sub(self.query.chars().count());
                let mut added = false;
                for c in s.chars().take(room) {
                    if !c.is_control() {
                        self.query.push(c);
                        added = true;
                    }
                }
                if added {
                    self.selected = 0;
                    self.rebuild_results();
                }
                true
            }
            LauncherEvent::ImeEnd => {
                if !self.ime_preedit.is_empty() {
                    self.ime_preedit.clear();
                    true
                } else {
                    false
                }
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
                let had_preedit = !self.ime_preedit.is_empty();
                self.ime_preedit.clear();
                if had_preedit {
                    cancel_ime(self.hwnd);
                }
                if !self.query.is_empty() || had_preedit {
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
                if let Some(panel) = self.composed.as_mut() {
                    panel.squeeze_highlight(0.0);
                }
                if self.hovered.is_some() {
                    self.hovered = None;
                    true
                } else {
                    false
                }
            }
            LauncherEvent::Press(x, y) => {
                let scale = self.last_scale.max(0.5);
                let inv = 1.0 / scale;
                let lx = (x as f32 * inv).round() as i32;
                let ly = (y as f32 * inv).round() as i32;
                if self
                    .row_hits
                    .iter()
                    .any(|r| lx >= r.x && lx < r.x + r.w && ly >= r.y && ly < r.y + r.h)
                    && let Some(panel) = self.composed.as_mut()
                {
                    panel.squeeze_highlight(3.0 * scale);
                }
                false
            }
            LauncherEvent::Click(x, y) => {
                if let Some(panel) = self.composed.as_mut() {
                    panel.squeeze_highlight(0.0);
                }
                let scale = self.last_scale.max(0.5);
                let inv = 1.0 / scale;
                let lx = (x as f32 * inv).round() as i32;
                let ly = (y as f32 * inv).round() as i32;
                if let Some(hit) = self
                    .row_hits
                    .iter()
                    .find(|r| lx >= r.x && lx < r.x + r.w && ly >= r.y && ly < r.y + r.h)
                    .copied()
                {
                    if let Some(panel) = self.composed.as_mut() {
                        let [b, g, r, _] = self.last_accent;
                        panel.bloom(
                            (
                                hit.x as f32 * scale,
                                (hit.y + 2) as f32 * scale,
                                hit.w as f32 * scale,
                                (hit.h - 4).max(1) as f32 * scale,
                            ),
                            14.0 * scale,
                            (x as f32, y as f32),
                            [b, g, r, 95],
                        );
                    }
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
        let tid = unsafe { GetCurrentThreadId() };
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
                unsafe {
                    let _ = PostThreadMessageW(tid, MSG_LAUNCHER_INPUT, WPARAM(0), LPARAM(0));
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
                | LauncherAction::CopyClipboard(_)
                | LauncherAction::DeleteClipboard(_)
                | LauncherAction::ClearClipboard
                | LauncherAction::StartColorPicker
                | LauncherAction::StartTimer { .. }
                | LauncherAction::StopTimer
                | LauncherAction::ToggleAutoLightDark
        );
        if matches!(
            entry.action,
            LauncherAction::App(_) | LauncherAction::OpenFile(_)
        ) {
            unsafe {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
            }
            self.pending_launch = Some(self.previous_fg);
        }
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
            LauncherAction::SignOut => crate::bar::shell::sign_out(),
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
            LauncherAction::FocusWindow(win) => {
                let _ = wm::dispatch(WmCommand::FocusWindow(win));
            }
            LauncherAction::CopyClipboard(id) => {
                if termielle_platform::clipboard::ClipboardHistory::copy_entry(id) {
                    super::push_notification("Clipboard", "Copied entry to clipboard");
                }
            }
            LauncherAction::DeleteClipboard(id) => {
                termielle_platform::clipboard::ClipboardHistory::remove(id);
                super::push_notification("Clipboard", "Entry deleted");
            }
            LauncherAction::ClearClipboard => {
                termielle_platform::clipboard::ClipboardHistory::clear();
                super::push_notification("Clipboard", "History cleared");
            }
            LauncherAction::StartColorPicker => super::start_color_picker(),
            LauncherAction::StartTimer { seconds, label } => super::start_timer(seconds, label),
            LauncherAction::StopTimer => super::stop_timer(),
            LauncherAction::ToggleOverview => {
                let _ = super::toggle_overview();
            }
            LauncherAction::ToggleAutoLightDark => super::toggle_auto_light_dark(),
            LauncherAction::ToggleDesktop => {
                let _ = crate::bar::appbar::toggle_desktop();
            }
            LauncherAction::RunDialog => {
                std::thread::spawn(|| {
                    let _ = crate::bar::appbar::run_dialog();
                });
            }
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
        } else if let Some(conv) = calc::convert(calc_expr) {
            out.push(LauncherEntry {
                title: conv.display,
                subtitle: conv.subtitle,
                badge: "Convert",
                action: LauncherAction::CalcCopy(conv.copy_value),
            });
        }

        // 2. Shell / Hyprland commands (`>cmd` mode or explicit command prefix).
        let cmd_mode = raw.starts_with('>');
        let cmd_query = raw.strip_prefix('>').unwrap_or(raw).trim().to_lowercase();
        if cmd_mode {
            // `>clip [filter]` searches live clipboard history; `>clip -d
            // [filter]` picks an entry to delete.
            if let Some(filter_raw) = cmd_query.strip_prefix("clip") {
                if filter_raw.is_empty() || filter_raw.starts_with(' ') {
                    let filter = filter_raw.trim();
                    let (delete, filter) = match filter.strip_prefix("-d") {
                        Some(rest) if rest.is_empty() || rest.starts_with(' ') => {
                            (true, rest.trim())
                        }
                        _ => (false, filter),
                    };
                    if filter == "clear" && !delete {
                        out.push(LauncherEntry {
                            title: "Clear Clipboard History".to_owned(),
                            subtitle: "Remove all saved clipboard entries".to_owned(),
                            badge: "Clip",
                            action: LauncherAction::ClearClipboard,
                        });
                    } else {
                        for entry in termielle_platform::clipboard::ClipboardHistory::entries() {
                            if filter.is_empty()
                                || fuzzy_score(filter, &entry.preview.to_lowercase()).is_some()
                            {
                                out.push(LauncherEntry {
                                    title: entry.preview,
                                    subtitle: if delete {
                                        "Press Enter to delete".to_owned()
                                    } else if entry.is_image {
                                        "Image snapshot (text paste unavailable)".to_owned()
                                    } else {
                                        "Press Enter to copy".to_owned()
                                    },
                                    badge: "Clip",
                                    action: if delete {
                                        LauncherAction::DeleteClipboard(entry.id)
                                    } else {
                                        LauncherAction::CopyClipboard(entry.id)
                                    },
                                });
                                if out.len() >= max_rows {
                                    break;
                                }
                            }
                        }
                        if out.is_empty() {
                            out.push(LauncherEntry {
                                title: "Clipboard history is empty".to_owned(),
                                subtitle: "Copy text to save it (secrets are ignored)".to_owned(),
                                badge: "Clip",
                                action: LauncherAction::Query(">clip "),
                            });
                        }
                    }
                    self.results = out;
                    self.selected = self.selected.min(self.results.len().saturating_sub(1));
                    return;
                }
            }
            // `>timer [spec]` starts/stops a countdown timer in the Dynamic Island.
            if let Some(spec_raw) = cmd_query.strip_prefix("timer") {
                if spec_raw.is_empty() || spec_raw.starts_with(' ') {
                    let spec = raw
                        .strip_prefix('>')
                        .unwrap_or(raw)
                        .trim()
                        .get(5..)
                        .unwrap_or("")
                        .trim();
                    if spec.eq_ignore_ascii_case("stop") {
                        out.push(LauncherEntry {
                            title: "Stop Active Timer".to_owned(),
                            subtitle: "Dismiss countdown from Dynamic Island".to_owned(),
                            badge: "Timer",
                            action: LauncherAction::StopTimer,
                        });
                    } else if let Some((secs, label)) = parse_timer_duration(spec) {
                        out.push(LauncherEntry {
                            title: format!("Start {} — {label}", format_timer_secs(secs)),
                            subtitle: "Shows live countdown in Dynamic Island".to_owned(),
                            badge: "Timer",
                            action: LauncherAction::StartTimer {
                                seconds: secs,
                                label,
                            },
                        });
                    } else {
                        for (secs, label) in
                            [(25 * 60, "Pomodoro"), (10 * 60, "Focus"), (5 * 60, "Break")]
                        {
                            out.push(LauncherEntry {
                                title: format!("{} — {label}", format_timer_secs(secs)),
                                subtitle: "Or type >timer 15m / >timer 5m30s Tea".to_owned(),
                                badge: "Timer",
                                action: LauncherAction::StartTimer {
                                    seconds: secs,
                                    label: label.to_owned(),
                                },
                            });
                        }
                        if super::has_active_timer() {
                            out.push(LauncherEntry {
                                title: "Stop Active Timer".to_owned(),
                                subtitle: "Dismiss countdown from Dynamic Island".to_owned(),
                                badge: "Timer",
                                action: LauncherAction::StopTimer,
                            });
                        }
                    }
                    self.results = out;
                    self.selected = self.selected.min(self.results.len().saturating_sub(1));
                    return;
                }
            }
            if cmd_query == "pick" {
                out.push(LauncherEntry {
                    title: "Pick Color From Screen".to_owned(),
                    subtitle: "Click any pixel to copy #RRGGBB (Esc/right-click cancels)"
                        .to_owned(),
                    badge: "Color",
                    action: LauncherAction::StartColorPicker,
                });
                self.results = out;
                self.selected = 0;
                return;
            }
            if cmd_query == "overview" {
                out.push(LauncherEntry {
                    title: "Open Workspace Overview".to_owned(),
                    subtitle: "Live thumbnails across workspaces (Super+Tab)".to_owned(),
                    badge: "Command",
                    action: LauncherAction::ToggleOverview,
                });
                self.results = out;
                self.selected = 0;
                return;
            }
            if cmd_query == "theme auto" {
                out.push(LauncherEntry {
                    title: "Toggle Auto Light/Dark Theme".to_owned(),
                    subtitle: "Follow Windows AppsUseLightTheme setting automatically".to_owned(),
                    badge: "Theme",
                    action: LauncherAction::ToggleAutoLightDark,
                });
                self.results = out;
                self.selected = 0;
                return;
            }
            if cmd_query == "desktop" {
                out.push(LauncherEntry {
                    title: "Show Desktop".to_owned(),
                    subtitle: "Toggle desktop via Explorer (works with hidden taskbar)".to_owned(),
                    badge: "Command",
                    action: LauncherAction::ToggleDesktop,
                });
                self.results = out;
                self.selected = 0;
                return;
            }
            if cmd_query == "run" {
                out.push(LauncherEntry {
                    title: "Run Dialog".to_owned(),
                    subtitle: "Open Windows Run dialog via Explorer".to_owned(),
                    badge: "Command",
                    action: LauncherAction::RunDialog,
                });
                self.results = out;
                self.selected = 0;
                return;
            }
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
        for app in matching_apps(&apps_guard, &q_lower, &self.hidden, &self.favourites) {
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

        // If user typed a query, surface matching open windows for instant jump.
        if !q_lower.is_empty() && out.len() < max_rows {
            let mut win_matches: Vec<(i32, termielle_wm::snapshot::ClientInfo)> =
                wm::latest_clients()
                    .into_iter()
                    .filter_map(|c| {
                        let s_title = fuzzy_score(&q_lower, &c.title.to_lowercase());
                        let s_proc = fuzzy_score(&q_lower, &c.class.to_lowercase());
                        let best = s_title.into_iter().chain(s_proc).max()?;
                        Some((best, c))
                    })
                    .collect();
            win_matches.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
            for (_, c) in win_matches.into_iter().take(2) {
                if out.len() >= app_rows {
                    break;
                }
                let title = if c.title.is_empty() {
                    c.class.clone()
                } else {
                    c.title.clone()
                };
                out.push(LauncherEntry {
                    title,
                    subtitle: format!("Workspace {} · {}", c.workspace_id, c.class),
                    badge: "Window",
                    action: LauncherAction::FocusWindow(c.window),
                });
            }
        }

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
        let (w_dp, h_dp) = size_dp(&self.size, self.results.len());
        let row_h = self.size.item_height;
        let w_px = (w_dp as f32 * scale).round() as u32;
        let h_px = (h_dp as f32 * scale).round() as u32;
        self.last_scale = scale;
        self.last_accent = scheme.accent;

        let left_px = (left_inset_dp as f32 * scale).round() as i32;
        let edge_px = (bottom_inset_dp as f32 * scale).round() as i32;
        let avail_w = (monitor.right - monitor.left - left_px - edge_px).max(w_px as i32);
        let gap_px = (space::frame() * scale).round() as i32;
        let win_x = monitor.left + left_px + (avail_w - w_px as i32) / 2;
        let win_y = monitor.bottom - edge_px - h_px as i32 - gap_px;

        let draw_static_caret = self.composed.is_none();
        paint_launcher_surface(
            &mut self.frame,
            &mut self.row_hits,
            &self.results,
            &self.query,
            &self.ime_preedit,
            draw_static_caret,
            self.selected,
            self.hovered,
            &self.thumbs.lock().unwrap_or_else(|e| e.into_inner()),
            w_dp,
            h_dp,
            row_h,
            scale,
            scheme,
        );
        let pad = space::panel() as u32;
        let search_y_dp = h_dp.saturating_sub(pad + SEARCH_BAR_H_DP) as f32;
        place_ime_candidate(
            self.hwnd,
            ((pad + 48) as f32 * scale).round() as i32,
            (search_y_dp * scale).round() as i32,
            (SEARCH_BAR_H_DP as f32 * scale).round() as i32,
        );
        self.target_origin = (win_x, win_y);
        if let Some(panel) = self.composed.as_mut() {
            let radius_px = ui::PANEL_RADIUS as f32 * scale;
            panel.slide_from_frame(space::frame());
            crate::runtime::log_draw_result(panel.upload(
                self.hwnd,
                &self.frame,
                (win_x, win_y),
                radius_px,
                activate_focus,
            ));
            panel.sync_animation(&self.anim, (0.0, LAUNCHER_SLIDE_DP), scale);
            let hl_rect = self
                .row_hits
                .iter()
                .find(|r| r.index == self.selected)
                .map(|r| {
                    (
                        r.x as f32 * scale,
                        (r.y + 2) as f32 * scale,
                        r.w as f32 * scale,
                        (r.h - 4).max(1) as f32 * scale,
                    )
                });
            let [b, g, r, _] = scheme.accent;
            panel.set_highlight(
                hl_rect,
                14.0 * scale,
                [b, g, r, 38],
                [b, g, r, 165],
                (1.5 * scale).max(1.0),
            );
            if self.ime_preedit.is_empty() {
                let inner_w = w_dp.saturating_sub(pad * 2);
                let input_x_px = (pad as f32 + 48.0) * scale;
                let max_text_px = (inner_w.saturating_sub(68) as f32) * scale;
                let text_w_dp =
                    crate::animation::text_metrics::width(&self.query, ui::TITLE, false, scale)
                        as f32;
                let text_w_px = text_w_dp * scale;
                let cx = input_x_px + text_w_px.min(max_text_px);
                let caret_h = (18.0 * scale).round();
                let cy = (search_y_dp * scale) + ((SEARCH_BAR_H_DP as f32 * scale - caret_h) * 0.5);
                panel.set_caret(
                    Some((cx, cy, (2.0 * scale).max(1.5), caret_h)),
                    scheme.accent,
                );
            } else {
                panel.set_caret(None, scheme.accent);
            }
        } else {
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
            }
        }

        unsafe {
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
    ime_preedit: &str,
    draw_static_caret: bool,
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
    let pad = space::panel();
    ui::panel(frame, w_dp, h_dp, scheme);
    let inner_w = w_dp.saturating_sub(pad as u32 * 2);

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
    if query.is_empty() && ime_preedit.is_empty() {
        ui::text(
            frame,
            "Search apps and files, or type > for commands",
            input,
            ui::TITLE,
            false,
            scheme.secondary,
        );
    } else if ime_preedit.is_empty() {
        let shown = if draw_static_caret {
            format!("{query}|")
        } else {
            query.to_owned()
        };
        ui::text(frame, &shown, input, ui::TITLE, false, scheme.primary);
    } else {
        let shown = format!("{query}[{ime_preedit}]");
        ui::text(frame, &shown, input, ui::TITLE, false, scheme.accent);
    }
}

/// The icon a row without an image of its own leads with.
fn badge_icon(badge: &str) -> &'static str {
    match badge {
        "App" | "Window" => icon::WINDOW,
        "Result" | "Convert" => icon::CALCULATOR,
        "File" | "Clip" => icon::FILE,
        "Theme" | "Wallpaper" | "Color" => icon::PALETTE,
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

/// An installed app's icon: extracted straight from its icon file first
/// (`IExtractIconW` + `SHDefExtractIconW`) so we avoid `IShellItemImageFactory`'s
/// ~48 MB permanent 256×256 process cache (technique from Smooth).
fn read_app_icon(idlist: &[u8]) -> Option<FrameBuffer> {
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromIDList, SIIGBF_ICONONLY,
    };
    let item: IShellItem =
        unsafe { SHCreateItemFromIDList(idlist.as_ptr().cast::<ITEMIDLIST>()) }.ok()?;
    if let Some(frame) = extract_shell_icon(&item, APP_ICON_PX) {
        return Some(frame);
    }
    let factory: IShellItemImageFactory = item.cast().ok()?;
    let size = SIZE {
        cx: APP_ICON_PX,
        cy: APP_ICON_PX,
    };
    let bitmap = unsafe { factory.GetImage(size, SIIGBF_ICONONLY) }.ok()?;
    crate::tasks::frame_from_bitmap(bitmap, APP_ICON_PX)
}

fn extract_shell_icon(item: &IShellItem, px: i32) -> Option<FrameBuffer> {
    unsafe {
        let extractor: IExtractIconW = item.BindToHandler(None, &BHID_SFUIObject).ok()?;
        let (mut path, mut index, mut flags) = ([0u16; 1024], 0i32, 0u32);
        extractor
            .GetIconLocation(GIL_FORSHELL, &mut path, &mut index, &mut flags)
            .ok()?;
        let mut hicon = HICON::default();
        if flags & GIL_NOTFILENAME == 0 {
            SHDefExtractIconW(
                PCWSTR(path.as_ptr()),
                index,
                0,
                Some(&raw mut hicon),
                None,
                px as u32,
            )
            .ok()
            .ok()?;
        } else {
            extractor
                .Extract(
                    PCWSTR(path.as_ptr()),
                    index as u32,
                    Some(&raw mut hicon),
                    None,
                    px as u32,
                )
                .ok()?;
        }
        if hicon.is_invalid() {
            return None;
        }
        let decoded = crate::tasks::decode_icon(hicon);
        let _ = DestroyIcon(hicon);
        let (width, height, pixels_pbgra) = decoded?;
        let frame = FrameBuffer {
            width,
            height,
            pixels_pbgra,
            scale: 1.0,
        };
        let target = px as u32;
        Some(if width > target || height > target {
            crate::animation::resample_bilinear(&frame, target, target)
        } else {
            frame
        })
    }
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
            title: "Clipboard History (>clip)".to_string(),
            subtitle: "Search and paste recent copied items (Super+Shift+V)".to_string(),
            badge: "Clip",
            action: LauncherAction::Query(">clip "),
        },
        LauncherEntry {
            title: "Color Picker (>pick)".to_string(),
            subtitle: "Sample any screen pixel and copy #RRGGBB".to_string(),
            badge: "Color",
            action: LauncherAction::StartColorPicker,
        },
        LauncherEntry {
            title: "Quick Timer / Pomodoro (>timer)".to_string(),
            subtitle: "Start a countdown in the Dynamic Island (e.g. >timer 25m)".to_string(),
            badge: "Timer",
            action: LauncherAction::Query(">timer "),
        },
        LauncherEntry {
            title: "Workspace Overview (Super+Tab)".to_string(),
            subtitle: "Live rounded window thumbnails across workspaces".to_string(),
            badge: "Command",
            action: LauncherAction::ToggleOverview,
        },
        LauncherEntry {
            title: "Theme: Auto Follow Windows Light/Dark (>theme auto)".to_string(),
            subtitle: "Toggle following Windows AppsUseLightTheme".to_string(),
            badge: "Theme",
            action: LauncherAction::ToggleAutoLightDark,
        },
        LauncherEntry {
            title: "Show Desktop (>desktop)".to_string(),
            subtitle: "Minimize/restore windows via Explorer".to_string(),
            badge: "Command",
            action: LauncherAction::ToggleDesktop,
        },
        LauncherEntry {
            title: "Run Dialog (>run)".to_string(),
            subtitle: "Open Windows Run dialog via Explorer".to_string(),
            badge: "Command",
            action: LauncherAction::RunDialog,
        },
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
    let _ = termielle_platform::clipboard::ClipboardHistory::write_text(text);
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
    let ((w, h), row_h) = (size_dp(&size, results.len()), size.item_height);
    let mut frame = FrameBuffer::default();
    paint_launcher_surface(
        &mut frame,
        &mut Vec::new(),
        &results,
        query,
        "",
        true,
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

/// Parses specs like `25m`, `5m30s`, `1h15m`, `90s`, or bare minutes `15`
/// with an optional trailing label.
pub(crate) fn parse_timer_duration(raw: &str) -> Option<(u64, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (dur_tok, label_raw) = match trimmed.split_once(char::is_whitespace) {
        Some((d, l)) => (d.trim(), l.trim()),
        None => (trimmed, ""),
    };
    let lower = dur_tok.to_ascii_lowercase();
    let mut total: u64 = 0;
    let mut num = 0u64;
    let mut has_digit = false;
    let mut has_unit = false;
    for ch in lower.chars() {
        if let Some(d) = ch.to_digit(10) {
            num = num.checked_mul(10)?.checked_add(u64::from(d))?;
            has_digit = true;
        } else {
            if !has_digit {
                return None;
            }
            let mult = match ch {
                'h' => 3600,
                'm' => 60,
                's' => 1,
                _ => return None,
            };
            total = total.checked_add(num.checked_mul(mult)?)?;
            num = 0;
            has_digit = false;
            has_unit = true;
        }
    }
    if has_digit {
        // Bare number defaults to minutes (or trailing seconds after `m`/`h`).
        let mult = if has_unit { 1 } else { 60 };
        total = total.checked_add(num.checked_mul(mult)?)?;
    }
    if total == 0 || total > 24 * 3600 {
        return None;
    }
    let label = if label_raw.is_empty() {
        "Timer".to_owned()
    } else {
        label_raw.to_owned()
    };
    Some((total, label))
}

pub(crate) fn format_timer_secs(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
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
            last_accent: [255, 255, 255, 255],
            previous_fg: None,
            outside_click_hook: None,
            clicked_away_at: None,
            focus_tries: 0,
            query: query.into(),
            ime_preedit: String::new(),
            selected: 0,
            hovered: None,
            apps: Arc::new(Mutex::new(apps)),
            results: Vec::new(),
            row_hits: Vec::new(),
            frame: FrameBuffer::default(),
            composed: None,
            walls: None,
            // Fake apps have no shell item: their icon counts as already read.
            thumbs: Arc::new(Mutex::new(HashMap::from([(
                ThumbKey::App(Vec::new()),
                None,
            )]))),
            user_actions: Vec::new(),
            hidden: AppList::default(),
            favourites: AppList::default(),
            files: None,
            folders: FolderSettings::default(),
            file_query: query.into(),
            file_generation: 1,
            size: LauncherSize::default(),
            pending_launch: None,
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
    fn launcher_retries_focus_while_opening() {
        let mut l = launcher_with(&["Notepad"], "", &[]);
        l.focus_tries = 1;
        assert!(
            l.is_animating(),
            "pending focus retries must keep anim_timer armed"
        );
        l.focus_tries = 0;
        assert!(!l.is_animating());
    }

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
        let (w_dp, h_dp) = size_dp(&size, 1);
        paint_launcher_surface(
            &mut frame,
            &mut hits,
            &results,
            "ala",
            "",
            true,
            0,
            None,
            &HashMap::new(),
            w_dp,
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

    #[test]
    fn decode_wm_char_handles_bmp_surrogates_and_stray_low_surrogate() {
        let mut high = 0u16;
        assert_eq!(super::decode_wm_char(&mut high, u16::from(b'a')), Some('a'));
        assert_eq!(high, 0);
        // '😀' (U+1F600) = D83D DE00
        assert_eq!(super::decode_wm_char(&mut high, 0xD83D), None);
        assert_eq!(high, 0xD83D);
        assert_eq!(super::decode_wm_char(&mut high, 0xDE00), Some('😀'));
        assert_eq!(high, 0);
        // Stray low surrogate without preceding high surrogate is ignored.
        assert_eq!(super::decode_wm_char(&mut high, 0xDE00), None);
        assert_eq!(high, 0);
    }

    #[test]
    fn ime_preedit_commit_and_end_update_query_cleanly() {
        use super::LauncherEvent;
        let mut l = launcher_with(&["Notes", "Terminal"], "", &[]);
        assert!(l.handle_event(LauncherEvent::ImePreedit("te".into())));
        assert_eq!(l.ime_preedit, "te");
        assert!(!l.handle_event(LauncherEvent::ImePreedit("te".into())));
        assert!(l.handle_event(LauncherEvent::ImeCommit("term".into())));
        assert_eq!(l.ime_preedit, "");
        assert_eq!(l.query, "term");
        assert!(!l.handle_event(LauncherEvent::ImeEnd));
        assert!(l.handle_event(LauncherEvent::ImePreedit("x".into())));
        assert!(l.handle_event(LauncherEvent::ImeEnd));
        assert_eq!(l.ime_preedit, "");
    }

    #[test]
    fn hidden_apps_never_show_and_favourites_come_first() {
        let apps = ["Calculator", "Notepad", "Paint"].map(|name| InstalledApp {
            name: name.to_owned(),
            lower: name.to_lowercase(),
            idlist: Vec::new(),
        });
        let list = |name: &str| AppList::new(&[name.to_owned()]);
        let names = |query| -> Vec<&str> {
            matching_apps(&apps, query, &list("notepad"), &list("Paint"))
                .iter()
                .map(|app| app.name.as_str())
                .collect()
        };
        assert_eq!(names(""), ["Paint", "Calculator"]);
        assert!(names("notepad").is_empty());
    }

    #[test]
    fn parse_timer_duration_supports_hms_and_labels() {
        assert_eq!(
            super::parse_timer_duration("25m"),
            Some((1500, "Timer".to_owned()))
        );
        assert_eq!(
            super::parse_timer_duration("5m30s Tea"),
            Some((330, "Tea".to_owned()))
        );
        assert_eq!(
            super::parse_timer_duration("1h15m Build"),
            Some((4500, "Build".to_owned()))
        );
        assert_eq!(
            super::parse_timer_duration("90s"),
            Some((90, "Timer".to_owned()))
        );
        assert_eq!(
            super::parse_timer_duration("15"),
            Some((900, "Timer".to_owned()))
        );
        assert_eq!(super::parse_timer_duration(""), None);
        assert_eq!(super::parse_timer_duration("0s"), None);
    }
}
