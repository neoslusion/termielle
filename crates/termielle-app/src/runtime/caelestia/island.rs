//! A dynamic island at the top centre of the main screen
//! (`TermielleCaelestiaIsland`), in Caelestia's colours.
//!
//! It rests as a small pill with the clock, widens to the playing track,
//! and grows for a moment to show a new notification or a volume, mic or
//! brightness change. Clicking the playing track opens a small player.
//! The shape springs between sizes; content fades in as the shape lands.
//!
//! The [`Character`] plays beside the clock and the track. Its frames go over
//! a kept copy of the settled island, so moving it redraws no text or shapes.

use std::time::Instant;

use super::backdrop;
use super::character::Character;
use super::compose::{self, ComposedPanel};
use super::frame::{Corner, paint_concave_corner};
use super::input::InputQueue;
use super::panel_window::PanelWindow;
use super::space;
use super::ui::{self, icon};
use crate::animation::notch::{
    Align, Face, blend_frame_over, blit_rounded_pixels, draw_label, draw_rounded_rect, smoothstep,
    sx,
};
use crate::animation::{FrameBuffer, dwrite};
use crate::bar::volume::VolumeSnapshot;
use crate::runtime::layered::present_layered;
use crate::tasks::ThumbBitmap;
use crate::theme::wallpaper::CaelestiaScheme;
use termielle_core::VisualState;
use termielle_motion::Spring2D;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DestroyWindow, HWND_TOPMOST, MA_NOACTIVATE, SW_HIDE, SW_SHOWNOACTIVATE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetWindowPos, ShowWindow, WM_APP,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCHITTEST, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};
use windows::core::{PCWSTR, w};

const ISLAND_CLASS: PCWSTR = w!("TermielleCaelestiaIsland");
pub(crate) const MSG_ISLAND_INPUT: u32 = WM_APP + 63;
const WM_MOUSELEAVE: u32 = 0x02A3;
/// Gap above the floating pill when there is no frame to hang from, in dp.
const TOP_GAP_DP: u32 = 6;
/// The character's height, and the room it takes left of the content, in dp.
const CHARACTER_DP: u32 = 34;
const CHARACTER_ROOM_DP: u32 = 46;
const CHARACTER_X_DP: i32 = 8;
/// Room each "in use" dot takes right of the content: 6 dp, and a gap of 4.
const DOT_ROOM_DP: u32 = 6 + space::XS as u32;
/// Radius of the concave corners joining the island to the frame, in dp.
const FILLET_DP: u32 = 10;

/// The track the media player reports.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Track {
    pub(crate) title: String,
    pub(crate) artist: String,
    /// The player's app id, which media commands are sent to.
    pub(crate) app: String,
    pub(crate) playing: bool,
    /// Cover art or video thumbnail, when the player gives one.
    pub(crate) art: Option<ThumbBitmap>,
}

/// A level change to show: volume, microphone or brightness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Level {
    pub(crate) glyph: &'static str,
    pub(crate) percent: u8,
    pub(crate) muted: bool,
}

/// Volume, microphone and brightness as last seen.
pub(crate) type Levels = (Option<VolumeSnapshot>, Option<VolumeSnapshot>, Option<u8>);

/// The level to show after a change from `before` to `now`: brightness or
/// the microphone when that is what moved, else the volume.
pub(crate) fn changed_level(before: Levels, now: Levels) -> Option<Level> {
    let volume = |v: VolumeSnapshot, glyph| Level {
        glyph,
        percent: v.level,
        muted: v.muted,
    };
    if now.2 != before.2 {
        if let Some(percent) = now.2 {
            return Some(Level {
                glyph: icon::BRIGHTNESS,
                percent,
                muted: false,
            });
        }
    }
    if now.1 != before.1 {
        if let Some(mic) = now.1 {
            return Some(volume(mic, icon::MIC));
        }
    }
    now.0.map(|v| volume(v, icon::VOLUME))
}

/// What the island shows, by priority.
#[derive(Clone, Debug, PartialEq)]
enum View {
    Clock(String),
    Media(Track),
    Timer {
        label: String,
        remaining_secs: u64,
        progress: f32,
    },
    Level(Level),
    Alert {
        title: String,
        body: String,
    },
    Player(Track),
    Swatch {
        bgra: [u8; 4],
        hex: String,
        live: bool,
    },
}

impl View {
    /// Width, height and corner radius in dp, with room for the character and
    /// the microphone and camera `dots`.
    fn size(&self, character: bool, dots: (bool, bool)) -> (u32, u32, u32) {
        let (w, h, r) = match self {
            Self::Clock(_) if character => (62 + CHARACTER_ROOM_DP, 36, 18),
            Self::Media(_) if character => (240 + CHARACTER_ROOM_DP, 36, 18),
            Self::Clock(_) => (88, 30, 15),
            Self::Timer { .. } => (188, 32, 16),
            Self::Swatch { .. } => (168, 34, 17),
            Self::Media(_) | Self::Level(_) => (240, 30, 15),
            Self::Alert { .. } => (360, 58, 22),
            Self::Player(_) => (360, 104, 26),
        };
        (w + dots_room(self, dots), h, r)
    }
}

/// Room for the microphone and camera `dots` right of `view`, in dp.
fn dots_room(view: &View, dots: (bool, bool)) -> u32 {
    match (has_character(view), dots) {
        (false, _) | (_, (false, false)) => 0,
        (true, (true, true)) => 2 * DOT_ROOM_DP,
        (true, _) => DOT_ROOM_DP,
    }
}

/// Whether the character stands beside `view`.
fn has_character(view: &View) -> bool {
    matches!(view, View::Clock(_) | View::Media(_))
}

/// What a click asks the shell to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum IslandAction {
    None,
    Redraw,
    OpenDashboard,
    OpenSidebar,
    /// A media command for the player with this app id.
    Media(crate::tasks::transport::Command, String),
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum IslandEvent {
    Press(i32, i32),
    Click(i32, i32),
    Leave,
}

/// The texts of one drawing that fade when they change.
#[derive(Default)]
struct TextLayers {
    texts: Vec<termielle_compose::TextStrip>,
    marquee: Option<IslandMarquee>,
}

