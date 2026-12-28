//! System tray in the bar, after Caelestia's bar tray.
//!
//! Apps add tray icons by sending `WM_COPYDATA` to the first window of class
//! `Shell_TrayWnd`. The shell registers its own window of that class and keeps
//! it ahead of Explorer's, records the icons, and forwards every message to
//! Explorer unchanged, so Explorer's tray stays in sync and stopping the shell
//! loses nothing. Clicks are posted back to the owning app the way Explorer
//! does. Icons are decoded to pixels once, when they arrive.

use std::sync::mpsc;
use std::sync::{Mutex, MutexGuard, PoisonError};

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{SHAllocShared, SHFreeShared, SHLockShared, SHUnlockShared};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW,
    DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW, GetPropW,
    GetWindowThreadProcessId, HICON, HWND_BROADCAST, HWND_TOPMOST, IsWindow, KillTimer, MSG,
    MSGFLT_ALLOW, PostMessageW, PostThreadMessageW, RegisterClassW, RegisterWindowMessageW,
    RemovePropW, SEND_MESSAGE_TIMEOUT_FLAGS, SMTO_ABORTIFHUNG, SMTO_NORMAL,
    SMTO_NOTIMEOUTIFNOTHUNG, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SendMessageTimeoutW,
    SendNotifyMessageW, SetPropW, SetTimer, SetWindowPos, WM_APP, WM_CONTEXTMENU, WM_COPYDATA,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_TIMER,
    WM_USER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{GUID, PCWSTR, w};

use crate::animation::FrameBuffer;

/// Posted to the shell thread when the icons change.
pub(crate) const MSG_TRAY_CHANGED: u32 = WM_APP + 58;

const TRAY_CLASS: PCWSTR = w!("Shell_TrayWnd");
/// `WM_COPYDATA` kinds: app bar messages, tray icon messages, and icon rect queries.
const COPYDATA_APPBAR: usize = 0;
const COPYDATA_TRAY: usize = 1;
const COPYDATA_GETRECT: usize = 3;
/// Explorer sends this to `Shell_TrayWnd` while starting its taskbar; forwarding
/// synchronously causes Explorer to abort, so it must be posted instead.
const START_TASKBAR: u32 = 0x574;
/// `APPBARDATA` with 32-bit handles, as it crosses processes.
const APPBARDATA_BYTES: usize = 40;
const SIGNATURE: u32 = 0x3475_3423;

const NIM_ADD: u32 = 0;
const NIM_MODIFY: u32 = 1;
const NIM_DELETE: u32 = 2;
const NIM_SETVERSION: u32 = 4;
const NIF_MESSAGE: u32 = 0x01;
const NIF_ICON: u32 = 0x02;
const NIF_TIP: u32 = 0x04;
const NIF_STATE: u32 = 0x08;
const NIF_GUID: u32 = 0x20;
const NIS_HIDDEN: u32 = 0x01;
const NIN_SELECT: u32 = WM_USER;
/// Largest icon kept, in pixels; bigger art is scaled down on arrival.
const MAX_ICON_PX: u32 = 32;

/// `NOTIFYICONDATAW` as it crosses processes: handles are 32-bit so 32-bit and
/// 64-bit apps share one layout.
#[repr(C)]
#[derive(Clone, Copy)]
struct NotifyIconData32 {
    cb_size: u32,
    hwnd: u32,
    uid: u32,
    flags: u32,
    callback_message: u32,
    hicon: u32,
    tip: [u16; 128],
    state: u32,
    state_mask: u32,
    info: [u16; 256],
    timeout_or_version: u32,
    info_title: [u16; 64],
    info_flags: u32,
    guid: GUID,
    balloon_icon: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TrayData {
    signature: u32,
    message: u32,
    nid: NotifyIconData32,
}

impl Default for NotifyIconData32 {
    fn default() -> Self {
        // SAFETY: plain integers and arrays; all-zero is a valid value.
        unsafe { std::mem::zeroed() }
    }
}

pub(crate) struct TrayIcon {
    owner: isize,
    uid: u32,
    guid: Option<GUID>,
    callback: u32,
    version: u32,
    tip: String,
    hidden: bool,
    image: Option<FrameBuffer>,
}

impl TrayIcon {
    fn matches(&self, owner: isize, uid: u32, guid: Option<GUID>) -> bool {
        match (guid, self.guid) {
            (Some(g), Some(mine)) => g == mine,
            _ => self.owner == owner && self.uid == uid,
        }
    }
}

/// Windows' own volume, network, battery and notification tray icons.
fn is_windows_builtin_guid(guid: Option<GUID>) -> bool {
    guid.is_some_and(|g| (0x7820_AE73..=0x7820_AE76).contains(&g.data1))
}

#[derive(Clone, Copy, Debug)]
struct RemovedIcon {
    owner: isize,
    uid: u32,
    guid: Option<GUID>,
    pid: u32,
}

/// Tracks icons deleted right around an Explorer restart (`TaskbarCreated`)
/// so still-alive apps whose icon got lost during the handoff are re-asked.
#[derive(Default)]
struct RestartTracker {
    explorer_bar: isize,
    wait: u8,
    removed: Vec<RemovedIcon>,
}

impl RestartTracker {
    fn remember(&mut self, icon: &TrayIcon, owner_pid: impl Fn(isize) -> u32) {
        if icon.hidden || is_windows_builtin_guid(icon.guid) {
            return;
        }
        if self.wait == 0 && owner_pid(self.explorer_bar) != 0 {
            return;
        }
        let pid = owner_pid(icon.owner);
        if pid != 0 && pid != std::process::id() {
            self.removed.push(RemovedIcon {
                owner: icon.owner,
                uid: icon.uid,
                guid: icon.guid,
                pid,
            });
        }
    }

