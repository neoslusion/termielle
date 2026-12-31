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

use termielle_motion::{CubicBezier, Spring, Timing, Track, current_motion};
use termielle_wm::animation::{Animations, Curve, WorkspaceStyle};
use termielle_wm::geometry::Rect;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_VISIBLE,
    DWMWA_TRANSITIONS_FORCEDISABLED, DwmFlush, DwmRegisterThumbnail, DwmSetWindowAttribute,
    DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows, GWL_EXSTYLE,
    GetLayeredWindowAttributes, GetWindowLongPtrW, IsIconic, IsWindow, IsWindowVisible,
    LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, MA_NOACTIVATE, MSG, PM_REMOVE, PeekMessageW,
    RegisterClassW, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetLayeredWindowAttributes, SetWindowPos,
    WINDOW_EX_STYLE, WM_MOUSEACTIVATE, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{BOOL, PCWSTR, w};

const SLIDE_CLASS: PCWSTR = w!("TermielleWorkspaceSlide");
/// How long the window manager waits for the cover before switching without it.
pub(super) const COVER_WAIT: Duration = Duration::from_millis(120);
/// How long the cover waits for the old windows to hide before it goes anyway.
const HIDE_WAIT: Duration = Duration::from_millis(200);

/// The page of a closed scratchpad. It comes before all scratchpads, so they
/// open from the right or bottom and leave there, as in Hyprland.
pub(super) const NO_SCRATCHPAD: u8 = 0;
/// Scratchpads have the pages after those of the workspaces.
pub(super) const FIRST_SCRATCHPAD: u8 = termielle_wm::MAX_WORKSPACES + 1;

/// One workspace or scratchpad change on one monitor.
pub(super) struct Switch {
    pub(super) id: usize,
    pub(super) area: Rect,
    /// Between the two workspaces, in pixels.
    pub(super) gap: i32,
    pub(super) from: u8,
    pub(super) to: u8,
    pub(super) outgoing: Vec<isize>,
    pub(super) incoming: Vec<isize>,
    pub(super) motion_in: PageMotion,
    pub(super) motion_out: PageMotion,
}

impl Switch {
    /// The workspace stays, and a scratchpad moves over it.
    fn is_scratchpad(&self) -> bool {
        let workspaces = NO_SCRATCHPAD + 1..FIRST_SCRATCHPAD;
        !workspaces.contains(&self.from) && !workspaces.contains(&self.to)
    }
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
                // The thread turns down another monitor's slide.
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
                let mut done = Settled::new(switch.id, settled);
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
pub(super) struct Settled<F: Fn(usize)> {
    pub(super) id: Option<usize>,
    notify: F,
}

impl<F: Fn(usize)> Settled<F> {
    pub(super) fn new(id: usize, notify: F) -> Self {
        Self {
            id: Some(id),
            notify,
        }
    }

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

/// How the dotfiles want `leaf` to move, or our own spring if they set
/// nothing. `None` jumps.
pub(super) fn timing(settings: &Animations, leaf: &str) -> Option<Timing> {
    let Some((animation, curve)) = settings.get(leaf) else {
        return current_motion().retreat().map(Timing::Spring);
    };
    animation.enabled.then(|| match curve {
        Curve::Bezier(points) => Timing::Curve(CubicBezier::new(points), animation.duration()),
        Curve::Spring {
            mass,
            stiffness,
            damping,
        } => Timing::Spring(Spring::new(
            (stiffness / mass).sqrt(),
            damping / (2.0 * (stiffness * mass).sqrt()),
        )),
    })
}

/// How one side of a switch moves.
#[derive(Clone, Copy)]
pub(super) struct PageMotion {
    /// `None` jumps.
    timing: Option<Timing>,
    style: WorkspaceStyle,
}

impl PageMotion {
    /// What the dotfiles set for `leaf`, or our own spring if they set nothing.
    pub(super) fn from_settings(settings: &Animations, leaf: &str) -> Self {
        Self {
            timing: timing(settings, leaf),
            style: settings
                .get(leaf)
                .and_then(|(animation, _)| WorkspaceStyle::parse(&animation.style))
                .unwrap_or_default(),
        }
    }