/// Pending GPU scrolling marquee computed during `draw_view` (logical slot + strip).
struct IslandMarquee {
    slot: &'static str,
    slot_dp: (i32, i32, u32, u32),
    stride_px: f32,
    strip: FrameBuffer,
    content_key: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hit {
    Prev,
    Toggle,
    Next,
}

thread_local! {
    static INPUT: InputQueue<IslandEvent> = const { InputQueue::new(MSG_ISLAND_INPUT) };
}

pub(crate) fn drain_island_events() -> Vec<IslandEvent> {
    INPUT.with(InputQueue::drain)
}

fn push_event(ev: IslandEvent) {
    INPUT.with(|q| q.push(ev));
}

unsafe extern "system" fn island_wndproc(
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
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            INPUT.with(|q| q.track_leave(hwnd));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            INPUT.with(|q| q.left(IslandEvent::Leave));
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = compose::content_xy(hwnd, lparam);
            push_event(IslandEvent::Press(x, y));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = compose::content_xy(hwnd, lparam);
            push_event(IslandEvent::Click(x, y));
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Where the island sits. It is centred like the dashboard, over the space
/// right of the bar; with the outer frame it hangs from the frame's top
/// band, else it floats just below the screen top.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Placement {
    pub(crate) monitor: RECT,
    pub(crate) scale: f32,
    /// Space the bar or frame takes at the left, in dp.
    pub(crate) left_inset_dp: u32,
    /// Space the frame takes at the right, in dp.
    pub(crate) right_inset_dp: u32,
    /// The frame's top band in dp, when the outer frame is on.
    pub(crate) frame_dp: Option<u32>,
}

impl Placement {
    /// Horizontal centre of the island in device pixels.
    fn centre_x(&self) -> i32 {
        let px = |dp: u32| (dp as f32 * self.scale).round() as i32;
        let (left, right) = (px(self.left_inset_dp), px(self.right_inset_dp));
        self.monitor.left + left + (self.monitor.right - self.monitor.left - left - right) / 2
    }

    fn top_y(&self) -> i32 {
        let dp = self.frame_dp.unwrap_or(TOP_GAP_DP);
        self.monitor.top + (dp as f32 * self.scale).round() as i32
    }
}

pub(crate) struct Island {
    hwnd: HWND,
    shown: bool,
    clock: String,
    track: Option<Track>,
    art_color: Option<[u8; 4]>,
    audio_energy: f32,
    timer: Option<(String, u64, f32)>,
    swatch: Option<([u8; 4], String, bool)>,
    privacy_dots: (bool, bool),
    rendered_privacy_dots: (bool, bool),
    level: Option<Level>,
    alert: Option<(u64, String, String)>,
    /// The notification clicked away: it stays hidden until a newer one.
    dismissed_alert: u64,
    expanded: bool,
    view: View,
    character: Character,
    /// Whether the island is laid out with the character.
    with_character: bool,
    /// [`backdrop::island_generation`] it was drawn with.
    backdrop: u64,
    /// The island without the character, once settled.
    base: FrameBuffer,
    /// Current width, height and radius in dp; springs toward the view's size.
    size: (u32, u32, u32),
    spring: Option<Spring2D>,
    last_step: Instant,
    placement: Option<Placement>,
    scheme: CaelestiaScheme,
    /// The fonts the last drawing used.
    fonts: u32,
    frame: FrameBuffer,
    content_scratch: FrameBuffer,
    corner_scratch: FrameBuffer,
    hits: Vec<(Hit, RECT)>,
    composed: Option<ComposedPanel>,
    /// Previous logical `(w, h, r)` saved when a composed view changes size,
    /// consumed once by `show_frame` to kick off a GPU spring morph.
    pending_morph: Option<(u32, u32, u32)>,
    pending_hop: bool,
    pending_dip: bool,
    /// Texts over the current frame. The marquee is placed from the content's
    /// corner, which is given in dp.
    layers: ((i32, i32), TextLayers),
}

impl Island {
    pub(crate) fn new() -> windows::core::Result<Self> {
        let (hwnd, composed) = PanelWindow {
            class: ISLAND_CLASS,
            wndproc: Some(island_wndproc),
            title: w!(""),
            ex_style: WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            shadow: false,
            mark_fallback: true,
        }
        .create()?;
        let view = View::Clock(String::new());
        Ok(Self {
            hwnd,
            shown: false,
            clock: String::new(),
            track: None,
            art_color: None,
            audio_energy: 0.0,
            timer: None,
            swatch: None,
            privacy_dots: (false, false),
            rendered_privacy_dots: (false, false),
            level: None,
            alert: None,
            dismissed_alert: 0,
            fonts: 0,
            expanded: false,
            size: view.size(false, (false, false)),
            view,
            character: Character::new(),
            with_character: false,
            backdrop: 0,
            base: FrameBuffer::default(),
            spring: None,
            last_step: Instant::now(),
            placement: None,
            scheme: CaelestiaScheme::default(),
            frame: FrameBuffer::default(),
            content_scratch: FrameBuffer::default(),
            corner_scratch: FrameBuffer::default(),
            hits: Vec::new(),
            composed,
            pending_morph: None,
            pending_hop: false,
            pending_dip: false,
            layers: Default::default(),
        })
    }

    pub(crate) fn set_clock(&mut self, text: String) {
        self.clock = text;
    }

    pub(crate) fn set_track(&mut self, track: Option<Track>) {
        if track.is_none() {
            self.expanded = false;
            self.art_color = None;
            self.audio_energy = 0.0;
        } else if track.as_ref().and_then(|t| t.art.as_ref())
            != self.track.as_ref().and_then(|t| t.art.as_ref())
        {
            self.art_color = track
                .as_ref()
                .and_then(|t| t.art.as_ref())
                .and_then(dominant_art_color);
        }
        self.track = track;
    }

    pub(crate) fn set_audio_energy(&mut self, energy: f32) {
        self.audio_energy = energy.clamp(0.0, 1.0);
        if let Some(panel) = self.composed.as_mut() {
            let active = self.shown && self.track.as_ref().is_some_and(|t| t.playing);
            if active {
                let col = self.art_color.unwrap_or(self.scheme.accent);
                let intensity = 0.14 + self.audio_energy * 0.34;
                panel.set_ambient_glow(Some(col), intensity);
            } else {
                panel.set_ambient_glow(None, 0.0);
            }
        }
    }

    pub(crate) fn set_timer(&mut self, timer: Option<(String, u64, f32)>) {
        self.timer = timer;
    }

    pub(crate) fn set_swatch(&mut self, swatch: Option<([u8; 4], String, bool)>) {
        let should_hop = match (&self.swatch, &swatch) {
            (None, Some(_)) => true,
            (Some((_, _, was_live)), Some((_, _, is_live))) => *was_live && !*is_live,
            _ => false,
        };
        if should_hop {
            self.pending_hop = true;
        }
        self.swatch = swatch;
    }

