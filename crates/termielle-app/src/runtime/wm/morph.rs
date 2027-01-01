//! Animates windows that open, close or get a new place.
//!
//! Like the workspace slide, this moves DWM thumbnails on a cover while the
//! real windows underneath already stand in their final places. The cover lets
//! clicks through to them.
//!
//! A closed window's thumbnail goes blank at once, so a closing window is a
//! frozen copy of the screen, taken just before our own close command sends
//! `WM_CLOSE`, or when the mouse goes down on the close button. Windows closed
//! any other way leave without one.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use termielle_motion::{Timing, Track};
use termielle_wm::animation::{Animations, WindowStyle};
use termielle_wm::geometry::Rect;
use windows::Win32::Foundation::{
    COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    BLENDFUNCTION, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject,
    GetDC, HBITMAP, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowDisplayAffinity, HTCLOSE,
    IsWindowVisible, PostMessageW, RegisterClassW, SMTO_ABORTIFHUNG, SW_SHOWNA,
    SendMessageTimeoutW, ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WM_CLOSE, WM_NCHITTEST,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use super::slide::{COVER_WAIT, Cover, Settled, overlaps, pump, timing};

const GHOST_CLASS: PCWSTR = w!("TermielleClosedWindow");
/// Far off every screen: only the ghost's thumbnail is meant to be seen.
const GHOST_PLACE: POINT = POINT {
    x: -30000,
    y: -30000,
};
/// How long a window may take to close and still get its closing animation.
const CLOSE_WAIT: Duration = Duration::from_secs(2);
/// How long an app may take to say what the pointer is on, in milliseconds.
const HIT_TEST_WAIT: u32 = 100;
/// The corner that holds the close button, in logical pixels.
const CLOSE_CORNER: i32 = 64;

/// What the dotfiles say about windows; a `None` jumps.
#[derive(Clone, Copy)]
pub(super) struct Motions {
    open: Option<Timing>,
    open_style: WindowStyle,
    close: Option<Timing>,
    close_style: WindowStyle,
    shift: Option<Timing>,
    fade_in: Option<Timing>,
    fade_out: Option<Timing>,
}

impl Motions {
    pub(super) fn from_settings(settings: &Animations) -> Self {
        let style = |leaf| {
            settings
                .get(leaf)
                .map_or(WindowStyle::UNSET, |(animation, _)| {
                    WindowStyle::parse(&animation.style).unwrap_or_default()
                })
        };
        Self {
            open: timing(settings, "windowsIn"),
            open_style: style("windowsIn"),
            close: timing(settings, "windowsOut"),
            close_style: style("windowsOut"),
            shift: timing(settings, "windowsMove"),
            fade_in: timing(settings, "fadeIn"),
            fade_out: timing(settings, "fadeOut"),
        }
    }

    pub(super) fn opens(&self) -> bool {
        self.open.is_some() || self.fade_in.is_some()
    }

    pub(super) fn closes(&self) -> bool {
        self.close.is_some() || self.fade_out.is_some()
    }

    pub(super) fn shifts(&self) -> bool {
        self.shift.is_some()
    }
}

/// A window that opened, or got a new place.
#[derive(Clone, Copy)]
pub(super) struct Move {
    pub(super) window: isize,
    pub(super) from: Rect,
    pub(super) to: Rect,
    pub(super) opened: bool,
}

/// What one layout change does to the windows of one monitor.
pub(super) struct Change {
    pub(super) id: usize,
    pub(super) area: Rect,
    pub(super) moves: Vec<Move>,
    pub(super) closed: Option<Snapshot>,
    pub(super) motions: Motions,
}

type Request = (Change, mpsc::Sender<()>);

/// Hands layout changes to the animating thread, starting it when needed.
#[derive(Default)]
pub(super) struct Morpher {
    running: Option<(mpsc::Sender<Request>, Rect)>,
}

impl Morpher {
    /// On `true` pictures cover the windows of `change`, which may then be
    /// placed at once, and `settled` is called with its id at the end.
    pub(super) fn start(
        &mut self,
        change: Change,
        settled: impl Fn(usize) + Send + 'static,
    ) -> bool {
        let area = change.area;
        let (ready, covered) = mpsc::channel();
        let mut request = (change, ready);
        // Dropping the sender of another monitor's animation ends it.
        if let Some((tx, _)) = self.running.take().filter(|(_, running)| *running == area) {
            match tx.send(request) {
                Ok(()) => {
                    let taken = covered.recv_timeout(COVER_WAIT).is_ok();
                    self.running = taken.then_some((tx, area));
                    return taken;
                }
                // It has just ended.
                Err(mpsc::SendError(unsent)) => request = unsent,
            }
        }
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("termielle-morph".to_owned())
            .spawn(move || {
                let mut done = Settled::new(request.0.id, settled);
                if let Err(error) = run(&rx, request, &mut done) {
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

    /// Ends what is running: the windows are then seen in their final places.
    pub(super) fn stop(&mut self) {
        self.running = None;
    }
}

/// Where a picture is and how opaque, on its way to `target`.
struct Actor {
    target: Rect,
    sides: [Track; 4],
    opacity: Track,
}

impl Actor {
    fn new(at: Rect, opacity: f32) -> Self {
        Self {
            target: at,
            sides: sides(at).map(|v| Track::new(v as f32)),
            opacity: Track::new(opacity),
        }
    }

    fn go(&mut self, now: Instant, target: Rect, timing: Option<Timing>) {
        // The same goal again must not restart the curve.
        if self.target == target {
            return;
        }
        self.target = target;
        for (side, to) in self.sides.iter_mut().zip(sides(target)) {
            side.go(now, to as f32, timing);
        }
    }

    fn look(&self, now: Instant) -> (Rect, f32) {
        let [left, top, right, bottom] = self.sides.map(|side| side.at(now).round() as i32);
        (
            Rect::new(left, top, right, bottom),
            self.opacity.at(now).clamp(0.0, 1.0),
        )
    }

    fn settled(&self, now: Instant) -> bool {
        self.sides.iter().all(|side| side.left(now, 0.5).is_zero())
            && self.opacity.left(now, 0.004).is_zero()
    }
}

fn sides(r: Rect) -> [i32; 4] {
    [r.left, r.top, r.right, r.bottom]
}

#[derive(Default)]
struct Stage {
    actors: HashMap<isize, Actor>,
}

impl Stage {
    fn moved(&mut self, now: Instant, m: Move, area: Rect, motions: &Motions) {
        if m.opened {
            let start = match motions.open {
                Some(_) => motions.open_style.away(m.to, area),
                None => m.to,
            };
            let mut actor = Actor::new(start, 0.0);
            actor.go(now, m.to, motions.open);
            actor.opacity.go(now, 1.0, motions.fade_in);
            self.actors.insert(m.window, actor);
        } else {
            self.actors
                .entry(m.window)
                .or_insert_with(|| Actor::new(m.from, 1.0))
                .go(now, m.to, motions.shift);
        }
    }

    /// Sends the closed `window` off, drawn from now on by `ghost`.
    fn closed(
        &mut self,
        now: Instant,
        (window, ghost): (isize, isize),
        rect: Rect,
        area: Rect,
        motions: &Motions,
    ) {
        let mut actor = self
            .actors
            .remove(&window)
            .unwrap_or_else(|| Actor::new(rect, 1.0));
        if motions.close.is_some() {
            actor.go(now, motions.close_style.away(rect, area), motions.close);
        }
        if motions.fade_out.is_some() {
            actor.opacity.go(now, 0.0, motions.fade_out);
        }
        self.actors.insert(ghost, actor);
    }

    fn settled(&self, now: Instant) -> bool {
        self.actors.values().all(|actor| actor.settled(now))
    }
}

/// A copy of a window's pixels.
pub(super) struct Snapshot {
    window: isize,
    rect: Rect,
    /// An `HBITMAP`: unlike a DC, it outlives the thread that made it.
    bitmap: isize,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(HBITMAP(self.bitmap as *mut c_void).into());
        }
    }
}

impl Snapshot {
    pub(super) fn rect(&self) -> Rect {
        self.rect
    }

    /// Copies the window from the screen, with whatever lies over it. `None`
    /// also for windows that forbid being captured: those would turn black.
    fn take(hwnd: HWND) -> Option<Self> {
        let mut affinity = 0;
        let _ = unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) };
        let rect = super::current_visible_rect(hwnd)?;
        if affinity != 0 || rect.width() <= 0 || rect.height() <= 0 {
            return None;
        }
        unsafe {
            let screen = GetDC(None);
            let memory = CreateCompatibleDC(Some(screen));
            let bitmap = CreateCompatibleBitmap(screen, rect.width(), rect.height());
            let old = SelectObject(memory, bitmap.into());
            let copied = BitBlt(
                memory,
                0,
                0,
                rect.width(),
                rect.height(),
                Some(screen),
                rect.left,
                rect.top,
                SRCCOPY,
            );
            SelectObject(memory, old);
            let _ = DeleteDC(memory);
            ReleaseDC(None, screen);
            let snapshot = Self {
                window: hwnd.0 as isize,
                rect,
                bitmap: bitmap.0 as isize,
            };
            copied.is_ok().then_some(snapshot)
        }
    }
}

/// The picture of the window that is being closed.
#[derive(Clone, Default)]
pub(super) struct Closing(Arc<Mutex<Option<Snapshot>>>);

impl Closing {
    /// Pictures `hwnd`, then asks it to close.
    pub(super) fn close(&self, hwnd: HWND) {
        if !self.picture(hwnd, |_| true, ask_to_close) {
            ask_to_close(hwnd);
        }
    }

    /// Pictures `hwnd` if the point is on its close button: once the button
    /// comes up, the app may be gone too soon.
    pub(super) fn expect(&self, hwnd: HWND, at: POINT) {
        self.picture(hwnd, move |hwnd| on_close_button(hwnd, at), |_| {});
    }

    /// Keeps a picture of `hwnd` for a while if it is `wanted`, and calls `then`
    /// once it is taken. Copying the screen takes about 20 ms, too long for the
    /// window manager's thread and its mouse hook.
    fn picture(
        &self,
        hwnd: HWND,
        wanted: impl FnOnce(HWND) -> bool + Send + 'static,
        then: impl FnOnce(HWND) + Send + 'static,
    ) -> bool {
        let raw = hwnd.0 as isize;
        let slot = self.clone();
        std::thread::Builder::new()
            .name("termielle-close".to_owned())
            .spawn(move || {
                unsafe {
                    let _ =
                        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                }
                let hwnd = HWND(raw as *mut c_void);
                if !wanted(hwnd) {
                    return;
                }
                let snapshot = Snapshot::take(hwnd);
                let bitmap = snapshot.as_ref().map(|s| s.bitmap);
                *slot.lock() = snapshot;
                then(hwnd);
                // An app may ask to save first; its old picture is then no use.
                std::thread::sleep(CLOSE_WAIT);
                let mut held = slot.lock();
                if held.as_ref().map(|s| s.bitmap) == bitmap {
                    *held = None;
                }
            })
            .is_ok()
    }

    pub(super) fn take(&self, window: isize) -> Option<Snapshot> {
        self.lock().take_if(|s| s.window == window)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Snapshot>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(super) fn ask_to_close(hwnd: HWND) {
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}

/// Whether `at` is in the corner of a window at `rect` that holds the close
/// button, so that other clicks needn't bother the app.
pub(super) fn near_close_button(rect: Rect, dpi: u32, at: POINT) -> bool {
    let reach = CLOSE_CORNER * dpi as i32 / 96;
    (rect.right - reach..rect.right).contains(&at.x) && (rect.top..rect.top + reach).contains(&at.y)
}

fn on_close_button(hwnd: HWND, at: POINT) -> bool {
    let place = (at.x & 0xffff) | (at.y & 0xffff) << 16;
    let mut part = 0;
    let answered = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_NCHITTEST,
            WPARAM(0),
            LPARAM(place as isize),
            SMTO_ABORTIFHUNG,
            HIT_TEST_WAIT,
            Some(&raw mut part),
        )
    };
    answered.0 != 0 && part == HTCLOSE as usize
}

/// An off-screen window showing a [`Snapshot`], for the cover to picture.
struct Ghost(HWND);

impl Drop for Ghost {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

impl Ghost {
    fn new(snapshot: &Snapshot) -> windows::core::Result<Self> {
        unsafe {
            let instance: HINSTANCE = GetModuleHandleW(None)?.into();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(ghost_wndproc),
                hInstance: instance,
                lpszClassName: GHOST_CLASS,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
            let (width, height) = (snapshot.rect.width(), snapshot.rect.height());
            let ghost = Self(CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                GHOST_CLASS,
                w!(""),
                WS_POPUP,
                GHOST_PLACE.x,
                GHOST_PLACE.y,
                width,
                height,
                None,
                None,
                Some(instance),
                None,
            )?);
            crate::win_util::mark_shell_overlay(ghost.0);
            super::slide::set_transitions(ghost.0, false);
            let memory = CreateCompatibleDC(None);
            let old = SelectObject(memory, HBITMAP(snapshot.bitmap as *mut c_void).into());
            let updated = UpdateLayeredWindow(
                ghost.0,
                None,
                Some(&GHOST_PLACE),
                Some(&SIZE {
                    cx: width,
                    cy: height,
                }),
                Some(memory),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&BLENDFUNCTION {
                    SourceConstantAlpha: u8::MAX,
                    ..Default::default()
                }),
                ULW_ALPHA,
            );
            SelectObject(memory, old);
            let _ = DeleteDC(memory);
            updated?;
            let _ = ShowWindow(ghost.0, SW_SHOWNA);
            Ok(ghost)
        }
    }
}