    pub(super) fn moves(&self) -> bool {
        self.timing.is_some()
    }
}

/// A workspace on the strip. Places count in workspaces: 0 is on screen, 1 is
/// one to the right (or below).
struct Page {
    workspace: u8,
    place: Track,
    target: i32,
    /// Kept while the page is on the strip: changing it midway would jump.
    style: WorkspaceStyle,
}

/// The workspaces of a slide side by side.
struct Strip {
    pages: Vec<Page>,
}

impl Strip {
    fn new(from: u8, style: WorkspaceStyle) -> Self {
        Self {
            pages: vec![Page {
                workspace: from,
                place: Track::new(0.0),
                target: 0,
                style,
            }],
        }
    }

    fn page(&self, workspace: u8) -> Option<&Page> {
        self.pages.iter().find(|p| p.workspace == workspace)
    }

    /// Brings `to` on screen, starting from where everything is now. A
    /// workspace already on the strip is gone back to; a new one goes beside
    /// `from`. Returns the workspace that lost its place to it.
    fn go(
        &mut self,
        now: Instant,
        (from, to): (u8, u8),
        incoming: PageMotion,
        outgoing: PageMotion,
    ) -> Option<u8> {
        let mut replaced = None;
        if self.page(to).is_none() {
            let side = incoming
                .style
                .side
                .unwrap_or(if to > from { 1 } else { -1 });
            let (beside, place) = self
                .page(from)
                .map_or((0, 0.0), |p| (p.target, p.place.at(now)));
            let target = beside + side;
            if let Some(i) = self.pages.iter().position(|p| p.target == target) {
                replaced = Some(self.pages.remove(i).workspace);
            }
            self.pages.push(Page {
                workspace: to,
                place: Track::new(place + side as f32),
                target,
                style: incoming.style,
            });
        }
        let shift = self.page(to).map_or(0, |p| p.target);
        for page in &mut self.pages {
            page.target -= shift;
            let motion = if page.workspace == to {
                incoming
            } else {
                outgoing
            };
            page.place.go(now, page.target as f32, motion.timing);
        }
        replaced
    }

    /// How far right and down of its real place `workspace` is drawn, and how
    /// opaque it is.
    fn look(&self, workspace: u8, now: Instant, (width, height): (i32, i32)) -> (i32, i32, u8) {
        let Some(page) = self.page(workspace) else {
            return (0, 0, u8::MAX);
        };
        let place = page.place.at(now);
        let moved = |size: i32| (place * page.style.distance * size as f32).round() as i32;
        let (x, y) = if page.style.vertical {
            (0, moved(height))
        } else {
            (moved(width), 0)
        };
        let opacity = if page.style.fade {
            ((1.0 - place.abs()).clamp(0.0, 1.0) * 255.0).round() as u8
        } else {
            u8::MAX
        };
        (x, y, opacity)
    }

    fn settled(&self, now: Instant, eps: f32) -> bool {
        self.pages.iter().all(|p| p.place.left(now, eps).is_zero())
    }
}

pub(super) struct Picture {
    pub(super) source: HWND,
    thumb: isize,
    /// The workspace it slides with; `None` stands still (the desktop, pinned
    /// and unmanaged windows).
    page: Option<u8>,
    drawn: Option<(RECT, u8)>,
}

impl Picture {
    /// Draws it at `place` on the cover. A thumbnail ignores how see-through
    /// its window is, so that is added here.
    pub(super) fn put(&mut self, place: RECT, opacity: u8) {
        let own = window_alpha(self.source);
        let opacity = (u16::from(opacity) * u16::from(own) / 255) as u8;
        if self.drawn == Some((place, opacity)) {
            return;
        }
        let properties = DWM_THUMBNAIL_PROPERTIES {
            dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE | DWM_TNP_OPACITY,
            rcDestination: place,
            opacity,
            fVisible: true.into(),
            ..Default::default()
        };
        if unsafe { DwmUpdateThumbnailProperties(self.thumb, &properties) }.is_ok() {
            self.drawn = Some((place, opacity));
        }
    }
}

fn window_alpha(hwnd: HWND) -> u8 {
    let mut alpha = u8::MAX;
    let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
    let read =
        unsafe { GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut flags)) };
    if read.is_ok() && flags.contains(LWA_ALPHA) {
        alpha
    } else {
        u8::MAX
    }
}