    pub(crate) fn set_privacy_dots(&mut self, mic: bool, cam: bool) {
        self.privacy_dots = (mic, cam);
    }

    pub(crate) fn hop(&mut self) {
        self.pending_hop = true;
    }

    pub(crate) fn is_playing(&self) -> bool {
        self.shown && self.track.as_ref().is_some_and(|t| t.playing)
    }

    pub(crate) fn set_level(&mut self, level: Option<Level>) {
        if level.is_some() && level != self.level {
            self.pending_dip = true;
        }
        self.level = level;
    }

    /// The newest notification still on screen, or none.
    pub(crate) fn set_alert(&mut self, alert: Option<(u64, String, String)>) {
        let new_id = alert.as_ref().map(|(id, ..)| *id);
        let old_id = self.alert.as_ref().map(|(id, ..)| *id);
        if new_id.is_some() && new_id != old_id && new_id > Some(self.dismissed_alert) {
            self.pending_hop = true;
        }
        self.alert = alert;
    }

    /// What to show now: color swatch, notification, level change, opened
    /// player, active timer, playing track, else the clock.
    fn current_view(&self) -> View {
        if let Some((bgra, hex, live)) = &self.swatch {
            return View::Swatch {
                bgra: *bgra,
                hex: hex.clone(),
                live: *live,
            };
        }
        if let Some((id, title, body)) = &self.alert {
            if *id > self.dismissed_alert {
                return View::Alert {
                    title: title.clone(),
                    body: body.clone(),
                };
            }
        }
        if let Some(level) = self.level {
            return View::Level(level);
        }
        match &self.track {
            Some(track) if self.expanded => View::Player(track.clone()),
            _ if self.timer.is_some() => {
                let (label, remaining_secs, progress) = self.timer.as_ref().unwrap();
                View::Timer {
                    label: label.clone(),
                    remaining_secs: *remaining_secs,
                    progress: *progress,
                }
            }
            Some(track) if track.playing => View::Media(track.clone()),
            _ => View::Clock(self.clock.clone()),
        }
    }

    /// Shows the current view at `placement`, or hides the island while
    /// `hidden` (a fullscreen app, or the dashboard open under it). Returns
    /// whether it is animating.
    pub(crate) fn sync(
        &mut self,
        placement: Placement,
        scheme: CaelestiaScheme,
        hidden: bool,
    ) -> bool {
        if hidden {
            self.hide();
            return false;
        }
        let view = self.current_view();
        self.character
            .set_height((CHARACTER_DP as f32 * placement.scale).round() as u32);
        let with_character = self.character.frame().is_some();
        let moved = self.placement != Some(placement)
            || self.scheme != scheme
            || self.fonts != dwrite::look_id()
            || self.backdrop != backdrop::island_generation()
            || self.with_character != with_character
            || self.rendered_privacy_dots != self.privacy_dots;
        if view == self.view && !moved && self.shown {
            return self.is_animating();
        }
        let target = view.size(with_character, self.privacy_dots);
        if target
            != self
                .view
                .size(self.with_character, self.rendered_privacy_dots)
        {
            if self.composed.is_some() {
                self.pending_morph = self.shown.then_some(self.size);
                self.size = target;
                self.spring = None;
            } else {
                let expanding = target.0 * target.1 > self.size.0 * self.size.1;
                let params = if expanding {
                    termielle_core::spring_params(350, 0.18)
                } else {
                    termielle_core::spring_params(300, 0.0)
                };
                let (w, h, r) = self.size;
                self.spring = Some(Spring2D::new(
                    w,
                    h,
                    r as f32,
                    target.0,
                    target.1,
                    target.2 as f32,
                    params.stiffness,
                    params.damping,
                ));
                self.last_step = Instant::now();
            }
        }
        if !self.shown && self.spring.is_none() {
            // Nothing to grow from: appear at the right size.
            self.size = target;
        }
        self.view = view;
        self.with_character = with_character;
        self.placement = Some(placement);
        self.scheme = scheme;
        self.fonts = dwrite::look_id();
        self.backdrop = backdrop::island_generation();
        self.rendered_privacy_dots = self.privacy_dots;
        self.present();
        self.is_animating()
    }

    /// Whether the character needs its timer.
    pub(crate) fn character_moves(&self) -> bool {
        self.shown && has_character(&self.view) && self.character.is_available()
    }

    /// Moves the character to the frame due now. Returns whether it just
    /// became ready, which changes the island's size.
    pub(crate) fn step_character(&mut self, state: VisualState) -> bool {
        if !self.character.step(state) || !self.character_moves() {
            return false;
        }
        if self.with_character && self.spring.is_none() {
            let place = self.placement.map(|p| (p, self.character_dp(p)));
            if let (Some(panel), Some((placement, pos))) = (self.composed.as_mut(), place) {
                // Only the strip moves; the island itself is not drawn again.
                crate::runtime::log_draw_result(panel.set_flipbook(flipbook_spec(
                    &self.character,
                    &self.frame,
                    pos,
                )));
                play_pending_motion(
                    panel,
                    placement,
                    &mut self.pending_hop,
                    &mut self.pending_dip,
                );
            } else {
                self.frame.clone_from(&self.base);
                self.show_frame();
            }
        }
        !self.with_character
    }

    pub(crate) fn is_animating(&self) -> bool {
        self.shown
            && (self.spring.is_some()
                || self
                    .composed
                    .as_ref()
                    .is_some_and(ComposedPanel::needs_morph_settle))
    }

    /// One animation frame. Returns whether it keeps animating.
    pub(crate) fn step_anim(&mut self) -> bool {
        if self.spring.is_none()
            && let Some(panel) = self.composed.as_mut()
        {
            if panel.check_morph_settled() {
                self.show_frame();
                return false;
            }
            return panel.needs_morph_settle();
        }
        let Some(spring) = self.spring.as_mut() else {
            return false;
        };
        let now = Instant::now();
        let dt = now.duration_since(self.last_step).as_secs_f32().min(0.05);
        self.last_step = now;
        let (size, settled) = spring.step(dt);
        self.size = size;
        if settled {
            self.spring = None;
        }
        if self.shown {
            self.present();
        }
        !settled
    }

    /// Where the character stands in the frame, in dp.
    fn character_dp(&self, placement: Placement) -> (i32, i32) {
        let fillet = if placement.frame_dp.is_some() {
            FILLET_DP
        } else {
            0
        };
        let (tw, ..) = self.view.size(true, self.rendered_privacy_dots);
        let (w, h, _) = self.size;
        // It rides on the content's left, inside the rounded corner.
        let x = fillet as i32 + (w as i32 - tw as i32) / 2 + CHARACTER_X_DP;
        (x, (h as i32 - CHARACTER_DP as i32) / 2)
    }

