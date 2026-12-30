//! Zero-polling clipboard history using `AddClipboardFormatListener` and
//! password-manager privacy filters (adapted from Smooth's `clipboard.rs`).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use windows::Win32::Foundation::{HANDLE, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{CF_DIB, CF_UNICODETEXT};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, HWND_MESSAGE, MSG,
    PostMessageW, PostQuitMessage, RegisterClassW, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_CLIPBOARDUPDATE, WM_DESTROY, WNDCLASSW,
};
use windows::core::{PCWSTR, w};

const MAX_ENTRIES: usize = 40;
const MAX_TEXT_BYTES: usize = 256 * 1024;
const PREVIEW_CHARS: usize = 120;
const CLIP_CLASS: PCWSTR = w!("TermielleClipboardListener");

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardEntry {
    pub id: u64,
    pub preview: String,
    pub text: Option<String>,
    pub is_image: bool,
}

#[derive(Default)]
struct State {
    entries: Vec<ClipboardEntry>,
    next_id: u64,
}

impl State {
    fn push_text(&mut self, text: String) {
        let preview = make_preview(&text);
        if preview.is_empty() {
            return;
        }
        if let Some(pos) = self
            .entries
            .iter()
            .position(|e| !e.is_image && e.text.as_deref() == Some(text.as_str()))
        {
            let entry = self.entries.remove(pos);
            self.entries.insert(0, entry);
            return;
        }
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.entries.insert(
            0,
            ClipboardEntry {
                id: self.next_id,
                preview,
                text: Some(text),
                is_image: false,
            },
        );
        self.entries.truncate(MAX_ENTRIES);
    }

    fn push_image(&mut self, label: String) {
        if self
            .entries
            .first()
            .is_some_and(|e| e.is_image && e.preview == label)
        {
            return;
        }
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.entries.insert(
            0,
            ClipboardEntry {
                id: self.next_id,
                preview: label,
                text: None,
                is_image: true,
            },
        );
        self.entries.truncate(MAX_ENTRIES);
    }
}

pub fn make_preview(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_ws = true;
    let mut count = 0usize;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
                count += 1;
            }
        } else {
            out.push(ch);
            prev_ws = false;
            count += 1;
        }
        if count >= PREVIEW_CHARS {
            out.push('\u{2026}');
            break;
        }
    }
    out.trim().to_owned()
}

struct OpenGuard;
impl OpenGuard {
    fn open() -> Option<Self> {
        for _ in 0..8 {
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Some(Self);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        None
    }
}
impl Drop for OpenGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

unsafe fn copy_hglobal(g: HGLOBAL) -> Option<Vec<u8>> {
    unsafe {
        let p = GlobalLock(g) as *const u8;
        if p.is_null() {
            return None;
        }
        let size = GlobalSize(g);
        let v = std::slice::from_raw_parts(p, size).to_vec();
        let _ = GlobalUnlock(g);
        Some(v)
    }
}

fn read_format_bytes(fmt: u32) -> Option<Vec<u8>> {
    unsafe { copy_hglobal(HGLOBAL(GetClipboardData(fmt).ok()?.0)) }
}

fn read_clipboard_if_allowed(last_seq: &AtomicU32) -> Option<(Option<String>, bool)> {
    let _open = OpenGuard::open()?;
    let seq = unsafe { GetClipboardSequenceNumber() };
    if seq != 0 && seq == last_seq.load(Ordering::Relaxed) {
        return None;
    }
    let allowed = unsafe {
        let has = |f: u32| IsClipboardFormatAvailable(f).is_ok();
        let mut ok = true;
        for name in [
            w!("ExcludeClipboardContentFromMonitorProcessing"),
            w!("Clipboard Viewer Ignore"),
        ] {
            if has(RegisterClipboardFormatW(name)) {
                ok = false;
                break;
            }
        }
        if ok {
            let history = RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory"));
            if has(history) && read_format_bytes(history).is_some_and(|b| b.first() == Some(&0)) {
                ok = false;
            }
        }
        ok
    };
    if !allowed {
        last_seq.store(seq, Ordering::Relaxed);
        return None;
    }
    let result = unsafe {
        let has = |f: u32| IsClipboardFormatAvailable(f).is_ok();
        if has(u32::from(CF_UNICODETEXT.0)) {
            let data = read_format_bytes(u32::from(CF_UNICODETEXT.0))?;
            if data.len() > MAX_TEXT_BYTES {
                return None;
            }
            let u16s: Vec<u16> = data
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|&u| u != 0)
                .collect();
            let text = String::from_utf16_lossy(&u16s);
            (!text.trim().is_empty()).then_some((Some(text), false))
        } else {
            let png = RegisterClipboardFormatW(w!("PNG"));
            if has(png) || has(u32::from(CF_DIB.0)) {
                Some((None, true))
            } else {
                None
            }
        }
    };
    let final_seq = unsafe { GetClipboardSequenceNumber() };
    last_seq.store(final_seq, Ordering::Relaxed);
    result
}

static SHARED_STATE: Mutex<State> = Mutex::new(State {
    entries: Vec::new(),
    next_id: 0,
});
static LAST_SEQ: AtomicU32 = AtomicU32::new(0);
static SUPPRESS_SELF: AtomicBool = AtomicBool::new(false);
static CLIP_HWND: AtomicU64 = AtomicU64::new(0);