impl Drop for Picture {
    fn drop(&mut self) {
        unsafe {
            let _ = DwmUnregisterThumbnail(self.thumb);
        }
    }
}

pub(super) struct Cover {
    hwnd: HWND,
    pub(super) area: Rect,
    /// Bottom first: DWM draws later thumbnails over earlier ones.
    pub(super) pictures: Vec<Picture>,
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
    /// With `click_through`, the mouse reaches the windows underneath.
    pub(super) fn new(area: Rect, click_through: bool) -> windows::core::Result<Self> {
        let through = if click_through {
            WS_EX_LAYERED | WS_EX_TRANSPARENT
        } else {
            WINDOW_EX_STYLE(0)
        };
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
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | through,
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
        let cover = Self {
            hwnd,
            area,
            pictures: Vec::new(),
            waiting: Vec::new(),
        };
        crate::win_util::mark_shell_overlay(hwnd);
        set_transitions(hwnd, false);
        if click_through {
            // A layered window stays invisible until this is set.
            unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), u8::MAX, LWA_ALPHA)? };
        }
        Ok(cover)
    }

    pub(super) fn add(&mut self, source: HWND, page: Option<u8>) {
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

    /// The shown windows the cover goes over, bottom first, and the lowest one
    /// it stays under: the bar, the frame and other topmost windows.
    pub(super) fn windows(&self) -> windows::core::Result<(Vec<HWND>, Option<HWND>)> {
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
                && !termielle_platform::window::is_cloaked(hwnd)
        });
        let lowest_topmost = windows.iter().copied().rfind(|&hwnd| is_topmost(hwnd));
        windows.retain(|&hwnd| !is_topmost(hwnd));
        windows.reverse();
        Ok((windows, lowest_topmost))
    }

    /// Shows the cover, under `above`, once its pictures are drawn.
    pub(super) fn raise(&self, above: Option<HWND>) -> windows::core::Result<()> {
        unsafe {
            SetWindowPos(
                self.hwnd,
                above,
                self.area.left,
                self.area.top,
                self.area.width(),
                self.area.height(),
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )?;
            DwmFlush()
        }
    }

    /// Pictures everything shown on the monitor, and shows the cover.
    fn show(&mut self, switch: &Switch) -> windows::core::Result<()> {
        let (under, above) = self.windows()?;
        for hwnd in under {
            let id = hwnd.0 as isize;
            if !switch.incoming.contains(&id)
                && super::current_visible_rect(hwnd).is_some_and(|r| overlaps(r, self.area))
            {
                let page = switch.outgoing.contains(&id).then_some(switch.from);
                self.add(hwnd, page);
            }
        }
        self.draw(
            &Strip::new(switch.from, switch.motion_out.style),
            Instant::now(),
            switch.gap,
        );
        self.raise(above)
    }

    /// Puts every picture where its real window is, moved along with its page.
    fn draw(&mut self, strip: &Strip, now: Instant, gap: i32) {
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
            let size = (self.area.width() + gap, self.area.height() + gap);
            let (x, y, opacity) = picture
                .page
                .map_or((0, 0, u8::MAX), |ws| strip.look(ws, now, size));
            let place = RECT {
                left: real.left - self.area.left + x,
                top: real.top - self.area.top + y,
                right: real.right - self.area.left + x,
                bottom: real.bottom - self.area.top + y,
            };
            picture.put(place, opacity);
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
    let mut cover = Cover::new(first.0.area, false)?;
    cover.show(&first.0)?;
    let mut strip = Strip::new(first.0.from, first.0.motion_out.style);
    let scratchpad = first.0.is_scratchpad();
    let mut current = first.0.to;
    let mut gap = first.0.gap;
    let mut next = Some(first);
    let mut settled_at: Option<Instant> = None;
    loop {
        if let Some((switch, ready)) = next.take().or_else(|| rx.try_recv().ok())
            // A slide shows one monitor; dropping `ready` turns the other down.
            && switch.area == cover.area
            // The pictures of the one can't move as pages of the other.
            && switch.is_scratchpad() == scratchpad
            // The window manager stopped waiting and switched without it.
            && ready.send(()).is_ok()
        {
            done.id = Some(switch.id);
            current = switch.to;
            gap = switch.gap;
            settled_at = None;
            if let Some(gone) = strip.go(
                Instant::now(),
                (switch.from, switch.to),
                switch.motion_in,
                switch.motion_out,
            ) {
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
        cover.draw(&strip, now, gap);
        let half_pixel = 0.5 / cover.area.width().max(cover.area.height()).max(1) as f32;
        if strip.settled(now, half_pixel) {
            let since = *settled_at.get_or_insert_with(|| {
                done.report();
                now
            });
            if !cover.old_windows_shown(current) || since.elapsed() > HIDE_WAIT {
                break;
            }
        }

        pump();
        unsafe { DwmFlush()? };
    }
    Ok(())
}

/// Handles the messages waiting for this thread's windows.
pub(super) fn pump() {
    let mut msg = MSG::default();
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            DispatchMessageW(&msg);
        }
    }
}

