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

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{SHAllocShared, SHFreeShared, SHLockShared, SHUnlockShared};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW,
    DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW,
    GetWindowThreadProcessId, HICON, HWND_BROADCAST, HWND_TOPMOST, IsWindow, KillTimer, MSG,
    MSGFLT_ALLOW, PostMessageW, PostThreadMessageW, RegisterClassW, RegisterWindowMessageW,
    SEND_MESSAGE_TIMEOUT_FLAGS, SMTO_ABORTIFHUNG, SMTO_NORMAL, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SendMessageTimeoutW, SendNotifyMessageW, SetTimer, SetWindowPos, WM_APP,
    WM_CONTEXTMENU, WM_COPYDATA, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_QUIT, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_TIMER, WM_USER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{GUID, PCWSTR, w};

use crate::animation::FrameBuffer;

/// Posted to the shell thread when the icons change.
pub(crate) const MSG_TRAY_CHANGED: u32 = WM_APP + 58;

const TRAY_CLASS: PCWSTR = w!("Shell_TrayWnd");
/// `WM_COPYDATA` kinds: app bar messages and tray icon messages.
const COPYDATA_APPBAR: usize = 0;
const COPYDATA_TRAY: usize = 1;
const ABM_QUERYPOS: u32 = 2;
const ABM_SETPOS: u32 = 3;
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
        if let (false, Some(image)) = (icon.hidden, icon.image.as_ref()) {
            f(i, image, &icon.tip);
        }
    }
}

/// Clicks icon `index` the way Explorer does: button down and up, then the
/// select or context-menu message newer apps listen for.
pub(crate) fn activate(index: usize, right_click: bool) {
    let Some((owner, uid, callback, version)) = state()
        .icons
        .get(index)
        .map(|i| (i.owner, i.uid, i.callback, i.version))
    else {
        return;
    };
    if callback == 0 {
        return;
    }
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
        &[WM_RBUTTONDOWN, WM_RBUTTONUP, WM_CONTEXTMENU]
    } else {
        &[WM_LBUTTONDOWN, WM_LBUTTONUP, NIN_SELECT]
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

    /// Every second: takes the tray back if a restarted Explorer got ahead,
    /// and drops icons whose app has gone.
    fn tick(&self) {
        if unsafe { FindWindowW(TRAY_CLASS, None) }.ok() != Some(self.hwnd) {
            self.claim();
        }
        let mut s = state();
        let before = s.icons.len();
        s.icons.retain(|i| {
            unsafe { IsWindow(Some(HWND(i.owner as *mut core::ffi::c_void))) }.as_bool()
        });
        if s.icons.len() != before {
            changed(&mut s);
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

unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg != WM_COPYDATA || lparam.0 == 0 {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    // SAFETY: WM_COPYDATA's lparam points at a COPYDATASTRUCT for this call.
    let cds = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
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

/// Forwards a position query or change. Explorer cannot open the sender's
/// shared memory when the message comes through this window, so the request
/// is copied into memory shared with Explorer, and Explorer's answer copied
/// back (the approach ManagedShell takes). `None` means "forward unchanged".
fn forward_appbar_position(wparam: WPARAM, cds: &COPYDATASTRUCT) -> Option<usize> {
    if cds.lpData.is_null() || cds.cbData as usize != std::mem::size_of::<AppBarMessage>() {
        return None;
    }
    // SAFETY: the size matches, and the buffer lives for this call.
    let mut msg = unsafe { std::ptr::read_unaligned(cds.lpData.cast::<AppBarMessage>()) };
    if msg.message != ABM_QUERYPOS && msg.message != ABM_SETPOS {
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
            icons.remove(i);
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
}