unsafe extern "system" fn clip_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            if SUPPRESS_SELF.swap(false, Ordering::AcqRel) {
                LAST_SEQ.store(unsafe { GetClipboardSequenceNumber() }, Ordering::Relaxed);
                return LRESULT(0);
            }
            if let Some((text, is_image)) = read_clipboard_if_allowed(&LAST_SEQ)
                && let Ok(mut st) = SHARED_STATE.lock()
            {
                if let Some(t) = text {
                    st.push_text(t);
                } else if is_image {
                    st.push_image("Image copied".to_owned());
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                let _ = RemoveClipboardFormatListener(hwnd);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

pub struct ClipboardHistory {
    thread: Option<JoinHandle<()>>,
    _alive: Arc<AtomicBool>,
}

impl ClipboardHistory {
    pub fn start() -> Result<Self, String> {
        let alive = Arc::new(AtomicBool::new(true));
        let alive_bg = Arc::clone(&alive);
        let thread = std::thread::Builder::new()
            .name("termielle-clipboard".into())
            .spawn(move || {
                let Ok(instance): windows::core::Result<HINSTANCE> =
                    (unsafe { GetModuleHandleW(None).map(Into::into) })
                else {
                    return;
                };
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(clip_wndproc),
                    hInstance: instance,
                    lpszClassName: CLIP_CLASS,
                    ..Default::default()
                };
                unsafe {
                    let _ = RegisterClassW(&wc);
                }
                let Ok(hwnd) = (unsafe {
                    CreateWindowExW(
                        WINDOW_EX_STYLE(0),
                        CLIP_CLASS,
                        w!(""),
                        WINDOW_STYLE(0),
                        0,
                        0,
                        0,
                        0,
                        Some(HWND_MESSAGE),
                        None,
                        Some(instance),
                        None,
                    )
                }) else {
                    return;
                };
                CLIP_HWND.store(hwnd.0 as u64, Ordering::Release);
                LAST_SEQ.store(unsafe { GetClipboardSequenceNumber() }, Ordering::Relaxed);
                let _ = unsafe { AddClipboardFormatListener(hwnd) };
                let mut msg = MSG::default();
                while alive_bg.load(Ordering::Acquire)
                    && unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.as_bool()
                {
                    unsafe {
                        let _ = TranslateMessage(&raw const msg);
                        let _ = DispatchMessageW(&raw const msg);
                    }
                }
                CLIP_HWND.store(0, Ordering::Release);
            })
            .map_err(|e| format!("failed to spawn clipboard listener: {e}"))?;
        Ok(Self {
            thread: Some(thread),
            _alive: alive,
        })
    }

    pub fn entries() -> Vec<ClipboardEntry> {
        SHARED_STATE
            .lock()
            .map(|s| s.entries.clone())
            .unwrap_or_default()
    }

    pub fn clear() {
        if let Ok(mut s) = SHARED_STATE.lock() {
            s.entries.clear();
        }
    }

    pub fn remove(id: u64) {
        if let Ok(mut s) = SHARED_STATE.lock() {
            s.entries.retain(|e| e.id != id);
        }
    }

    pub fn copy_entry(id: u64) -> bool {
        let text = SHARED_STATE.lock().ok().and_then(|mut s| {
            let pos = s.entries.iter().position(|e| e.id == id)?;
            let entry = s.entries.remove(pos);
            let txt = entry.text.clone();
            s.entries.insert(0, entry);
            txt
        });
        let Some(text) = text else {
            return false;
        };
        write_text(&text)
    }

    pub fn write_text(text: &str) -> bool {
        write_text(text)
    }
}

impl Drop for ClipboardHistory {
    fn drop(&mut self) {
        self._alive.store(false, Ordering::Release);
        let raw = CLIP_HWND.load(Ordering::Acquire);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(raw as *mut _)),
                    windows::Win32::UI::WindowsAndMessaging::WM_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn write_text(text: &str) -> bool {
    SUPPRESS_SELF.store(true, Ordering::Release);
    let Some(_open) = OpenGuard::open() else {
        SUPPRESS_SELF.store(false, Ordering::Release);
        return false;
    };
    let ok = unsafe {
        let _ = EmptyClipboard();
        let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        let bytes = wide.len() * 2;
        let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, bytes) else {
            return false;
        };
        let dst = GlobalLock(mem) as *mut u16;
        if dst.is_null() {
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
        let _ = GlobalUnlock(mem);
        SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(mem.0))).is_ok()
    };
    if !ok {
        SUPPRESS_SELF.store(false, Ordering::Release);
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_collapses_whitespace_and_truncates() {
        assert_eq!(make_preview("  hello \n\t  world  "), "hello world");
        let long = "a".repeat(200);
        let p = make_preview(&long);
        assert!(p.ends_with('\u{2026}'));
        assert_eq!(p.chars().count(), PREVIEW_CHARS + 1);
    }

    #[test]
    fn history_deduplicates_and_caps_entries() {
        let mut st = State::default();
        st.push_text("first".into());
        st.push_text("second".into());
        st.push_text("first".into());
        assert_eq!(st.entries.len(), 2);
        assert_eq!(st.entries[0].preview, "first");
        assert_eq!(st.entries[1].preview, "second");

        for i in 0..60 {
            st.push_text(format!("item {i}"));
        }
        assert_eq!(st.entries.len(), MAX_ENTRIES);
        assert_eq!(st.entries[0].preview, "item 59");
    }
}
