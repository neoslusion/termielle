//! Slides live pictures of the old and new workspace past each other when the
//! shown workspace changes.
//!
//! Apps draw their own windows, so moving the real ones every frame would
//! stutter. They switch once, under a cover holding DWM thumbnails of them,
//! and only the thumbnails move, once per compositor frame.
//!
//! Two DWM rules shape this. A hidden window's thumbnail turns into its icon,
//! so the window manager hides the old workspace only after the slide has
//! settled. A thumbnail registered before its window was hidden and shown
//! again stays blank, so a new window's is registered once the window shows.
//!
//! The thread and its cover exist only while something slides.

use std::ffi::c_void;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use termielle_motion::{Animated, current_motion};
use termielle_wm::geometry::Rect;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_RECTDESTINATION, DWM_TNP_VISIBLE,
    DWMWA_TRANSITIONS_FORCEDISABLED, DwmFlush, DwmRegisterThumbnail, DwmSetWindowAttribute,
    DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows, GWL_EXSTYLE,
    GetWindowLongPtrW, IsIconic, IsWindow, IsWindowVisible, MA_NOACTIVATE, MSG, PM_REMOVE,
    PeekMessageW, RegisterClassW, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowPos, WM_MOUSEACTIVATE,
    WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{BOOL, PCWSTR, w};

const SLIDE_CLASS: PCWSTR = w!("TermielleWorkspaceSlide");
/// How long the window manager waits for the cover before switching without it.
const COVER_WAIT: Duration = Duration::from_millis(120);
/// How long the cover waits for the old windows to hide before it goes anyway.
const HIDE_WAIT: Duration = Duration::from_millis(200);

/// One workspace change on one monitor.
pub(super) struct Switch {
    pub(super) id: usize,
    pub(super) area: Rect,
    pub(super) from: u8,
    pub(super) to: u8,
    pub(super) outgoing: Vec<isize>,
    pub(super) incoming: Vec<isize>,
}

type Request = (Switch, mpsc::Sender<()>);

/// Hands workspace changes to the slide thread, starting it when needed.
#[derive(Default)]
pub(super) struct Slider {
    running: Option<(mpsc::Sender<Request>, Rect)>,
}

impl Slider {
    /// Covers the monitor with the pictures of `switch`. On `true` the caller
    /// may show the new windows at once, but must leave the old ones shown
    /// until `settled` is called with this switch's id. `settled` is called
    /// even if the slide fails. On `false` nothing is covered.
    pub(super) fn start(
        &mut self,
        switch: Switch,
        settled: impl Fn(usize) + Send + 'static,
    ) -> bool {
        let area = switch.area;
        let mut request = (switch, mpsc::channel());
        if let Some((tx, running_area)) = self.running.take() {
            let (ready, covered) = request.1;
            match tx.send((request.0, ready)) {
                Ok(()) if running_area == area => {
                    if covered.recv_timeout(COVER_WAIT).is_ok() {
                        self.running = Some((tx, area));
                        return true;
                    }
                    return false;
                }
                // Another monitor's slide: the thread turns it down.
                Ok(()) => return false,
                // It has just ended.
                Err(mpsc::SendError((switch, _))) => request = (switch, mpsc::channel()),
            }
        }
        let (tx, rx) = mpsc::channel();
        let (switch, (ready, covered)) = request;
        let spawned = std::thread::Builder::new()
            .name("termielle-slide".to_owned())
            .spawn(move || {
                let mut done = Settled {
                    id: Some(switch.id),
                    notify: settled,
                };
                if let Err(error) = run(&rx, (switch, ready), &mut done) {
                    crate::runtime::log_window_error(
                        crate::log::LogEvent::DrawFailed,
                        error.code().0,
                    );
                }
            });
        if spawned.is_err() || covered.recv_timeout(COVER_WAIT).is_err() {
            return false;
        }
        self.running = Some((tx, area));
        true
    }
}

/// Reports the latest switch as settled, once, also when the thread unwinds: the
/// old workspace's windows would otherwise stay on screen.
struct Settled<F: Fn(usize)> {
    id: Option<usize>,
    notify: F,
}

impl<F: Fn(usize)> Settled<F> {
    fn report(&mut self) {
        if let Some(id) = self.id.take() {
            (self.notify)(id);
        }
    }
}

impl<F: Fn(usize)> Drop for Settled<F> {
    fn drop(&mut self) {
        self.report();
    }
}

/// The workspaces of a slide side by side, and the spring that looks at them.
struct Strip {
    pages: Vec<(u8, i32)>,
    view: Animated,
}

impl Strip {
    fn new(from: u8) -> Self {
        Self {
            pages: vec![(from, 0)],
            view: Animated::new(0.0),
        }
    }