    fn hide(&mut self) {
        self.spring = None;
        self.pending_morph = None;
        self.pending_hop = false;
        self.pending_dip = false;
        self.layers = Default::default();
        self.size = self
            .view
            .size(self.with_character, self.rendered_privacy_dots);
        self.frame = FrameBuffer::default();
        self.content_scratch = FrameBuffer::default();
        self.corner_scratch = FrameBuffer::default();
        self.base = FrameBuffer::default();
        self.hits.clear();
        if let Some(panel) = self.composed.as_mut() {
            panel.hide_static();
        }
        if self.shown {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.shown = false;
        }
    }

    /// Where the press squeeze shrinks to while attached to the frame: the top
    /// edge, so it never leaves the bar. `None` when floating.
    fn top_anchor(&self) -> Option<(f32, f32)> {
        self.placement?.frame_dp?;
        Some((self.frame.width as f32 * 0.5, 0.0))
    }

    pub(crate) fn handle_event(&mut self, ev: IslandEvent) -> IslandAction {
        match ev {
            IslandEvent::Press(x, y) => {
                let anchor = self.top_anchor().unwrap_or((x as f32, y as f32));
                if let Some(panel) = self.composed.as_mut() {
                    panel.set_pressed(true, Some(anchor));
                }
                IslandAction::None
            }
            IslandEvent::Leave => {
                let anchor = self.top_anchor();
                if let Some(panel) = self.composed.as_mut() {
                    panel.set_pressed(false, anchor);
                }
                if self.expanded {
                    self.expanded = false;
                    IslandAction::Redraw
                } else {
                    IslandAction::None
                }
            }
            IslandEvent::Click(x, y) => {
                let anchor = self.top_anchor();
                if let Some(panel) = self.composed.as_mut() {
                    panel.set_pressed(false, anchor);
                }
                match &self.view {
                    View::Alert { .. } => {
                        if let Some((id, ..)) = &self.alert {
                            self.dismissed_alert = *id;
                        }
                        self.pending_dip = true;
                        IslandAction::OpenSidebar
                    }
                    View::Player(track) => {
                        let hit = self.hits.iter().find(|(_, r)| {
                            x >= r.left && x < r.right && y >= r.top && y < r.bottom
                        });
                        use crate::tasks::transport::Command;
                        match hit.map(|(h, _)| *h) {
                            Some(Hit::Prev) => {
                                IslandAction::Media(Command::Previous, track.app.clone())
                            }
                            Some(Hit::Toggle) => {
                                IslandAction::Media(Command::Toggle, track.app.clone())
                            }
                            Some(Hit::Next) => {
                                IslandAction::Media(Command::Next, track.app.clone())
                            }
                            None => {
                                self.expanded = false;
                                IslandAction::Redraw
                            }
                        }
                    }
                    View::Media(_) => {
                        self.expanded = true;
                        IslandAction::Redraw
                    }
                    View::Clock(_) => IslandAction::OpenDashboard,
                    View::Level(_) | View::Timer { .. } | View::Swatch { .. } => IslandAction::None,
                }
            }
        }
    }

    /// Draws the shape at its current size and the content laid out for its
    /// final size, faded in as the shape gets there, then puts it on screen.
    fn present(&mut self) {
        let Some(placement) = self.placement else {
            return;
        };
        let scale = placement.scale;
        let (w, h, r) = self.size;
        let attached = placement.frame_dp.is_some();
        // Attached, the canvas also holds a concave corner on each side.
        let fillet = if attached { FILLET_DP } else { 0 };
        let canvas_w = w + 2 * fillet;
        let (w_px, h_px) = (
            (canvas_w as f32 * scale).round() as u32,
            (h as f32 * scale).round() as u32,
        );
        self.frame.resize_cleared(w_px.max(1), h_px.max(1), scale);
        // The frame's own colours, so the island reads as part of it.
        let bg = ui::tint(self.scheme, 236);
        let r = r.min(h / 2);
        if attached {
            // Square top flush with the frame band, rounded bottom.
            draw_rounded_rect(
                &mut self.frame,
                fillet as i32,
                -(r as i32),
                w,
                h + r,
                r,
                bg,
                ui::CLEAR,
            );
            let size = (fillet as f32 * scale).round() as u32;
            for (side, x) in [
                (Corner::TopRight, 0),
                (Corner::TopLeft, (fillet + w) as i32),
            ] {
                paint_concave_corner(&mut self.corner_scratch, size, size, scale, side, bg);
                blend_frame_over(&mut self.frame, &self.corner_scratch, x, 0, 255);
            }
        } else {
            draw_rounded_rect(&mut self.frame, 0, 0, w, h, r, bg, ui::CLEAR);
        }

        let dots = self.rendered_privacy_dots;
        let (tw, th, _) = self.view.size(self.with_character, dots);
        let fit = (w.min(tw) as f32 / w.max(tw).max(1) as f32)
            .min(h.min(th) as f32 / h.max(th).max(1) as f32);
        let alpha = (smoothstep(0.6, 0.95, fit) * 255.0).round() as u8;
        let room = if self.with_character && has_character(&self.view) {
            CHARACTER_ROOM_DP
        } else {
            0
        };
        self.content_scratch.resize_cleared(
            ((tw - room) as f32 * scale).round() as u32,
            (th as f32 * scale).round() as u32,
            scale,
        );
        self.hits.clear();
        let mut layers = self.composed.is_some().then(TextLayers::default);
        draw_view(
            &mut self.content_scratch,
            &self.view,
            (tw - room - dots_room(&self.view, dots), th),
            self.scheme,
            &mut self.hits,
            layers.as_mut(),
        );
        if has_character(&self.view) {
            draw_privacy_dots(&mut self.content_scratch, (tw - room, th), dots);
        }
        // Content is centred on the shape while it morphs.
        let (dx, dy) = (
            fillet as i32 + (w as i32 - tw as i32) / 2 + room as i32,
            (h as i32 - th as i32) / 2,
        );
        let mut layers = layers.unwrap_or_default();
        for text in &mut layers.texts {
            text.pos.0 += (dx as f32 * scale).round() as i32;
            text.pos.1 += (dy as f32 * scale).round() as i32;
        }
        self.layers = ((dx, dy), layers);
        blend_frame_over(&mut self.frame, &self.content_scratch, dx, dy, alpha);
        for (_, rect) in &mut self.hits {
            let (ox, oy) = (
                (dx as f32 * scale).round() as i32,
                (dy as f32 * scale).round() as i32,
            );
            rect.left += ox;
            rect.right += ox;
            rect.top += oy;
            rect.bottom += oy;
        }

        let origin = self.origin(placement);
        if self.composed.is_none() || attached {
            backdrop::under_island(&mut self.frame, origin, placement.monitor);
        }
        if self.composed.is_none() && self.spring.is_none() && room > 0 {
            self.base.clone_from(&self.frame);
        }
        self.show_frame();
    }

