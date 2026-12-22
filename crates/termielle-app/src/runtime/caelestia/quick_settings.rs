//! Caelestia bottom-left Quick Settings popout (`TermielleCaelestiaQuickSettings`).
//!
//! Anchored beside the bottom status cluster of the left vertical bar:
//! - Interactive Master Audio Volume slider (0..=100%) + Mute toggle
//! - Quick toggle grid: Wi-Fi and Bluetooth radios, microphone, Do Not Disturb,
//!   wallpaper palette sync, keep awake and screenshot
//! - Quick launch pills for Windows Sound & Display settings

use std::cell::RefCell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use windows::Devices::Radios::RadioKind;

use crate::bar::shell::{self, ShellAction};
use crate::bar::{connectivity, volume};
use crate::theme::wallpaper::CaelestiaScheme;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, IDC_HAND, LoadCursorW, MA_NOACTIVATE, PostThreadMessageW, SetCursor, WM_APP,
    WM_KEYDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_SETCURSOR,
};
use windows::core::{PCWSTR, w};

use super::drawer::Drawer;
use super::notifications;
use super::ui::{self, icon};

const QS_CLASS: PCWSTR = w!("TermielleCaelestiaQuickSettings");
const WM_MOUSELEAVE: u32 = 0x02A3;
pub(crate) const MSG_QS_INPUT: u32 = WM_APP + 47;

const QS_W_DP: u32 = 304;
const QS_H_DP: u32 = 376;

/// Wi-Fi and Bluetooth: on, off, or `None` without that radio. Read off the
/// shell thread, since the radio stack can take a moment.
static RADIOS: Mutex<(Option<bool>, Option<bool>)> = Mutex::new((None, None));
/// Bumped after each read; 0 means not read yet.
static RADIO_REV: AtomicU64 = AtomicU64::new(0);

/// Reads both radios on a worker thread, first flipping `toggle` if given,
/// then asks the panel to redraw.
fn refresh_radios(toggle: Option<RadioKind>) {
    let tid = QS_TID.with(|cell| *cell.borrow());
    std::thread::spawn(move || {
        // One Windows Runtime apartment for every call: closing the last one
        // between radio calls leaves a cached factory dangling (a crash).
        let _apartment =
            crate::apartment::Apartment::new(windows::Win32::System::WinRT::RO_INIT_SINGLETHREADED);
        if let Some(kind) = toggle {
            let _ = connectivity::toggle_radio(kind);
        }
        let states = (
            connectivity::radio_on(RadioKind::WiFi),
            connectivity::radio_on(RadioKind::Bluetooth),
        );
        if let Ok(mut radios) = RADIOS.lock() {
            *radios = states;
        }
        RADIO_REV.fetch_add(1, Ordering::Relaxed);
        unsafe {
            let _ = PostThreadMessageW(tid, MSG_QS_INPUT, WPARAM(0), LPARAM(0));
        }
    });
}

/// A radio tile's subtitle.
fn radio_label(state: Option<bool>) -> &'static str {
    match (RADIO_REV.load(Ordering::Relaxed), state) {
        (0, _) => "…",
        (_, Some(true)) => "On",
        (_, Some(false)) => "Off",
        (_, None) => "Unavailable",
    }
}
const QS_SLIDE_DP: f32 = 18.0;

#[derive(Clone, Copy, Debug)]
pub(crate) enum QuickSettingsEvent {
    Hover(i32, i32),
    Leave,
    Click(i32, i32),
    Dismiss,
}

static KEEP_AWAKE: AtomicBool = AtomicBool::new(false);

fn keep_awake() -> bool {
    KEEP_AWAKE.load(Ordering::Relaxed)
}

/// Caelestia's idle inhibitor: keeps the screen on and the PC awake while
/// set. Called on the shell thread, which lives as long as the shell, so
/// the request lasts until it is turned off or the shell exits.
fn set_keep_awake(on: bool) {
    let flags = if on {
        ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    if unsafe { SetThreadExecutionState(flags) }.0 != 0 {
        KEEP_AWAKE.store(on, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum QsTarget {
    MuteToggle,
    VolumeSlider,
    Network,
    Bluetooth,
    Mic,
    DoNotDisturb,
    WallpaperSync,
    KeepAwake,
    GameMode,
    Screenshot,
    Record,
    SoundSettings,
    DisplaySettings,
    Close,
}

#[derive(Clone, Copy, Debug)]
struct QsHit {
    target: QsTarget,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}

impl QsHit {
    fn new(target: QsTarget, (x, y, w, h): ui::Rect) -> Self {
        Self { target, x, y, w, h }
    }
}

impl QsHit {
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && py >= self.y && px < self.x + self.w as i32 && py < self.y + self.h as i32
    }
}

thread_local! {
    static QS_TID: RefCell<u32> = const { RefCell::new(0) };
    static QS_EVENTS: RefCell<Vec<QuickSettingsEvent>> = const { RefCell::new(Vec::new()) };
    static QS_TRACKING: RefCell<bool> = const { RefCell::new(false) };
}

pub(crate) fn set_qs_thread_id(tid: u32) {
    QS_TID.with(|c| *c.borrow_mut() = tid);
}

pub(crate) fn drain_qs_events() -> Vec<QuickSettingsEvent> {
    QS_EVENTS.with(|c| std::mem::take(&mut *c.borrow_mut()))
}

fn push_qs_event(ev: QuickSettingsEvent) {
    QS_EVENTS.with(|c| c.borrow_mut().push(ev));
    QS_TID.with(|c| {
        let tid = *c.borrow();
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, MSG_QS_INPUT, WPARAM(0), LPARAM(0));
            }
        }
    });
}