    fn slot(&self, workspace: u8) -> Option<i32> {
        self.pages
            .iter()
            .find(|(ws, _)| *ws == workspace)
            .map(|&(_, slot)| slot)
    }

    /// Heads for `to`, keeping the current position and speed. A workspace
    /// already on the strip is gone back to; a new one goes beside `from`.
    /// Returns the workspace that lost its place to it.
    fn go(&mut self, now: Instant, from: u8, to: u8) -> Option<u8> {
        let mut replaced = None;
        let slot = self.slot(to).unwrap_or_else(|| {
            let slot = self.slot(from).unwrap_or(0) + if to > from { 1 } else { -1 };
            if let Some(i) = self.pages.iter().position(|&(_, s)| s == slot) {
                replaced = Some(self.pages.remove(i).0);
            }
            self.pages.push((to, slot));
            slot
        });
        self.view.go(now, slot as f32, current_motion().retreat());
        replaced
    }

    /// How far right of its real place `workspace` is drawn.
    fn offset(&self, workspace: u8, now: Instant, width: i32) -> i32 {
        let slot = self.slot(workspace).unwrap_or(0) as f32;
        ((slot - self.view.at(now).0) * width as f32).round() as i32
    }
}

struct Picture {
    source: HWND,
    thumb: isize,
    /// The workspace it slides with; `None` stands still (the desktop, pinned
    /// and unmanaged windows).
    page: Option<u8>,
    drawn: Option<RECT>,
}

impl Drop for Picture {
    fn drop(&mut self) {
        unsafe {
            let _ = DwmUnregisterThumbnail(self.thumb);
        }
    }
}

struct Cover {
    hwnd: HWND,
    area: Rect,
    /// Bottom first: DWM draws later thumbnails over earlier ones.
    pictures: Vec<Picture>,
    /// Hidden windows, whose picture has to wait until they show.
    waiting: Vec<(HWND, u8)>,
}

impl Drop for Cover {
    fn drop(&mut self) {
        self.pictures.clear();
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

impl Cover {
    fn new(area: Rect) -> windows::core::Result<Self> {
        let hwnd = unsafe {
            let instance: HINSTANCE = GetModuleHandleW(None)?.into();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(slide_wndproc),
                hInstance: instance,
                lpszClassName: SLIDE_CLASS,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                SLIDE_CLASS,
                w!(""),
                WS_POPUP,
                area.left,
                area.top,
                area.width(),
                area.height(),
                None,
                None,
                Some(instance),
                None,
            )?
        };
        crate::win_util::mark_shell_overlay(hwnd);
        set_transitions(hwnd, false);
        Ok(Self {
            hwnd,
            area,
            pictures: Vec::new(),
            waiting: Vec::new(),
        })
    }

    fn add(&mut self, source: HWND, page: Option<u8>) {
        if self.pictures.iter().any(|p| p.source == source) {
            return;
        }
        if let Ok(thumb) = unsafe { DwmRegisterThumbnail(self.hwnd, source) } {
            self.pictures.push(Picture {
                source,
                thumb,
                page,
                drawn: None,
            });
        }
    }

    /// Pictures everything shown on the monitor, and shows the cover over the
    /// app windows but under the bar, the frame and other topmost windows.
    fn show(&mut self, switch: &Switch) -> windows::core::Result<()> {
        let mut windows: Vec<HWND> = Vec::new();
        unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
            unsafe { &mut *(lparam.0 as *mut Vec<HWND>) }.push(hwnd);
            BOOL(1)
        }
        unsafe {
            EnumWindows(Some(collect), LPARAM((&raw mut windows) as isize))?;
        }
        windows.retain(|&hwnd| {
            hwnd != self.hwnd
                && unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() }
                && !super::is_dwm_cloaked(hwnd)
        });
        let topmost =
            |hwnd: HWND| unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 } & WS_EX_TOPMOST.0 != 0;
        for &hwnd in windows.iter().rev().filter(|&&hwnd| !topmost(hwnd)) {
            let id = hwnd.0 as isize;
            if !switch.incoming.contains(&id)
                && super::current_visible_rect(hwnd).is_some_and(|r| overlaps(r, self.area))
            {
                let page = switch.outgoing.contains(&id).then_some(switch.from);
                self.add(hwnd, page);
            }
        }
        self.draw(&Strip::new(switch.from), Instant::now());
        let lowest_topmost = windows.iter().copied().rfind(|&hwnd| topmost(hwnd));
        unsafe {
            SetWindowPos(
                self.hwnd,
                lowest_topmost,
                self.area.left,
                self.area.top,
                self.area.width(),
                self.area.height(),
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )?;
            DwmFlush()
        }
    }

    /// Puts every picture where its real window is, moved along with its page.
    fn draw(&mut self, strip: &Strip, now: Instant) {
        let waiting = &mut self.waiting;
        self.pictures.retain(|p| match p.page {
            Some(page) if !unsafe { IsWindowVisible(p.source).as_bool() } => {
                waiting.push((p.source, page));
                false
            }
            _ => true,
        });
        let (shown, waiting) = std::mem::take(&mut self.waiting)
            .into_iter()
            .partition(|&(hwnd, _)| unsafe { IsWindowVisible(hwnd).as_bool() });
        self.waiting = waiting;
        let shown: Vec<(HWND, u8)> = shown;
        for (hwnd, page) in shown {
            self.add(hwnd, Some(page));
        }
        for picture in &mut self.pictures {
            let Some(real) = super::current_visible_rect(picture.source) else {
                continue;
            };
            let shift = picture
                .page
                .map_or(0, |ws| strip.offset(ws, now, self.area.width()));
            let place = RECT {
                left: real.left - self.area.left + shift,
                top: real.top - self.area.top,
                right: real.right - self.area.left + shift,
                bottom: real.bottom - self.area.top,
            };
            if picture.drawn == Some(place) {
                continue;
            }
            let properties = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE,
                rcDestination: place,
                fVisible: true.into(),
                ..Default::default()
            };
            if unsafe { DwmUpdateThumbnailProperties(picture.thumb, &properties) }.is_ok() {
                picture.drawn = Some(place);
            }
        }
    }

    fn old_windows_shown(&self, current: u8) -> bool {
        self.pictures.iter().any(|p| {
            p.page.is_some_and(|ws| ws != current) && unsafe { IsWindowVisible(p.source).as_bool() }
        })
    }
}