    fn origin(&self, placement: Placement) -> (i32, i32) {
        (
            placement.centre_x() - self.frame.width as i32 / 2,
            placement.top_y(),
        )
    }

    /// Puts the drawn frame on screen, with the character over it.
    fn show_frame(&mut self) {
        let Some(placement) = self.placement else {
            return;
        };
        let character_at = (self.with_character && has_character(&self.view))
            .then(|| self.character_dp(placement));
        let origin = self.origin(placement);
        if let Some(panel) = self.composed.as_mut() {
            let attached = placement.frame_dp.is_some();
            panel.set_shadow(!attached);
            let morph_from = self.pending_morph.take();
            let (_, h, r) = self.size;
            let radius_px = (r.min(h / 2) as f32) * placement.scale;
            if attached {
                let from = morph_from.map(|(ow, oh, or)| termielle_compose::ShapeSize {
                    w: (ow + 2 * FILLET_DP) as f32 * placement.scale,
                    h: oh as f32 * placement.scale,
                    r: or.min(oh / 2) as f32 * placement.scale,
                });
                crate::runtime::log_draw_result(panel.upload_attached(
                    self.hwnd,
                    &self.frame,
                    origin,
                    FILLET_DP as f32 * placement.scale,
                    radius_px,
                    from,
                ));
            } else {
                let animate_from = morph_from.map(|(ow, oh, or)| {
                    (
                        ow as f32 * placement.scale,
                        oh as f32 * placement.scale,
                        or.min(oh / 2) as f32 * placement.scale,
                    )
                });
                crate::runtime::log_draw_result(panel.upload_morphed_pill(
                    self.hwnd,
                    &self.frame,
                    (placement.centre_x(), placement.top_y()),
                    radius_px,
                    true,
                    animate_from,
                ));
            }
            crate::runtime::log_draw_result(panel.set_flipbook(
                character_at.and_then(|pos| flipbook_spec(&self.character, &self.frame, pos)),
            ));
            let ((dx, dy), layers) = &self.layers;
            let s = placement.scale;
            let marquee = layers.marquee.as_ref().map(|m| {
                let (sx, sy, sw, sh) = m.slot_dp;
                termielle_compose::MarqueeSpec {
                    slot: m.slot,
                    rect: (
                        (dx + sx) as f32 * s,
                        (dy + sy) as f32 * s,
                        sw as f32 * s,
                        sh as f32 * s,
                    ),
                    stride_px: m.stride_px,
                    strip: &m.strip,
                    soft_px: 8.0 * s,
                    content_key: m.content_key,
                }
            });
            crate::runtime::log_draw_result(panel.set_texts(&layers.texts, marquee));
            play_pending_motion(
                panel,
                placement,
                &mut self.pending_hop,
                &mut self.pending_dip,
            );
            self.shown = true;
            if self.track.as_ref().is_some_and(|t| t.playing) {
                let col = self.art_color.unwrap_or(self.scheme.accent);
                panel.set_ambient_glow(Some(col), 0.14 + self.audio_energy * 0.34);
            } else {
                panel.set_ambient_glow(None, 0.0);
            }
            return;
        }
        if let (Some((x, y)), Some(character)) = (character_at, self.character.frame()) {
            blend_frame_over(&mut self.frame, character, x, y, 255);
        }
        let _ = present_layered(self.hwnd, &self.frame, origin, 255);
        if !self.shown {
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            self.shown = true;
        }
    }
}

/// Plays a pending hop or dip once, from a redraw or a character tick.
/// Attached to the frame it plays neither: both pull the top off the bar.
fn play_pending_motion(
    panel: &mut ComposedPanel,
    placement: Placement,
    hop: &mut bool,
    dip: &mut bool,
) {
    let do_hop = std::mem::take(hop);
    let do_dip = std::mem::take(dip);
    if placement.frame_dp.is_some() {
        return;
    }
    if do_hop {
        panel.hop(4.5 * placement.scale);
    } else if do_dip {
        panel.dip(3.0 * placement.scale);
    }
}

/// The playing clip for the panel, placed with the rounding of
/// [`blend_frame_over`]. `None` while it loads.
fn flipbook_spec<'a>(
    character: &'a Character,
    frame: &FrameBuffer,
    (x, y): (i32, i32),
) -> Option<termielle_compose::FlipbookSpec<'a>> {
    Some(termielle_compose::FlipbookSpec {
        pos: (sx(frame, x), sx(frame, y)),
        frames: Box::new(character.frames()?.iter().map(|(f, _)| f)),
        key: character.key(),
        index: character.index(),
    })
}

/// Fast stride sample picking the highest-chroma vivid pixel from album art
/// to tint the Dynamic Island's ambient glow.
fn dominant_art_color(art: &ThumbBitmap) -> Option<[u8; 4]> {
    if art.width == 0 || art.height == 0 || art.pixels_pbgra.len() < 4 {
        return None;
    }
    let total = (art.width as usize).saturating_mul(art.height as usize);
    let step = (total / 128).max(1);
    let mut best: Option<(f32, [u8; 4])> = None;
    let mut idx = 0usize;
    while idx < total {
        let o = idx * 4;
        if o + 3 < art.pixels_pbgra.len() {
            let b = art.pixels_pbgra[o];
            let g = art.pixels_pbgra[o + 1];
            let r = art.pixels_pbgra[o + 2];
            let a = art.pixels_pbgra[o + 3];
            if a >= 180 {
                let max = r.max(g).max(b) as f32 / 255.0;
                let min = r.min(g).min(b) as f32 / 255.0;
                let chroma = max - min;
                let lum = (max + min) * 0.5;
                let score = chroma * (1.0 - (lum - 0.5).abs() * 1.4).max(0.1);
                if best.is_none_or(|(s, _)| score > s) {
                    best = Some((score, [b, g, r, 255]));
                }
            }
        }
        idx += step;
    }
    best.filter(|(s, _)| *s > 0.08).map(|(_, c)| c)
}