struct Scene {
    cover: Cover,
    stage: Stage,
    ghosts: Vec<Ghost>,
}

impl Scene {
    fn add(&mut self, now: Instant, change: Change) -> windows::core::Result<()> {
        for &m in &change.moves {
            self.stage.moved(now, m, change.area, &change.motions);
            let hwnd = HWND(m.window as *mut c_void);
            if unsafe { IsWindowVisible(hwnd).as_bool() } && !super::slide::is_topmost(hwnd) {
                self.cover.add(hwnd, None);
            }
        }
        if let Some(snapshot) = &change.closed {
            let ghost = Ghost::new(snapshot)?;
            let ids = (snapshot.window, ghost.0.0 as isize);
            self.stage
                .closed(now, ids, snapshot.rect, change.area, &change.motions);
            self.cover.add(ghost.0, None);
            self.ghosts.push(ghost);
        }
        Ok(())
    }

    fn draw(&mut self, now: Instant) {
        let Self {
            cover,
            stage,
            ghosts,
        } = self;
        ghosts.retain(|ghost| {
            let id = ghost.0.0 as isize;
            let gone = stage.actors.get(&id).is_none_or(|a| a.settled(now));
            if gone {
                stage.actors.remove(&id);
                cover.pictures.retain(|p| p.source != ghost.0);
            }
            !gone
        });
        // Closed and hidden windows would show blank, or as their icon.
        cover
            .pictures
            .retain(|p| unsafe { IsWindowVisible(p.source).as_bool() });
        for picture in &mut cover.pictures {
            let (rect, opacity) = match stage.actors.get(&(picture.source.0 as isize)) {
                Some(actor) => actor.look(now),
                None => match super::current_visible_rect(picture.source) {
                    Some(real) => (real, 1.0),
                    None => continue,
                },
            };
            let place = RECT {
                left: rect.left - cover.area.left,
                top: rect.top - cover.area.top,
                right: rect.right - cover.area.left,
                bottom: rect.bottom - cover.area.top,
            };
            picture.put(place, (opacity * 255.0).round() as u8);
        }
    }
}