fn run<F: Fn(usize)>(
    rx: &mpsc::Receiver<Request>,
    first: Request,
    done: &mut Settled<F>,
) -> windows::core::Result<()> {
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let mut cover = Cover::new(first.0.area)?;
    cover.show(&first.0)?;
    let mut strip = Strip::new(first.0.from);
    let mut current = first.0.to;
    let mut next = Some(first);
    let mut settled_at: Option<Instant> = None;
    loop {
        if let Some((switch, ready)) = next.take().or_else(|| rx.try_recv().ok())
            // A slide shows one monitor; dropping `ready` turns the other down.
            && switch.area == cover.area
            // The window manager stopped waiting and switched without it.
            && ready.send(()).is_ok()
        {
            done.id = Some(switch.id);
            current = switch.to;
            settled_at = None;
            if let Some(gone) = strip.go(Instant::now(), switch.from, switch.to) {
                cover.pictures.retain(|p| p.page != Some(gone));
                cover.waiting.retain(|&(_, ws)| ws != gone);
            }
            cover.waiting.extend(
                switch
                    .incoming
                    .iter()
                    .map(|&id| (HWND(id as *mut c_void), switch.to)),
            );
        }

        let now = Instant::now();
        cover.draw(&strip, now);
        let half_pixel = 0.5 / cover.area.width().max(1) as f32;
        if strip.view.left(now, half_pixel).is_zero() {
            let since = *settled_at.get_or_insert_with(|| {
                done.report();
                now
            });
            if !cover.old_windows_shown(current) || since.elapsed() > HIDE_WAIT {
                break;
            }
        }

        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
            DwmFlush()?;
        }
    }
    Ok(())
}

fn overlaps(a: Rect, b: Rect) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

/// Turns Windows' own fade on showing and hiding `hwnd` on or off.
pub(super) fn set_transitions(hwnd: HWND, on: bool) {
    let disabled = BOOL::from(!on);
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_TRANSITIONS_FORCEDISABLED,
                (&raw const disabled).cast(),
                size_of::<BOOL>() as u32,
            );
        }
    }
}

unsafe extern "system" fn slide_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_back_midway_returns_without_a_jump() {
        let start = Instant::now();
        let mut strip = Strip::new(1);
        strip.go(start, 1, 2);
        let midway = start + Duration::from_millis(60);
        let before = strip.offset(1, midway, 1000);
        assert!((-999..0).contains(&before), "on its way out: {before}");
        assert_eq!(strip.offset(2, midway, 1000), before + 1000);

        assert_eq!(strip.go(midway, 2, 1), None);
        assert_eq!(strip.offset(1, midway, 1000), before, "no jump");
        assert_eq!(strip.offset(1, midway + Duration::from_secs(2), 1000), 0);
    }

    #[test]
    fn a_third_workspace_takes_the_place_beside_the_current_one() {
        let now = Instant::now();
        let mut strip = Strip::new(1);
        strip.go(now, 1, 2);
        assert_eq!(strip.go(now, 2, 3), None);
        assert_eq!(strip.slot(3), Some(2));
        strip.go(now, 3, 1);
        assert_eq!(strip.go(now, 1, 5), Some(2), "2 stood right of 1");
        assert_eq!(strip.slot(5), Some(1));
    }
}