/// Builds a pre-rendered double-copy strip for a GPU scrolling marquee if
/// `text` overflows `slot.2` logical dp.
fn build_marquee_strip(
    slot: &'static str,
    text: &str,
    font_size: i32,
    bold: bool,
    color: [u8; 4],
    slot_dp: (i32, i32, u32, u32),
    scale: f32,
) -> Option<IslandMarquee> {
    use std::hash::{Hash, Hasher};
    let (_, _, slot_w, slot_h) = slot_dp;
    if slot_w <= 16 || slot_h == 0 || text.is_empty() {
        return None;
    }
    let text_w = crate::animation::text_metrics::width(text, font_size, bold, scale);
    if text_w <= slot_w {
        return None;
    }
    let soft_dp = 8u32;
    let stride_dp = text_w + 36;
    let strip_w_dp = stride_dp + slot_w;
    let strip_w_px = (strip_w_dp as f32 * scale).round().max(1.0) as u32;
    let strip_h_px = (slot_h as f32 * scale).round().max(1.0) as u32;
    let mut strip = FrameBuffer::default();
    strip.resize_cleared(strip_w_px, strip_h_px, scale);
    ui::text(
        &mut strip,
        text,
        (soft_dp as i32, 0, stride_dp, slot_h),
        font_size,
        bold,
        color,
    );
    ui::text(
        &mut strip,
        text,
        ((soft_dp + stride_dp) as i32, 0, stride_dp, slot_h),
        font_size,
        bold,
        color,
    );
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    color.hash(&mut hasher);
    font_size.hash(&mut hasher);
    bold.hash(&mut hasher);
    Some(IslandMarquee {
        slot,
        slot_dp,
        stride_px: stride_dp as f32 * scale,
        strip,
        content_key: hasher.finish(),
    })
}

/// Draws the microphone (orange) and camera (green) dots at the right of a
/// `size` box (dp).
fn draw_privacy_dots(frame: &mut FrameBuffer, size: (u32, u32), (mic, cam): (bool, bool)) {
    let mut x = size.0 as i32 - 12;
    let y = (size.1 as i32 - 6) / 2;
    for (on, color) in [(cam, [95, 210, 65, 255]), (mic, [20, 140, 255, 255])] {
        if on {
            draw_rounded_rect(frame, x, y, 6, 6, 3, color, ui::CLEAR);
            x -= DOT_ROOM_DP as i32;
        }
    }
}

/// Draws a song's text into `frame`, or onto `layers` so that it fades to the
/// next song's; there, one that `scrolls` moves when it does not fit.
fn draw_song_text(
    frame: &mut FrameBuffer,
    layers: Option<&mut TextLayers>,
    slot: &'static str,
    text: &str,
    rect: ui::Rect,
    (size, bold, ink, align): (i32, bool, [u8; 4], Align),
    scrolls: bool,
) {
    let Some(layers) = layers else {
        draw_label(frame, text, rect, size, bold, ink, align, Face::Text);
        return;
    };
    let scale = frame.scale;
    let marquee = scrolls
        .then(|| build_marquee_strip(slot, text, size, bold, ink, rect, scale))
        .flatten();
    if marquee.is_some() {
        layers.marquee = marquee;
    } else {
        let strip = ui::strip(slot, scale, text, rect, size, bold, ink, align);
        layers.texts.push(strip);
    }
}

/// Lays out `view` in a `size` box (dp), recording the player's buttons in
/// device pixels.
fn draw_view(
    frame: &mut FrameBuffer,
    view: &View,
    size: (u32, u32),
    scheme: CaelestiaScheme,
    hits: &mut Vec<(Hit, RECT)>,
    layers: Option<&mut TextLayers>,
) {
    let (w, h) = size;
    match view {
        View::Clock(text) => {
            ui::centred(frame, text, (0, 0, w, h), ui::TITLE, true, scheme.primary);
        }
        View::Timer {
            label,
            remaining_secs,
            progress,
        } => {
            let time_str = super::launcher::format_timer_secs(*remaining_secs);
            ui::centred(
                frame,
                "\u{E916}",
                (10, 0, 18, h),
                ui::ICON,
                false,
                scheme.accent,
            );
            ui::text(
                frame,
                label,
                (30, 0, w.saturating_sub(92), h),
                ui::CAPTION,
                false,
                scheme.secondary,
            );
            ui::right(
                frame,
                &time_str,
                (w as i32 - 64, 0, 52, h),
                ui::BODY,
                true,
                scheme.primary,
            );
            let bar_w = w.saturating_sub(24);
            draw_rounded_rect(
                frame,
                12,
                h as i32 - 4,
                bar_w,
                2,
                1,
                scheme.raised,
                ui::CLEAR,
            );
            let fill = (bar_w as f32 * progress.clamp(0.0, 1.0)).round() as u32;
            if fill > 0 {
                draw_rounded_rect(
                    frame,
                    12,
                    h as i32 - 4,
                    fill,
                    2,
                    1,
                    scheme.accent,
                    ui::CLEAR,
                );
            }
        }
        View::Swatch { bgra, hex, live } => {
            draw_rounded_rect(
                frame,
                10,
                (h as i32 - 18) / 2,
                18,
                18,
                9,
                *bgra,
                scheme.secondary,
            );
            ui::text(frame, hex, (36, 0, 74, h), ui::BODY, true, scheme.primary);
            ui::right(
                frame,
                if *live { "Click" } else { "Copied" },
                (w as i32 - 58, 0, 46, h),
                ui::CAPTION,
                false,
                scheme.accent,
            );
        }
        View::Media(track) => {
            if let Some(art) = &track.art {
                blit_rounded_pixels(
                    frame,
                    &art.pixels_pbgra,
                    art.width,
                    art.height,
                    7,
                    4,
                    h - 8,
                    h - 8,
                    6,
                );
            } else {
                ui::centred(
                    frame,
                    icon::MUSIC,
                    (10, 0, 18, h),
                    ui::ICON,
                    false,
                    scheme.accent,
                );
            }
            let line = if track.artist.is_empty() {
                track.title.clone()
            } else {
                format!("{} · {}", track.title, track.artist)
            };
            let x = 8 + h; // past the cover, which is as wide as it is high
            let slot = (x as i32, 0, w - x - 14, h);
            let style = (ui::BODY, false, scheme.primary, Align::Left);
            draw_song_text(frame, layers, "line", &line, slot, style, true);
        }
        View::Level(level) => {
            let color = if level.muted {
                scheme.secondary
            } else {
                scheme.accent
            };
            ui::centred(frame, level.glyph, (12, 0, 18, h), ui::ICON, false, color);
            let (track_x, track_w, track_h) = (38i32, w - 96, 6u32);
            let track_y = (h - track_h) as i32 / 2;
            draw_rounded_rect(
                frame,
                track_x,
                track_y,
                track_w,
                track_h,
                3,
                scheme.raised,
                [0; 4],
            );
            let fill = (track_w as f32 * f32::from(level.percent.min(100)) / 100.0).round() as u32;
            if fill > 0 && !level.muted {
                draw_rounded_rect(
                    frame,
                    track_x,
                    track_y,
                    fill.max(track_h),
                    track_h,
                    3,
                    scheme.accent,
                    [0; 4],
                );
            }
            let percent = if level.muted {
                "Muted".to_owned()
            } else {
                level.percent.min(100).to_string()
            };
            ui::right(
                frame,
                &percent,
                (w as i32 - 58, 0, 44, h),
                ui::CAPTION,
                true,
                scheme.primary,
            );
        }
        View::Alert { title, body } => {
            ui::text(
                frame,
                title,
                (18, 9, w - 36, 20),
                ui::BODY,
                true,
                scheme.primary,
            );
            ui::text(
                frame,
                body,
                (18, 30, w - 36, 18),
                ui::CAPTION,
                false,
                scheme.secondary,
            );
        }
        View::Player(track) => {
            // Cover on the left; title, artist and buttons beside it.
            let art_size = h - 24;
            match &track.art {
                Some(art) => blit_rounded_pixels(
                    frame,
                    &art.pixels_pbgra,
                    art.width,
                    art.height,
                    12,
                    12,
                    art_size,
                    art_size,
                    14,
                ),
                None => {
                    draw_rounded_rect(frame, 12, 12, art_size, art_size, 14, scheme.raised, [0; 4]);
                    ui::centred(
                        frame,
                        icon::MUSIC,
                        (12, 12, art_size, art_size),
                        ui::ICON_LARGE,
                        false,
                        scheme.accent,
                    );
                }
            }
            let text_x = 12 + art_size as i32 + 14;
            let text_w = w - text_x as u32 - 16;
            let title_slot = (text_x, 12, text_w, 22);
            let mut layers = layers;
            draw_song_text(
                frame,
                layers.as_deref_mut(),
                "title",
                &track.title,
                title_slot,
                (ui::TITLE, true, scheme.primary, Align::Centre),
                true,
            );
            draw_song_text(
                frame,
                layers,
                "artist",
                &track.artist,
                (text_x, 34, text_w, 18),
                (ui::CAPTION, false, scheme.secondary, Align::Centre),
                false,
            );
            let scale = frame.scale;
            let px = |v: i32| (v as f32 * scale).round() as i32;
            let rects = ui::transport(frame, (text_x, 58, text_w, 34), track.playing, None, scheme);
            for (hit, (x, y, w, h)) in [Hit::Prev, Hit::Toggle, Hit::Next].into_iter().zip(rects) {
                hits.push((
                    hit,
                    RECT {
                        left: px(x),
                        top: px(y),
                        right: px(x + w as i32),
                        bottom: px(y + h as i32),
                    },
                ));
            }
        }
    }
}