    fn tick(
        &mut self,
        bar: isize,
        in_front: bool,
        icons: &[TrayIcon],
        owner_pid: impl Fn(isize) -> u32,
    ) -> Vec<isize> {
        if bar != self.explorer_bar {
            self.explorer_bar = bar;
            self.wait = 2;
            return Vec::new();
        }
        if self.wait == 0 {
            self.removed.clear();
            return Vec::new();
        }
        self.wait -= 1;
        if self.wait > 0 {
            return Vec::new();
        }
        let mut ask = Vec::new();
        for r in self.removed.drain(..) {
            if bar == 0 || !in_front || icons.iter().any(|i| i.matches(r.owner, r.uid, r.guid)) {
                continue;
            }
            if !ask.contains(&r.owner) && owner_pid(r.owner) == r.pid {
                ask.push(r.owner);
            }
        }
        ask
    }
}

static RESTART: Mutex<RestartTracker> = Mutex::new(RestartTracker {
    explorer_bar: 0,
    wait: 0,
    removed: Vec::new(),
});

fn hwnd_pid(raw: isize) -> u32 {
    if raw == 0 {
        return 0;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(HWND(raw as *mut core::ffi::c_void), Some(&mut pid));
    }
    pid
}

struct State {
    icons: Vec<TrayIcon>,
    /// Bumped on every visible change, so the bar knows to redraw.
    generation: u64,
    /// The shell thread, told when the icons change.
    notify_thread: u32,
}

static STATE: Mutex<State> = Mutex::new(State {
    icons: Vec::new(),
    generation: 0,
    notify_thread: 0,
});

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Marks the icons changed and tells the shell thread to redraw the bar.
fn changed(s: &mut State) {
    s.generation += 1;
    unsafe {
        let _ = PostThreadMessageW(s.notify_thread, MSG_TRAY_CHANGED, WPARAM(0), LPARAM(0));
    }
}

/// Bumped whenever the icons change.
pub(crate) fn generation() -> u64 {
    state().generation
}

/// Calls `f` with (index, image, tip) for each icon the bar should show.
pub(crate) fn for_each_visible(mut f: impl FnMut(usize, &FrameBuffer, &str)) {
    let s = state();
    for (i, icon) in s.icons.iter().enumerate() {
        if !icon.hidden
            && !is_windows_builtin_guid(icon.guid)
            && let Some(image) = icon.image.as_ref()
        {
            f(i, image, &icon.tip);
        }
    }
}

/// Returns the tooltip text registered for tray icon `index`, if non-empty.
pub(crate) fn tip_for(index: usize) -> Option<String> {
    let s = state();
    let tip = s.icons.get(index)?.tip.trim();
    (!tip.is_empty()).then(|| tip.to_owned())
}

/// The icon clicked last and its screen rectangle, used to answer
/// `Shell_NotifyIconGetRect` (`COPYDATA_GETRECT`).
struct Clicked {
    owner: isize,
    uid: u32,
    guid: Option<GUID>,
    place: RECT,
}

static CLICKED: Mutex<Option<Clicked>> = Mutex::new(None);

fn guid_from_le_bytes(bytes: &[u8]) -> Option<GUID> {
    if bytes.len() < 16 {
        return None;
    }
    let data1 = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let data2 = u16::from_le_bytes(bytes[4..6].try_into().ok()?);
    let data3 = u16::from_le_bytes(bytes[6..8].try_into().ok()?);
    let data4: [u8; 8] = bytes[8..16].try_into().ok()?;
    Some(GUID::from_values(data1, data2, data3, data4))
}

/// Answers `Shell_NotifyIconGetRect` (`dwData == 3`) for the last clicked icon
/// so popup menus anchor on Termielle's bar instead of the hidden taskbar.
fn whereabouts(bytes: &[u8], clicked: &Clicked) -> Option<isize> {
    if bytes.len() < 40 {
        return None;
    }
    let u = |at: usize| {
        bytes
            .get(at..at + 4)
            .map(|x| u32::from_le_bytes(x.try_into().unwrap()))
    };
    if u(0)? != SIGNATURE {
        return None;
    }
    let guid_bytes = bytes.get(24..40)?;
    let same = if guid_bytes.iter().any(|&b| b != 0) {
        let query_guid = guid_from_le_bytes(guid_bytes)?;
        clicked.guid == Some(query_guid)
    } else {
        (u(16)? as i32 as isize, u(20)?) == (clicked.owner, clicked.uid)
    };
    let (x, y) = match u(4)? {
        1 => (clicked.place.left, clicked.place.top),
        2 => (
            clicked.place.right - clicked.place.left,
            clicked.place.bottom - clicked.place.top,
        ),
        _ => return None,
    };
    same.then_some(((y as i16 as i32) << 16 | x as u16 as i32) as isize)
}

/// Clicks icon `index` the way Explorer does: records its screen rect for
/// `Shell_NotifyIconGetRect`, sends `WM_MOUSEMOVE`, button down and up, then
/// the select or context-menu message newer apps listen for.
pub(crate) fn activate(index: usize, right_click: bool, place: RECT) {
    let Some((owner, uid, guid, callback, version)) = state()
        .icons
        .get(index)
        .map(|i| (i.owner, i.uid, i.guid, i.callback, i.version))
    else {
        return;
    };
    if callback == 0 {
        return;
    }
    *CLICKED.lock().unwrap_or_else(PoisonError::into_inner) = Some(Clicked {
        owner,
        uid,
        guid,
        place,
    });
    let owner = HWND(owner as *mut core::ffi::c_void);
    let mut pt = POINT::default();
    let mut pid = 0;
    unsafe {
        let _ = GetCursorPos(&raw mut pt);
        GetWindowThreadProcessId(owner, Some(&mut pid));
        // Lets the app bring its menu or window to the front.
        let _ = AllowSetForegroundWindow(pid);
    }
    let messages: &[u32] = if right_click {
        &[WM_MOUSEMOVE, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_CONTEXTMENU]
    } else {
        &[WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP, NIN_SELECT]
    };
    for &m in messages {
        // The last message is only for apps that asked for version 3 or later.
        if (m == WM_CONTEXTMENU || m == NIN_SELECT) && version < 3 {
            continue;
        }
        let (wp, lp) = callback_params(version, uid, m, pt);
        unsafe {
            let _ = PostMessageW(Some(owner), callback, WPARAM(wp), LPARAM(lp));
        }
    }
}

/// Callback message parameters: version 4 apps get the anchor point and the
/// id packed with the event, older ones the id and the event.
fn callback_params(version: u32, uid: u32, event: u32, pt: POINT) -> (usize, isize) {
    if version >= 4 {
        let anchor = (pt.x as u16 as usize) | ((pt.y as u16 as usize) << 16);
        let packed = (event as u16 as isize) | ((uid as u16 as isize) << 16);
        (anchor, packed)
    } else {
        (uid as usize, event as isize)
    }
}

/// The tray, run on its own thread so apps never wait on the bar's drawing.
/// Dropping it hands the tray back to Explorer.
pub(crate) struct TrayHost {
    thread_id: u32,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TrayHost {
    /// Starts the tray; `notify_thread` is posted [`MSG_TRAY_CHANGED`].
    pub(crate) fn start(notify_thread: u32) -> Result<Self, String> {
        state().notify_thread = notify_thread;
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("termielle-tray".into())
            .spawn(move || match TrayWindow::new() {
                Ok(window) => {
                    let _ = tx.send(Ok(unsafe { GetCurrentThreadId() }));
                    window.run();
                }
                Err(e) => {
                    let _ = tx.send(Err(e.message()));
                }
            })
            .map_err(|e| e.to_string())?;
        let thread_id = rx.recv().map_err(|e| e.to_string())??;
        Ok(Self {
            thread_id,
            thread: Some(thread),
        })
    }
}

impl Drop for TrayHost {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct TrayWindow {
    hwnd: HWND,
    taskbar_created: u32,
}

impl TrayWindow {
    fn new() -> windows::core::Result<Self> {
        let instance = unsafe { GetModuleHandleW(None)? };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wndproc),
            hInstance: instance.into(),
            lpszClassName: TRAY_CLASS,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                TRAY_CLASS,
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance.into()),
                None,
            )?
        };
        unsafe {
            // Lets apps at lower integrity reach the tray, as with Explorer's.
            let _ = ChangeWindowMessageFilterEx(hwnd, WM_COPYDATA, MSGFLT_ALLOW, None);
        }
        let window = Self {
            hwnd,
            taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
        };
        unsafe { lend_tasks(window.hwnd) };
        window.claim();
        Ok(window)
    }

    /// Puts this window ahead of Explorer's and asks every app to add its
    /// icons again, so they reach this window.
    fn claim(&self) {
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            let _ = SendNotifyMessageW(HWND_BROADCAST, self.taskbar_created, WPARAM(0), LPARAM(0));
        }
    }

    /// Every second: keeps `TaskbandHWND` mirrored, takes the tray back if a
    /// restarted Explorer got ahead, re-asks owners whose icons vanished on
    /// Explorer restart, and drops icons whose app has gone.
    fn tick(&self) {
        unsafe { lend_tasks(self.hwnd) };
        let in_front = unsafe { FindWindowW(TRAY_CLASS, None) }.ok() == Some(self.hwnd);
        if !in_front {
            self.claim();
        }
        let explorer_bar = crate::win_util::explorer_taskbar().map_or(0, |h| h.0 as isize);
        let mut s = state();
        let before = s.icons.len();
        s.icons.retain(|i| {
            unsafe { IsWindow(Some(HWND(i.owner as *mut core::ffi::c_void))) }.as_bool()
        });
        if s.icons.len() != before {
            changed(&mut s);
        }
        let ask = RESTART.lock().unwrap_or_else(PoisonError::into_inner).tick(
            explorer_bar,
            in_front,
            &s.icons,
            hwnd_pid,
        );
        drop(s);
        for owner in ask {
            unsafe {
                let _ = SendNotifyMessageW(
                    HWND(owner as *mut core::ffi::c_void),
                    self.taskbar_created,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    fn run(self) {
        let timer = unsafe { SetTimer(None, 0, 1_000, None) };
        let mut msg = MSG::default();
        while unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.as_bool() {
            if msg.message == WM_TIMER && msg.hwnd.is_invalid() {
                self.tick();
            } else {
                unsafe {
                    DispatchMessageW(&raw const msg);
                }
            }
        }
        unsafe {
            let _ = KillTimer(None, timer);
            let _ = RemovePropW(self.hwnd, w!("TaskbandHWND"));
            let _ = DestroyWindow(self.hwnd);
        }
        let mut s = state();
        s.icons.clear();
        changed(&mut s);
        drop(s);
        // Apps re-add their icons, now to Explorer, in case a forward was lost.
        unsafe {
            let _ = SendNotifyMessageW(HWND_BROADCAST, self.taskbar_created, WPARAM(0), LPARAM(0));
        }
    }
}

/// Mirrors Explorer's `TaskbandHWND` property onto our `Shell_TrayWnd` so
/// `ITaskbarList` keeps working while our window sits ahead of Explorer's.
unsafe fn lend_tasks(hwnd: HWND) {
    const NAME: PCWSTR = w!("TaskbandHWND");
    let real = crate::win_util::explorer_taskbar()
        .map(|e| unsafe { GetPropW(e, NAME) })
        .unwrap_or_default();
    if real != unsafe { GetPropW(hwnd, NAME) } {
        let _ = if real.is_invalid() {
            unsafe { RemovePropW(hwnd, NAME) }.map(|_| ())
        } else {
            unsafe { SetPropW(hwnd, NAME, Some(real)) }
        };
    }
}

unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == START_TASKBAR {
        if let Some(explorer) = crate::win_util::explorer_taskbar() {
            let _ = unsafe { PostMessageW(Some(explorer), msg, wparam, lparam) };
        }
        return LRESULT(0);
    }
    if msg != WM_COPYDATA || lparam.0 == 0 {
        if msg >= WM_USER {
            let res = forward_message_to_explorer(msg, wparam, lparam);
            return LRESULT(res.unwrap_or(0) as isize);
        }
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    // SAFETY: WM_COPYDATA's lparam points at a COPYDATASTRUCT for this call.
    let cds = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
    if cds.dwData == COPYDATA_GETRECT && !cds.lpData.is_null() {
        let bytes =
            unsafe { std::slice::from_raw_parts(cds.lpData.cast::<u8>(), cds.cbData as usize) };
        if let Some(at) = CLICKED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|c| whereabouts(bytes, c))
        {
            return LRESULT(at);
        }
    }
    if cds.dwData == COPYDATA_APPBAR {
        // Explorer's answer is the answer.
        let result =
            forward_appbar_position(wparam, cds).or_else(|| forward_to_explorer(wparam, lparam));
        return LRESULT(result.unwrap_or(0) as isize);
    }
    let _ = forward_to_explorer(wparam, lparam);
    if cds.dwData != COPYDATA_TRAY {
        return LRESULT(0);
    }
    let Some(data) = read_tray_data(cds) else {
        return LRESULT(0);
    };
    // Decoded before taking the lock, so the bar never waits on it.
    let image = (data.nid.flags & NIF_ICON != 0).then(|| decode(data.nid.hicon));
    let mut s = state();
    if apply(&mut s.icons, data.message, &data.nid, |_| {
        image.clone().flatten()
    }) {
        changed(&mut s);
    }
    LRESULT(1)
}

/// Copies the tray message out of the sender's data; short data is padded
/// with zeros, data without the tray signature is refused.
fn read_tray_data(cds: &COPYDATASTRUCT) -> Option<TrayData> {
    if cds.lpData.is_null() || (cds.cbData as usize) < 8 {
        return None;
    }
    let mut data = TrayData {
        signature: 0,
        message: 0,
        nid: NotifyIconData32::default(),
    };
    let len = (cds.cbData as usize).min(std::mem::size_of::<TrayData>());
    // SAFETY: the sender's buffer holds cbData bytes; we copy at most that.
    unsafe {
        std::ptr::copy_nonoverlapping(cds.lpData.cast::<u8>(), (&raw mut data).cast::<u8>(), len);
    }
    (data.signature == SIGNATURE).then_some(data)
}

fn forward_message_to_explorer(msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<usize> {
    let explorer = crate::win_util::explorer_taskbar()?;
    let mut result = 0usize;
    let flags = SEND_MESSAGE_TIMEOUT_FLAGS(SMTO_ABORTIFHUNG.0 | SMTO_NOTIMEOUTIFNOTHUNG.0);
    let sent = unsafe {
        SendMessageTimeoutW(
            explorer,
            msg,
            wparam,
            lparam,
            flags,
            1_500,
            Some(&raw mut result),
        )
    };
    (sent.0 != 0).then_some(result)
}

fn forward_to_explorer(wparam: WPARAM, lparam: LPARAM) -> Option<usize> {
    let explorer = crate::win_util::explorer_taskbar()?;
    send_copydata(explorer, wparam, lparam)
}

fn send_copydata(to: HWND, wparam: WPARAM, lparam: LPARAM) -> Option<usize> {
    let mut result = 0usize;
    let flags = SEND_MESSAGE_TIMEOUT_FLAGS(SMTO_ABORTIFHUNG.0 | SMTO_NORMAL.0);
    let sent = unsafe {
        SendMessageTimeoutW(
            to,
            WM_COPYDATA,
            wparam,
            lparam,
            flags,
            2_000,
            Some(&raw mut result),
        )
    };
    (sent.0 != 0).then_some(result)
}

/// An app bar message as it crosses processes: the request lives in shared
/// memory owned for `source_pid`.
#[repr(C)]
#[derive(Clone, Copy)]
struct AppBarMessage {
    data: [u8; APPBARDATA_BYTES],
    message: u32,
    _pad1: u32,
    shared: i64,
    source_pid: u32,
    _pad2: u32,
}

fn appbar_needs_remarshal(cb_data: u32, msg: &AppBarMessage) -> bool {
    let data_size = u32::from_le_bytes(msg.data[0..4].try_into().unwrap()) as usize;
    cb_data as usize == std::mem::size_of::<AppBarMessage>()
        && data_size == APPBARDATA_BYTES
        && msg.shared != 0
        && msg.source_pid != 0
}

/// Forwards a shared-memory app bar message. Explorer cannot open the sender's
/// shared memory when the message comes through this window, so the request
/// is copied into memory shared with Explorer, and Explorer's answer copied
/// back (the approach ManagedShell and Smooth take). `None` means "forward unchanged".
fn forward_appbar_position(wparam: WPARAM, cds: &COPYDATASTRUCT) -> Option<usize> {
    if cds.lpData.is_null() || cds.cbData as usize != std::mem::size_of::<AppBarMessage>() {
        return None;
    }
    // SAFETY: the size matches, and the buffer lives for this call.
    let mut msg = unsafe { std::ptr::read_unaligned(cds.lpData.cast::<AppBarMessage>()) };
    if !appbar_needs_remarshal(cds.cbData, &msg) {
        return None;
    }
    let explorer = crate::win_util::explorer_taskbar()?;
    let mut explorer_pid = 0;
    unsafe { GetWindowThreadProcessId(explorer, Some(&mut explorer_pid)) };
    let theirs = HANDLE(msg.shared as isize as *mut core::ffi::c_void);
    let request = unsafe { SHLockShared(theirs, msg.source_pid) };
    if request.is_null() {
        return None;
    }
    let copy = unsafe {
        SHAllocShared(
            Some(request.cast_const()),
            APPBARDATA_BYTES as u32,
            explorer_pid,
        )
    };
    let result = if copy.is_invalid() {
        None
    } else {
        msg.shared = copy.0 as isize as i64;
        msg.source_pid = explorer_pid;
        let outgoing = COPYDATASTRUCT {
            dwData: COPYDATA_APPBAR,
            cbData: std::mem::size_of::<AppBarMessage>() as u32,
            lpData: (&raw mut msg).cast(),
        };
        let result = send_copydata(explorer, wparam, LPARAM((&raw const outgoing) as isize));
        // Explorer writes the adjusted rectangle into its copy.
        let answer = unsafe { SHLockShared(copy, explorer_pid) };
        if !answer.is_null() {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    answer.cast::<u8>(),
                    request.cast::<u8>(),
                    APPBARDATA_BYTES,
                );
                let _ = SHUnlockShared(answer);
            }
        }
        unsafe {
            let _ = SHFreeShared(copy, explorer_pid);
        }
        result
    };
    unsafe {
        let _ = SHUnlockShared(request);
    }
    result
}

fn decode(hicon: u32) -> Option<FrameBuffer> {
    // 32-bit handles widen with sign extension.
    let handle = HICON(hicon as i32 as isize as *mut core::ffi::c_void);
    let (width, height, pixels_pbgra) = crate::tasks::decode_icon(handle)?;
    let frame = FrameBuffer {
        width,
        height,
        pixels_pbgra,
        scale: 1.0,
    };
    Some(if width > MAX_ICON_PX || height > MAX_ICON_PX {
        crate::animation::resample_bilinear(&frame, MAX_ICON_PX, MAX_ICON_PX)
    } else {
        frame
    })
}

/// Applies one tray message; returns whether anything the bar shows changed.
fn apply(
    icons: &mut Vec<TrayIcon>,
    message: u32,
    nid: &NotifyIconData32,
    decode: impl Fn(u32) -> Option<FrameBuffer>,
) -> bool {
    let owner = nid.hwnd as i32 as isize;
    let guid = (nid.flags & NIF_GUID != 0).then_some(nid.guid);
    let found = icons.iter().position(|i| i.matches(owner, nid.uid, guid));
    let index = match (message, found) {
        (NIM_DELETE, Some(i)) => {
            let removed = icons.remove(i);
            RESTART
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remember(&removed, hwnd_pid);
            return true;
        }
        (NIM_SETVERSION, Some(i)) => {
            icons[i].version = nid.timeout_or_version;
            return false;
        }
        (NIM_ADD, None) => {
            icons.push(TrayIcon {
                owner,
                uid: nid.uid,
                guid,
                callback: 0,
                version: 0,
                tip: String::new(),
                hidden: false,
                image: None,
            });
            icons.len() - 1
        }
        (NIM_ADD | NIM_MODIFY, Some(i)) => i,
        _ => return false,
    };
    let icon = &mut icons[index];
    // Refresh the owning window when an app recreates its hidden tray window,
    // while keeping the existing owner when a GUID-only modify omits hwnd.
    if owner != 0 {
        icon.owner = owner;
        icon.uid = nid.uid;
    }
    if nid.flags & NIF_MESSAGE != 0 {
        icon.callback = nid.callback_message;
    }
    if nid.flags & NIF_ICON != 0 {
        icon.image = decode(nid.hicon);
    }
    if nid.flags & NIF_TIP != 0 {
        let end = nid
            .tip
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(nid.tip.len());
        icon.tip = String::from_utf16_lossy(&nid.tip[..end]);
    }
    if nid.flags & NIF_STATE != 0 && nid.state_mask & NIS_HIDDEN != 0 {
        icon.hidden = nid.state & NIS_HIDDEN != 0;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nid(hwnd: u32, uid: u32, flags: u32) -> NotifyIconData32 {
        NotifyIconData32 {
            hwnd,
            uid,
            flags,
            ..Default::default()
        }
    }

    fn image(_: u32) -> Option<FrameBuffer> {
        Some(FrameBuffer {
            width: 1,
            height: 1,
            pixels_pbgra: vec![0; 4],
            ..Default::default()
        })
    }

    #[test]
    fn icons_are_added_changed_hidden_and_removed() {
        let mut icons = Vec::new();
        let mut add = nid(10, 1, NIF_MESSAGE | NIF_ICON | NIF_TIP);
        add.callback_message = 0x8001;
        add.tip[..3].copy_from_slice(&[u16::from(b'A'), u16::from(b'p'), u16::from(b'p')]);
        assert!(apply(&mut icons, NIM_ADD, &add, image));
        assert_eq!(
            (icons.len(), icons[0].callback, icons[0].tip.as_str()),
            (1, 0x8001, "App")
        );
        assert!(icons[0].image.is_some());

        // A second add for the same icon changes it instead of doubling it.
        assert!(apply(&mut icons, NIM_ADD, &nid(10, 1, 0), image));
        assert_eq!(icons.len(), 1);

        let mut v4 = nid(10, 1, 0);
        v4.timeout_or_version = 4;
        assert!(!apply(&mut icons, NIM_SETVERSION, &v4, image));
        assert_eq!(icons[0].version, 4);

        let mut hide = nid(10, 1, NIF_STATE);
        hide.state = NIS_HIDDEN;
        hide.state_mask = NIS_HIDDEN;
        assert!(apply(&mut icons, NIM_MODIFY, &hide, image));
        assert!(icons[0].hidden);

        assert!(
            !apply(&mut icons, NIM_MODIFY, &nid(10, 2, NIF_TIP), image),
            "unknown icons are not created by a change"
        );
        assert!(apply(&mut icons, NIM_DELETE, &nid(10, 1, 0), image));
        assert!(icons.is_empty());
    }

    #[test]
    fn guid_icons_match_by_guid_and_clicks_carry_the_version_layout() {
        let mut icons = Vec::new();
        let mut a = nid(10, 1, NIF_GUID);
        a.guid = GUID::from_u128(0x1234);
        apply(&mut icons, NIM_ADD, &a, image);
        let mut moved = nid(20, 9, NIF_GUID | NIF_TIP);
        moved.guid = a.guid;
        apply(&mut icons, NIM_MODIFY, &moved, image);
        assert_eq!(
            icons.len(),
            1,
            "same guid from a new window is the same icon"
        );

        let pt = POINT { x: 5, y: 7 };
        assert_eq!(
            callback_params(4, 3, WM_LBUTTONUP, pt),
            (5 | (7 << 16), (WM_LBUTTONUP | (3 << 16)) as isize)
        );
        assert_eq!(
            callback_params(0, 3, WM_LBUTTONUP, pt),
            (3, WM_LBUTTONUP as isize)
        );
    }

    #[test]
    fn app_bar_messages_keep_their_64_byte_layout() {
        assert_eq!(std::mem::size_of::<AppBarMessage>(), 64);
        assert_eq!(std::mem::offset_of!(AppBarMessage, message), 40);
        assert_eq!(std::mem::offset_of!(AppBarMessage, shared), 48);
        assert_eq!(std::mem::offset_of!(AppBarMessage, source_pid), 56);
    }

    #[test]
    fn only_signed_tray_data_is_read() {
        let read = |signature: u32| {
            let mut data = TrayData {
                signature,
                message: NIM_ADD,
                nid: nid(1, 2, 0),
            };
            let cds = COPYDATASTRUCT {
                dwData: COPYDATA_TRAY,
                cbData: std::mem::size_of::<TrayData>() as u32,
                lpData: (&raw mut data).cast(),
            };
            read_tray_data(&cds).map(|d| d.nid.uid)
        };
        assert_eq!(read(SIGNATURE), Some(2));
        assert_eq!(read(0), None);
    }

    #[test]
    fn whereabouts_reports_clicked_icon_origin_and_size() {
        let ask = |what: u32, window: u32, uid: u32, guid: [u8; 16]| {
            let mut b = Vec::with_capacity(40);
            for v in [SIGNATURE, what, 40, 0, window, uid] {
                b.extend_from_slice(&v.to_le_bytes());
            }
            b.extend_from_slice(&guid);
            b
        };
        let mut clicked = Clicked {
            owner: -256,
            uid: 7,
            guid: None,
            place: RECT {
                left: -300,
                top: 1030,
                right: -268,
                bottom: 1062,
            },
        };
        let pair = |v: Option<isize>| v.map(|v| (v as i16, (v >> 16) as i16));
        assert_eq!(
            pair(whereabouts(&ask(1, 0xFFFF_FF00, 7, [0; 16]), &clicked)),
            Some((-300, 1030))
        );
        assert_eq!(
            pair(whereabouts(&ask(2, 0xFFFF_FF00, 7, [0; 16]), &clicked)),
            Some((32, 32))
        );
        assert_eq!(
            whereabouts(&ask(1, 0xFFFF_FF00, 8, [0; 16]), &clicked),
            None
        );
        let guid_bytes = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        clicked.guid = guid_from_le_bytes(&guid_bytes);
        assert_eq!(
            pair(whereabouts(&ask(1, 0, 0, guid_bytes), &clicked)),
            Some((-300, 1030))
        );
        assert_eq!(whereabouts(&ask(1, 0, 0, guid_bytes)[..30], &clicked), None);
    }

    #[test]
    fn appbar_needs_remarshal_accepts_any_shared_message() {
        let mut data = [0u8; APPBARDATA_BYTES];
        data[0..4].copy_from_slice(&(APPBARDATA_BYTES as u32).to_le_bytes());
        let mut msg = AppBarMessage {
            data,
            message: 99,
            _pad1: 0,
            shared: 0x1234,
            source_pid: 42,
            _pad2: 0,
        };
        assert!(appbar_needs_remarshal(
            std::mem::size_of::<AppBarMessage>() as u32,
            &msg
        ));
        assert!(!appbar_needs_remarshal(32, &msg));
        msg.shared = 0;
        assert!(!appbar_needs_remarshal(
            std::mem::size_of::<AppBarMessage>() as u32,
            &msg
        ));
        msg.shared = 0x1234;
        msg.data[0..4].copy_from_slice(&48u32.to_le_bytes());
        assert!(!appbar_needs_remarshal(
            std::mem::size_of::<AppBarMessage>() as u32,
            &msg
        ));
    }

    #[test]
    fn guid_modify_updates_owner_when_nonzero_and_keeps_when_zero() {
        let mut icons = Vec::new();
        let g = GUID::from_u128(0xABCD);
        let mut add = nid(10, 1, NIF_GUID);
        add.guid = g;
        apply(&mut icons, NIM_ADD, &add, image);
        assert_eq!((icons[0].owner, icons[0].uid), (10, 1));

        let mut mod_zero = nid(0, 99, NIF_GUID | NIF_TIP);
        mod_zero.guid = g;
        apply(&mut icons, NIM_MODIFY, &mod_zero, image);
        assert_eq!((icons[0].owner, icons[0].uid), (10, 1));

        let mut mod_new = nid(20, 5, NIF_GUID | NIF_TIP);
        mod_new.guid = g;
        apply(&mut icons, NIM_MODIFY, &mod_new, image);
        assert_eq!((icons[0].owner, icons[0].uid), (20, 5));
    }

    #[test]
    fn windows_builtin_guids_are_filtered() {
        assert!(is_windows_builtin_guid(Some(GUID::from_u128(
            0x7820_AE73_0000_0000_0000_0000_0000_0000
        ))));
        assert!(is_windows_builtin_guid(Some(GUID::from_u128(
            0x7820_AE76_0000_0000_0000_0000_0000_0000
        ))));
        assert!(!is_windows_builtin_guid(Some(GUID::from_u128(
            0x1234_5678_0000_0000_0000_0000_0000_0000
        ))));
        assert!(!is_windows_builtin_guid(None));
    }

    #[test]
    fn restart_tracker_reasks_only_lost_icons_after_explorer_restart() {
        let mut tracker = RestartTracker {
            explorer_bar: 100,
            ..Default::default()
        };
        let vpn = TrayIcon {
            owner: 500,
            uid: 1,
            guid: None,
            callback: 0,
            version: 0,
            tip: "VPN".into(),
            hidden: false,
            image: None,
        };
        // Normal delete while old taskbar is alive is ignored.
        tracker.remember(&vpn, |h| if h == 100 { 10 } else { 42 });
        assert!(tracker.removed.is_empty());

        // Explorer restart: new bar handle starts settle countdown (2 ticks).
        assert!(tracker.tick(200, true, &[], |_| 42).is_empty());
        // Icon deleted during settle window is remembered.
        tracker.remember(&vpn, |h| if h == 500 { 42 } else { 10 });
        assert_eq!(tracker.removed.len(), 1);
        // First settle tick waits (2 -> 1); second completes (1 -> 0) and re-asks.
        assert!(tracker.tick(200, true, &[], |_| 42).is_empty());
        assert_eq!(tracker.tick(200, true, &[], |_| 42), vec![500]);
    }
}