pub(super) fn is_topmost(hwnd: HWND) -> bool {
    unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0 }
}

pub(super) fn overlaps(a: Rect, b: Rect) -> bool {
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

    const SIZE: (i32, i32) = (1000, 500);

    fn motion(line: &str) -> PageMotion {
        let import = termielle_wm::dotfiles::parse_hyprland_str(
            &format!("animations {{\n{line}\n}}"),
            Default::default(),
        );
        PageMotion::from_settings(&import.animations, "workspacesIn")
    }

    #[test]
    fn switching_back_midway_returns_without_a_jump() {
        for line in ["", "animation = workspaces, 1, 5, default"] {
            let m = motion(line);
            let start = Instant::now();
            let mut strip = Strip::new(1, m.style);
            strip.go(start, (1, 2), m, m);
            let midway = start + Duration::from_millis(60);
            let before = strip.look(1, midway, SIZE).0;
            assert!((-999..0).contains(&before), "on its way out: {before}");
            assert_eq!(strip.look(2, midway, SIZE).0, before + 1000);

            assert_eq!(strip.go(midway, (2, 1), m, m), None);
            assert_eq!(strip.look(1, midway, SIZE).0, before, "no jump");
            let end = midway + Duration::from_secs(2);
            assert_eq!(strip.look(1, end, SIZE), (0, 0, 255));
        }
    }

    #[test]
    fn a_third_workspace_takes_the_place_beside_the_current_one() {
        let now = Instant::now();
        let m = motion("");
        let mut strip = Strip::new(1, m.style);
        strip.go(now, (1, 2), m, m);
        assert_eq!(strip.go(now, (2, 3), m, m), None);
        assert_eq!(strip.page(1).unwrap().target, -2);
        strip.go(now, (3, 1), m, m);
        assert_eq!(strip.go(now, (1, 5), m, m), Some(2), "2 stood right of 1");
        assert_eq!(strip.page(1).unwrap().target, -1);
    }

    #[test]
    fn a_scratchpad_leaves_to_where_it_came_from() {
        let m = motion("animation = workspaces, 1, 4, linear, slidefadevert 20%");
        let start = Instant::now();
        let mut strip = Strip::new(NO_SCRATCHPAD, m.style);
        strip.go(start, (NO_SCRATCHPAD, FIRST_SCRATCHPAD), m, m);
        assert_eq!(strip.look(FIRST_SCRATCHPAD, start, SIZE), (0, 100, 0));

        let mut strip = Strip::new(FIRST_SCRATCHPAD, m.style);
        strip.go(start, (FIRST_SCRATCHPAD, NO_SCRATCHPAD), m, m);
        let end = start + Duration::from_secs(1);
        assert_eq!(strip.look(FIRST_SCRATCHPAD, end, SIZE), (0, 100, 0));
    }

    #[test]
    fn the_dotfiles_set_length_direction_and_fade() {
        let m = motion("animation = workspaces, 1, 4, linear, slidefadevert 20%");
        let start = Instant::now();
        let mut strip = Strip::new(1, m.style);
        strip.go(start, (1, 2), m, m);
        assert_eq!(strip.look(2, start, SIZE), (0, 100, 0));
        let (x, y, opacity) = strip.look(2, start + Duration::from_millis(200), SIZE);
        assert_eq!((x, y), (0, 50));
        assert!((127..=128).contains(&opacity));
        assert!(!strip.settled(start + Duration::from_millis(390), 0.001));
        assert!(strip.settled(start + Duration::from_millis(401), 0.001));
        assert!(!motion("animation = workspaces, 0").moves());
    }
}