impl Drop for Island {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// The island's views with made-up content, for the design previews.
#[cfg(test)]
pub(super) fn sample_frames(
    scheme: CaelestiaScheme,
    scale: f32,
    art: ThumbBitmap,
) -> Vec<(&'static str, FrameBuffer)> {
    let track = Track {
        title: "Midnight City".to_owned(),
        artist: "M83".to_owned(),
        app: "Spotify.exe".to_owned(),
        playing: true,
        art: Some(art),
    };
    [
        ("clock", View::Clock("14:32".to_owned())),
        ("clock_mic", View::Clock("14:32".to_owned())),
        ("clock_mic_cam", View::Clock("14:32".to_owned())),
        ("media_mic", View::Media(track.clone())),
        ("media", View::Media(track.clone())),
        (
            "level",
            View::Level(Level {
                glyph: icon::VOLUME,
                percent: 62,
                muted: false,
            }),
        ),
        (
            "alert",
            View::Alert {
                title: "Build finished".to_owned(),
                body: "All 73 tests passed in 41 s".to_owned(),
            },
        ),
        ("player", View::Player(track)),
    ]
    .into_iter()
    .map(|(name, view)| {
        let dots = (name.contains("_mic"), name.contains("_cam"));
        let (w, h, r) = view.size(true, dots);
        let mut frame = FrameBuffer::default();
        frame.resize_cleared((w as f32 * scale) as u32, (h as f32 * scale) as u32, scale);
        draw_rounded_rect(
            &mut frame,
            0,
            0,
            w as _,
            h as _,
            r as _,
            scheme.bar_tint,
            ui::CLEAR,
        );
        let room = if has_character(&view) {
            CHARACTER_ROOM_DP
        } else {
            0
        };
        let mut content = FrameBuffer::default();
        content.resize_cleared(
            ((w - room) as f32 * scale) as u32,
            (h as f32 * scale) as u32,
            scale,
        );
        draw_view(
            &mut content,
            &view,
            (w - room - dots_room(&view, dots), h),
            scheme,
            &mut Vec::new(),
            None,
        );
        if has_character(&view) {
            draw_privacy_dots(&mut content, (w - room, h), dots);
        }
        blend_frame_over(&mut frame, &content, room as i32, 0, 255);
        if room > 0 {
            let character =
                super::character::sample("standby.gif", (CHARACTER_DP as f32 * scale) as u32);
            blend_frame_over(
                &mut frame,
                &character,
                CHARACTER_X_DP,
                (h as i32 - CHARACTER_DP as i32) / 2,
                255,
            );
        }
        (name, frame)
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(playing: bool) -> Track {
        Track {
            title: "Song".into(),
            artist: "Band".into(),
            app: "Player.exe".into(),
            playing,
            art: None,
        }
    }

    /// The island's choices without a window.
    fn island() -> Island {
        let view = View::Clock("09:41".into());
        Island {
            hwnd: HWND::default(),
            shown: false,
            clock: "09:41".into(),
            track: None,
            art_color: None,
            audio_energy: 0.0,
            timer: None,
            swatch: None,
            privacy_dots: (false, false),
            rendered_privacy_dots: (false, false),
            level: None,
            alert: None,
            dismissed_alert: 0,
            fonts: 0,
            expanded: false,
            size: view.size(false, (false, false)),
            view,
            character: Character::new(),
            with_character: false,
            backdrop: 0,
            base: FrameBuffer::default(),
            spring: None,
            last_step: Instant::now(),
            placement: None,
            scheme: CaelestiaScheme::default(),
            frame: FrameBuffer::default(),
            content_scratch: FrameBuffer::default(),
            corner_scratch: FrameBuffer::default(),
            hits: Vec::new(),
            composed: None,
            pending_morph: None,
            pending_hop: false,
            pending_dip: false,
            layers: Default::default(),
        }
    }

    #[test]
    fn springs_settle_so_the_frame_timer_stops() {
        let sizes = [
            View::Clock(String::new()),
            View::Media(track(true)),
            View::Alert {
                title: String::new(),
                body: String::new(),
            },
            View::Player(track(true)),
        ];
        for from in &sizes {
            for to in &sizes {
                let (a, b) = (
                    from.size(true, (true, false)),
                    to.size(true, (false, false)),
                );
                for params in [
                    termielle_core::spring_params(350, 0.18),
                    termielle_core::spring_params(300, 0.0),
                ] {
                    let mut s = Spring2D::new(
                        a.0,
                        a.1,
                        a.2 as f32,
                        b.0,
                        b.1,
                        b.2 as f32,
                        params.stiffness,
                        params.damping,
                    );
                    let steps = (1..=600).find(|_| s.step(1.0 / 60.0).1);
                    assert!(
                        steps.is_some_and(|n| n < 120),
                        "{a:?} -> {b:?} took {steps:?} frames"
                    );
                }
            }
        }
    }

    #[test]
    fn the_microphone_dot_keeps_clear_of_the_clock() {
        let view = View::Clock("00:00".into());
        for (dots, count) in [((true, false), 1), ((true, true), 2)] {
            let (w, h, _) = view.size(true, dots);
            let w = w - CHARACTER_ROOM_DP;
            let mut frame = FrameBuffer::default();
            frame.resize_cleared(w, h, 1.0);
            draw_view(
                &mut frame,
                &view,
                (w - dots_room(&view, dots), h),
                CaelestiaScheme::default(),
                &mut Vec::new(),
                None,
            );
            let first_dot = w - 12 - (count - 1) * DOT_ROOM_DP;
            let row = |y| (y * w * 4) as usize..((y + 1) * w * 4) as usize;
            let text_end = (0..h)
                .filter_map(|y| frame.pixels_pbgra[row(y)].iter().rposition(|p| *p != 0))
                .max()
                .expect("the clock is drawn") as u32
                / 4;
            assert!(first_dot >= text_end + 6, "{text_end} next to {first_dot}");
        }
    }

    #[test]
    fn shows_the_level_that_changed() {
        let v = |level| {
            Some(VolumeSnapshot {
                level,
                muted: false,
            })
        };
        let before = (v(40), v(70), Some(50));
        assert_eq!(
            changed_level(before, (v(45), v(70), Some(50)))
                .unwrap()
                .glyph,
            icon::VOLUME
        );
        assert_eq!(
            changed_level(before, (v(40), v(20), Some(50)))
                .unwrap()
                .percent,
            20
        );
        assert_eq!(
            changed_level(before, (v(40), v(70), Some(80)))
                .unwrap()
                .glyph,
            icon::BRIGHTNESS
        );
        assert_eq!(
            changed_level(before, before).unwrap().glyph,
            icon::VOLUME,
            "a hover on the edge shows the volume"
        );
        assert_eq!(changed_level(before, (None, None, None)), None);
    }

    #[test]
    fn shows_by_priority_alert_level_player_track_clock() {
        let mut i = island();
        assert_eq!(i.current_view(), View::Clock("09:41".into()));
        i.set_track(Some(track(false)));
        assert_eq!(
            i.current_view(),
            View::Clock("09:41".into()),
            "a paused track rests as the clock"
        );
        i.set_track(Some(track(true)));
        assert_eq!(i.current_view(), View::Media(track(true)));
        i.expanded = true;
        assert_eq!(i.current_view(), View::Player(track(true)));
        let level = Level {
            glyph: icon::VOLUME,
            percent: 40,
            muted: false,
        };
        i.set_level(Some(level));
        assert_eq!(i.current_view(), View::Level(level));
        i.set_alert(Some((3, "Mail".into(), "Hi".into())));
        assert!(matches!(i.current_view(), View::Alert { .. }));
    }

    #[test]
    fn timer_and_swatch_respect_priority_order() {
        let mut i = island();
        i.set_track(Some(track(true)));
        i.set_timer(Some(("Focus".into(), 120, 0.5)));
        assert!(matches!(i.current_view(), View::Timer { .. }));
        i.set_alert(Some((1, "Alert".into(), "Body".into())));
        assert!(matches!(i.current_view(), View::Alert { .. }));
        i.set_swatch(Some(([0x10, 0x20, 0xF0, 255], "#F02010".into(), true)));
        assert!(matches!(i.current_view(), View::Swatch { .. }));
    }

    #[test]
    fn clicks_open_the_player_dismiss_alerts_and_open_panels() {
        let mut i = island();
        i.view = i.current_view();
        assert_eq!(
            i.handle_event(IslandEvent::Click(5, 5)),
            IslandAction::OpenDashboard
        );

        i.set_track(Some(track(true)));
        i.view = i.current_view();
        assert_eq!(
            i.handle_event(IslandEvent::Click(5, 5)),
            IslandAction::Redraw
        );
        assert!(i.expanded, "clicking the track opens the player");
        assert_eq!(i.handle_event(IslandEvent::Leave), IslandAction::Redraw);
        assert!(!i.expanded, "leaving closes it");

        i.set_alert(Some((7, "Mail".into(), "Hi".into())));
        i.view = i.current_view();
        assert_eq!(
            i.handle_event(IslandEvent::Click(5, 5)),
            IslandAction::OpenSidebar
        );
        assert_eq!(
            i.current_view(),
            View::Media(track(true)),
            "the clicked notification steps back"
        );
    }

    #[test]
    fn player_buttons_send_media_commands() {
        let mut i = island();
        i.set_track(Some(track(true)));
        i.expanded = true;
        i.view = i.current_view();
        let mut frame = FrameBuffer::default();
        let (w, h, _) = i.view.size(false, (false, false));
        frame.resize_cleared(w, h, 1.0);
        draw_view(
            &mut frame,
            &i.view,
            (w, h),
            CaelestiaScheme::default(),
            &mut i.hits,
            None,
        );
        let toggle = i
            .hits
            .iter()
            .find(|(hit, _)| *hit == Hit::Toggle)
            .unwrap()
            .1;
        let action = i.handle_event(IslandEvent::Click(toggle.left + 2, toggle.top + 2));
        assert_eq!(
            action,
            IslandAction::Media(
                crate::tasks::transport::Command::Toggle,
                "Player.exe".into()
            )
        );
    }
}