#[inline]
fn signed_lo(v: usize) -> i32 {
    (v as u16) as i16 as i32
}

#[inline]
fn signed_hi(v: usize) -> i32 {
    ((v >> 16) as u16) as i16 as i32
}

unsafe extern "system" fn qs_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR => {
            if let Ok(cursor) = unsafe { LoadCursorW(None, IDC_HAND) } {
                unsafe {
                    SetCursor(Some(cursor));
                }
            }
            LRESULT(1)
        }
        WM_KEYDOWN if wparam.0 as u16 == VK_ESCAPE.0 => {
            push_qs_event(QuickSettingsEvent::Dismiss);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            QS_TRACKING.with(|cell| {
                if !*cell.borrow() {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    if unsafe { TrackMouseEvent(&raw mut tme) }.is_ok() {
                        *cell.borrow_mut() = true;
                    }
                }
            });
            push_qs_event(QuickSettingsEvent::Hover(
                signed_lo(lparam.0 as usize),
                signed_hi(lparam.0 as usize),
            ));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            QS_TRACKING.with(|cell| *cell.borrow_mut() = false);
            push_qs_event(QuickSettingsEvent::Leave);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            push_qs_event(QuickSettingsEvent::Click(
                signed_lo(lparam.0 as usize),
                signed_hi(lparam.0 as usize),
            ));
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

pub(crate) struct QuickSettingsDrawer {
    pub(super) win: Drawer,
    hits: Vec<QsHit>,
    /// Whether switching game mode shows a toast (`gameModeChanged`).
    pub(crate) game_mode_toast: bool,
    hovered: Option<QsTarget>,
    slider_rect: (i32, u32),
    /// The microphone's mute state, read when the panel opens.
    mic_muted: Option<bool>,
    /// The radio read the panel last showed.
    radio_rev: u64,
}

impl QuickSettingsDrawer {
    pub(crate) fn new() -> windows::core::Result<Self> {
        Ok(Self {
            win: Drawer::new(QS_CLASS, Some(qs_wndproc), (-QS_SLIDE_DP, 0.0))?,
            hits: Vec::new(),
            game_mode_toast: true,
            hovered: None,
            slider_rect: (56, 180),
            mic_muted: None,
            radio_rev: 0,
        })
    }

    pub(crate) fn is_open(&self) -> bool {
        self.win.anim.is_open_intent()
    }

    pub(crate) fn is_animating(&self) -> bool {
        self.win.anim.is_animating()
    }

    pub(crate) fn toggle(&mut self) -> bool {
        if self.win.anim.is_open_intent() {
            self.win.anim.close();
            self.hovered = None;
            false
        } else {
            self.win.anim.open();
            self.mic_muted = volume::mic_muted();
            refresh_radios(None);
            true
        }
    }

    /// True once after a new radio read arrives, so the panel redraws.
    pub(crate) fn radios_changed(&mut self) -> bool {
        let rev = RADIO_REV.load(Ordering::Relaxed);
        let changed = rev != self.radio_rev;
        self.radio_rev = rev;
        changed && self.win.anim.is_open_intent()
    }

    pub(crate) fn hide(&mut self) {
        self.win.hide();
        self.hovered = None;
    }

    pub(crate) fn step_anim(&mut self) -> bool {
        self.win.step()
    }

    pub(crate) fn handle_event(&mut self, ev: QuickSettingsEvent) -> bool {
        let scale = self.win.scale.max(0.5);
        match ev {
            QuickSettingsEvent::Dismiss => {
                self.win.anim.close();
                self.hovered = None;
                true
            }
            QuickSettingsEvent::Leave => self.hovered.take().is_some(),
            QuickSettingsEvent::Hover(dx, dy) => {
                let lx = (dx as f32 / scale).round() as i32;
                let ly = (dy as f32 / scale).round() as i32;
                let next = self
                    .hits
                    .iter()
                    .find(|h| h.contains(lx, ly))
                    .map(|h| h.target);
                if next != self.hovered {
                    self.hovered = next;
                    return true;
                }
                false
            }
            QuickSettingsEvent::Click(dx, dy) => {
                let lx = (dx as f32 / scale).round() as i32;
                let ly = (dy as f32 / scale).round() as i32;
                let target = self
                    .hits
                    .iter()
                    .find(|h| h.contains(lx, ly))
                    .map(|h| h.target);
                match target {
                    Some(QsTarget::Close) => {
                        self.win.anim.close();
                        self.hovered = None;
                        true
                    }
                    Some(QsTarget::MuteToggle) => {
                        let _ = volume::toggle_mute();
                        true
                    }
                    Some(QsTarget::VolumeSlider) => {
                        let (sx, sw) = self.slider_rect;
                        let ratio = ((lx - sx) as f32 / sw.max(1) as f32).clamp(0.0, 1.0);
                        let level = (ratio * 100.0).round() as u8;
                        let _ = volume::set_volume(level);
                        true
                    }
                    Some(QsTarget::Network) => {
                        refresh_radios(Some(RadioKind::WiFi));
                        false
                    }
                    Some(QsTarget::Bluetooth) => {
                        refresh_radios(Some(RadioKind::Bluetooth));
                        false
                    }
                    Some(QsTarget::Mic) => {
                        let _ = volume::toggle_mic_mute();
                        self.mic_muted = volume::mic_muted();
                        true
                    }
                    Some(QsTarget::DoNotDisturb) => {
                        let next = !notifications::is_dnd();
                        notifications::set_dnd(next);
                        if !next {
                            notifications::push_notification(
                                "Do Not Disturb Off",
                                "Notifications resumed",
                            );
                        }
                        true
                    }
                    Some(QsTarget::WallpaperSync) => {
                        super::theming::spawn_sync_wallpaper();
                        true
                    }
                    Some(QsTarget::KeepAwake) => {
                        set_keep_awake(!keep_awake());
                        true
                    }
                    Some(QsTarget::GameMode) => {
                        super::set_game_mode(!super::game_mode(), self.game_mode_toast);
                        true
                    }
                    Some(QsTarget::Screenshot) => {
                        let _ = std::process::Command::new("explorer.exe")
                            .arg("ms-screenclip:")
                            .spawn();
                        self.win.anim.close();
                        true
                    }
                    Some(QsTarget::Record) => {
                        use std::os::windows::process::CommandExt;
                        // Explorer opens this link only when it arrives in quotes.
                        let _ = std::process::Command::new("explorer.exe")
                            .raw_arg("\"ms-screenclip://capture/video?user-agent=Termielle\"")
                            .spawn();
                        self.win.anim.close();
                        true
                    }
                    Some(QsTarget::SoundSettings) => {
                        shell::activate(ShellAction::Sound);
                        self.win.anim.close();
                        true
                    }
                    Some(QsTarget::DisplaySettings) => {
                        shell::activate(ShellAction::Display);
                        self.win.anim.close();
                        true
                    }
                    None => false,
                }
            }
        }
    }

    pub(crate) fn render(
        &mut self,
        monitor: RECT,
        scale: f32,
        left_inset_dp: u32,
        bottom_offset_dp: u32,
        scheme: CaelestiaScheme,
        vol: Option<volume::VolumeSnapshot>,
    ) {
        if !self.win.anim.is_active() {
            return;
        }
        let _w_px = (QS_W_DP as f32 * scale).round() as u32;
        let h_px = (QS_H_DP as f32 * scale).round() as u32;
        self.win.begin(QS_W_DP, QS_H_DP, scale);
        self.hits.clear();

        let f = &mut self.win.frame;
        ui::panel(f, QS_W_DP, QS_H_DP, scheme);
        let inner_w = QS_W_DP - 28;
        ui::text(
            f,
            "Quick settings",
            (18, 10, 180, 28),
            ui::TITLE,
            true,
            scheme.primary,
        );
        let close = (QS_W_DP as i32 - 40, 11, 26, 26);
        ui::icon_button(
            f,
            icon::CLOSE,
            close,
            ui::ICON_TINY,
            self.hovered == Some(QsTarget::Close),
            scheme,
        );
        self.hits.push(QsHit::new(QsTarget::Close, close));

        // Volume.
        let vol = vol.unwrap_or(volume::VolumeSnapshot {
            level: 0,
            muted: true,
        });
        let vol_y = 44i32;
        ui::card(f, (14, vol_y, inner_w, 46), scheme);
        let silent = vol.muted || vol.level == 0;
        let mute = (22, vol_y + 8, 30, 30);
        let hovered = self.hovered == Some(QsTarget::MuteToggle);
        ui::icon_button(
            f,
            if silent { icon::MUTED } else { icon::VOLUME },
            mute,
            ui::ICON_ROW,
            hovered,
            scheme,
        );
        self.hits.push(QsHit::new(QsTarget::MuteToggle, mute));
        let (slider_x, slider_w) = (60i32, QS_W_DP - 122);
        self.slider_rect = (slider_x, slider_w);
        let level = if vol.muted { 0 } else { vol.level.min(100) };
        ui::meter(
            f,
            (slider_x, vol_y + 18, slider_w, 10),
            f32::from(level) / 100.0,
            scheme.accent,
            scheme,
        );
        self.hits.push(QsHit::new(
            QsTarget::VolumeSlider,
            (slider_x, vol_y + 6, slider_w, 34),
        ));
        ui::right(
            f,
            &format!("{}%", vol.level.min(100)),
            (QS_W_DP as i32 - 66, vol_y + 13, 40, 20),
            ui::BODY,
            true,
            scheme.primary,
        );

        // Toggles.
        let dnd = notifications::is_dnd();
        let on_off = |on| if on { "On" } else { "Off" };
        let (wifi, bluetooth) = RADIOS.lock().map(|r| *r).unwrap_or_default();
        let mic = match self.mic_muted {
            Some(true) => "Muted",
            Some(false) => "On",
            None => "Unavailable",
        };
        let (awake, game) = (keep_awake(), super::game_mode());
        let tiles = [
            (
                QsTarget::Network,
                icon::WIFI,
                "Wi-Fi",
                radio_label(wifi),
                wifi == Some(true),
            ),
            (
                QsTarget::Bluetooth,
                icon::BLUETOOTH,
                "Bluetooth",
                radio_label(bluetooth),
                bluetooth == Some(true),
            ),
            (
                QsTarget::Mic,
                icon::MIC,
                "Microphone",
                mic,
                self.mic_muted == Some(false),
            ),
            (
                QsTarget::DoNotDisturb,
                icon::MOON,
                "Do not disturb",
                on_off(dnd),
                dnd,
            ),
            (
                QsTarget::KeepAwake,
                icon::COFFEE,
                "Keep awake",
                on_off(awake),
                awake,
            ),
            (
                QsTarget::GameMode,
                icon::GAME,
                "Game mode",
                on_off(game),
                game,
            ),
            (
                QsTarget::Screenshot,
                icon::CAMERA,
                "Screenshot",
                "Select an area",
                false,
            ),
            (
                QsTarget::Record,
                icon::VIDEO,
                "Record",
                "Screen video",
                false,
            ),
        ];
        let tile_w = (inner_w - 8) / 2;
        for (idx, (target, glyph, title, sub, on)) in tiles.into_iter().enumerate() {
            let tx = 14 + (idx % 2) as i32 * (tile_w as i32 + 8);
            let ty = 98 + (idx / 2) as i32 * 56;
            let rect = (tx, ty, tile_w, 48);
            let (bg, ink) = ui::state(on, self.hovered == Some(target), scheme);
            let (glyph_ink, sub_ink) = if on {
                (ink, ink)
            } else {
                (scheme.accent, scheme.secondary)
            };
            ui::fill(f, rect, ui::CARD_RADIUS, bg);
            ui::centred(
                f,
                glyph,
                (tx + 8, ty, 28, 48),
                ui::ICON_ROW,
                false,
                glyph_ink,
            );
            ui::text(
                f,
                title,
                (tx + 42, ty + 7, tile_w - 46, 18),
                ui::BODY,
                true,
                ink,
            );
            ui::text(
                f,
                sub,
                (tx + 42, ty + 24, tile_w - 46, 16),
                ui::CAPTION,
                false,
                sub_ink,
            );
            self.hits.push(QsHit::new(target, rect));
        }

        let links = [
            (QsTarget::SoundSettings, "Sound"),
            (QsTarget::DisplaySettings, "Display"),
            (QsTarget::WallpaperSync, "Recolour"),
        ];
        for (i, (target, label)) in links.into_iter().enumerate() {
            let (x, w) = ui::column(14, inner_w, i, 3, 8);
            let rect = (x, QS_H_DP as i32 - 46, w, 32);
            ui::button(f, label, rect, false, self.hovered == Some(target), scheme);
            self.hits.push(QsHit::new(target, rect));
        }

        let left_px = (left_inset_dp as f32 * scale).round() as i32;
        let bot_px = (bottom_offset_dp as f32 * scale).round() as i32;
        let gap_px = (8.0 * scale).round() as i32;
        let origin_x = monitor.left + left_px + gap_px;
        let origin_y = monitor.bottom - bot_px - gap_px - h_px as i32;
        self.win.present((origin_x, origin_y));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_awake_turns_on_and_off() {
        set_keep_awake(true);
        assert!(keep_awake());
        set_keep_awake(false);
        assert!(!keep_awake());
    }
}