fn run<F: Fn(usize)>(
    rx: &mpsc::Receiver<Request>,
    (first, ready): Request,
    done: &mut Settled<F>,
) -> windows::core::Result<()> {
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let mut scene = Scene {
        cover: Cover::new(first.area, true)?,
        stage: Stage::default(),
        ghosts: Vec::new(),
    };
    let (under, above) = scene.cover.windows()?;
    for hwnd in under {
        if super::current_visible_rect(hwnd).is_some_and(|r| overlaps(r, first.area)) {
            scene.cover.add(hwnd, None);
        }
    }
    let now = Instant::now();
    scene.add(now, first)?;
    scene.draw(now);
    scene.cover.raise(above)?;
    if ready.send(()).is_err() {
        // The window manager stopped waiting and went on without pictures.
        return Ok(());
    }
    loop {
        let now = Instant::now();
        match rx.try_recv() {
            Ok((change, ready)) => {
                if ready.send(()).is_ok() {
                    done.id = Some(change.id);
                    scene.add(now, change)?;
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
            Err(mpsc::TryRecvError::Empty) => {}
        }
        scene.draw(now);
        if scene.stage.settled(now) {
            return Ok(());
        }
        pump();
        unsafe { DwmFlush()? };
    }
}

unsafe extern "system" fn ghost_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: Rect = Rect {
        left: 0,
        top: 0,
        right: 1000,
        bottom: 500,
    };

    fn motions(lines: &str) -> Motions {
        let import = termielle_wm::dotfiles::parse_hyprland_str(
            &format!("animations {{\n{lines}\n}}"),
            Default::default(),
        );
        Motions::from_settings(&import.animations)
    }

    #[test]
    fn only_a_press_on_the_close_button_expects_a_close() {
        let hidden = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("#32770"),
                w!(""),
                windows::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW,
                100,
                100,
                600,
                400,
                None,
                None,
                None,
                None,
            )
        }
        .unwrap();
        let on = |x, y| on_close_button(hidden, POINT { x, y });
        let (close, title, inside) = (on(675, 115), on(300, 115), on(400, 300));
        unsafe { DestroyWindow(hidden) }.unwrap();
        assert!(close && !title && !inside, "{close} {title} {inside}");

        let rect = Rect::new(100, 100, 700, 500);
        let near = |dpi, x, y| near_close_button(rect, dpi, POINT { x, y });
        assert!(near(96, 675, 115) && near(192, 600, 200));
        assert!(!near(96, 600, 115) && !near(96, 675, 200) && !near(96, 700, 115));
    }

    #[test]
    fn windows_open_move_and_close_as_the_dotfiles_say() {
        let m = motions(
            "animation = windowsIn, 1, 4, linear, popin 50%
             animation = windowsOut, 1, 2, linear, slide left
             animation = windowsMove, 1, 4, linear
             animation = fade, 1, 4, linear",
        );
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let home = Rect::new(100, 100, 300, 180);
        let mut stage = Stage::default();
        let opened = Move {
            window: 1,
            from: home,
            to: home,
            opened: true,
        };
        stage.moved(start, opened, AREA, &m);
        assert_eq!(
            stage.actors[&1].look(start),
            (Rect::new(150, 120, 250, 160), 0.0)
        );

        // Moved before it is fully open: it goes on from where it is.
        let (halfway, opacity) = stage.actors[&1].look(at(200));
        assert_eq!(halfway, Rect::new(125, 110, 275, 170));
        let to = Rect::new(500, 100, 700, 180);
        let moved = Move {
            to,
            opened: false,
            ..opened
        };
        stage.moved(at(200), moved, AREA, &m);
        assert_eq!(stage.actors[&1].look(at(200)), (halfway, opacity));
        // Asked for the same place again, it keeps its pace.
        stage.moved(at(400), moved, AREA, &m);
        assert!(stage.settled(at(601)));
        assert_eq!(stage.actors[&1].look(at(601)), (to, 1.0));

        stage.closed(at(700), (1, 9), to, AREA, &m);
        assert!(!stage.actors.contains_key(&1));
        assert_eq!(stage.actors[&9].look(at(700)), (to, 1.0), "no jump");
        assert_eq!(
            stage.actors[&9].look(at(1101)),
            (Rect::new(300, 100, 500, 180), 0.0)
        );
    }

    #[test]
    fn animations_turned_off_jump() {
        let m = motions("animation = windows, 0\nanimation = fade, 0");
        assert!(!m.opens() && !m.closes() && !m.shifts());
        assert!(motions("").opens(), "on unless the dotfiles say otherwise");
    }

    /// Runs the real thread on hidden-away windows of our own.
    #[test]
    fn a_closed_window_is_animated_and_reported_once() {
        let snapshot = {
            let screen = unsafe { GetDC(None) };
            let bitmap = unsafe { CreateCompatibleBitmap(screen, 80, 60) };
            unsafe { ReleaseDC(None, screen) };
            Snapshot {
                window: 1,
                rect: Rect::new(-29000, -29000, -28920, -28940),
                bitmap: bitmap.0 as isize,
            }
        };
        let (tx, rx) = mpsc::channel();
        let mut morpher = Morpher::default();
        let started = Instant::now();
        let covered = morpher.start(
            Change {
                id: 7,
                area: Rect::new(-29000, -29000, -28800, -28800),
                moves: Vec::new(),
                closed: Some(snapshot),
                motions: motions("animation = global, 1, 2, linear"),
            },
            move |id| tx.send(id).unwrap(),
        );
        assert!(covered);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(7));
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_err(), "once");
    }
}
