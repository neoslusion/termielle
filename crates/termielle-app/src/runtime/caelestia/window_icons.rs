//! App icons of managed windows for the bar's workspace pills (Caelestia's
//! `bar.workspaces.showWindows`). Icons load on a worker thread, since asking
//! a hung window for its icon can block; the bar redraws when they arrive.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::animation::FrameBuffer;

/// Loaded icons by window handle; `None` when the window has none.
type Cache = HashMap<isize, Option<Arc<FrameBuffer>>>;

fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Windows whose icon a worker is loading now.
fn pending() -> &'static Mutex<HashSet<isize>> {
    static PENDING: OnceLock<Mutex<HashSet<isize>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Bumped whenever icons arrive, so the bar knows to redraw.
static GENERATION: AtomicU64 = AtomicU64::new(0);

pub(crate) fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

/// The icon of each window in `windows`, in order, skipping those without
/// one yet. Starts loading the missing ones and forgets closed windows.
pub(crate) fn icons_for(windows: &[isize], live: &HashSet<isize>) -> Vec<Arc<FrameBuffer>> {
    let Ok(mut cache) = cache().lock() else {
        return Vec::new();
    };
    cache.retain(|hwnd, _| live.contains(hwnd));
    let missing: Vec<isize> = windows
        .iter()
        .copied()
        .filter(|h| !cache.contains_key(h))
        .collect();
    let out = windows
        .iter()
        .filter_map(|h| cache.get(h).cloned().flatten())
        .collect();
    drop(cache);
    load(missing);
    out
}

fn load(windows: Vec<isize>) {
    let fresh: Vec<isize> = match pending().lock() {
        Ok(mut p) => windows.into_iter().filter(|h| p.insert(*h)).collect(),
        Err(_) => return,
    };
    if fresh.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        for hwnd in fresh {
            let icon = read_icon(hwnd).map(Arc::new);
            if let Ok(mut c) = cache().lock() {
                c.insert(hwnd, icon);
            }
            if let Ok(mut p) = pending().lock() {
                p.remove(&hwnd);
            }
        }
        GENERATION.fetch_add(1, Ordering::Relaxed);
        super::notify_wm_or_theme_changed();
    });
}

/// Largest icon kept; the bar draws them at 14 dp.
const MAX_ICON_PX: u32 = 32;

/// The window's own icon, else its class icon, decoded.
fn read_icon(hwnd: isize) -> Option<FrameBuffer> {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        GCLP_HICON, GCLP_HICONSM, GetClassLongPtrW, HICON, ICON_BIG, ICON_SMALL2, SMTO_ABORTIFHUNG,
        SendMessageTimeoutW, WM_GETICON,
    };
    let h = HWND(hwnd as *mut core::ffi::c_void);
    let ask = |which: u32| {
        let mut out = 0usize;
        // A hung window answers nothing within 100 ms instead of blocking.
        let _ = unsafe {
            SendMessageTimeoutW(
                h,
                WM_GETICON,
                WPARAM(which as usize),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                100,
                Some(&raw mut out),
            )
        };
        out
    };
    let raw = [
        ask(ICON_BIG),
        ask(ICON_SMALL2),
        unsafe { GetClassLongPtrW(h, GCLP_HICON) },
        unsafe { GetClassLongPtrW(h, GCLP_HICONSM) },
    ]
    .into_iter()
    .find(|&r| r != 0)?;
    let (width, height, pixels_pbgra) =
        crate::tasks::decode_icon(HICON(raw as *mut core::ffi::c_void))?;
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
