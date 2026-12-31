//! Bar pop-outs (`TermielleCaelestiaPopout`), after Caelestia's bar popouts:
//! hovering a status item in the bar shows a small card beside it with sound,
//! network or battery details and a few actions. One window serves all kinds.
//!
//! Network and Bluetooth state are read on a short-lived thread only when the
//! network card opens, so nothing polls them in the background.

use std::sync::{Arc, Mutex};

use crate::animation::notch::{draw_progress_bar, draw_rounded_rect};
use crate::bar::connectivity::{self, BluetoothState, ConnectivitySnapshot};
use crate::bar::shell::{self, ShellAction};
use crate::bar::volume::{self, AudioDevice, AudioSession, VolumeSnapshot};
use crate::theme::wallpaper::CaelestiaScheme;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, IDC_HAND, LoadCursorW, MA_NOACTIVATE, PostThreadMessageW, SetCursor, WM_APP,
    WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCHITTEST, WM_SETCURSOR,
};
use windows::core::{PCWSTR, w};

use super::drawer::Drawer;
use super::input::InputQueue;
use super::services::SystemStats;
use super::space;
use super::ui;
use super::wifi::WifiNetwork;

const POPOUT_CLASS: PCWSTR = w!("TermielleCaelestiaPopout");
const WM_MOUSELEAVE: u32 = 0x02A3;
pub(crate) const MSG_POPOUT_INPUT: u32 = WM_APP + 54;
/// Posted by the network reader thread when its result is ready.
pub(crate) const MSG_POPOUT_DATA: u32 = WM_APP + 55;

const W_DP: u32 = 240;
const SOUND_W_DP: u32 = 280;
const ROW_H: i32 = 20;
const BUTTON_H: u32 = 30;
const SLIDE_DP: f32 = 12.0;

/// Which card the pop-out shows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PopoutKind {
    Sound,
    Network,
    Battery,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum PopoutEvent {
    Hover(i32, i32),
    Leave,
    Click(i32, i32),
}

thread_local! {
    static INPUT: InputQueue<PopoutEvent> = const { InputQueue::new(MSG_POPOUT_INPUT) };
}

pub(crate) fn drain_popout_events() -> Vec<PopoutEvent> {
    INPUT.with(InputQueue::drain)
}

fn push_event(ev: PopoutEvent) {
    INPUT.with(|q| q.push(ev));
}

unsafe extern "system" fn popout_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => {
            if let Some(hit) = super::compose::hit_test_shadow(hwnd, lparam) {
                return hit;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR => {
            if let Ok(cursor) = unsafe { LoadCursorW(None, IDC_HAND) } {
                unsafe {
                    SetCursor(Some(cursor));
                }
            }
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            INPUT.with(|q| q.track_leave(hwnd));
            let (x, y) = super::compose::content_xy(hwnd, lparam);
            push_event(PopoutEvent::Hover(x, y));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            INPUT.with(|q| q.left(PopoutEvent::Leave));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = super::compose::content_xy(hwnd, lparam);
            push_event(PopoutEvent::Click(x, y));
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    Mute,
    MasterVolumeBar,
    AudioDevice(usize),
    SessionMute(usize),
    SessionVolume(usize),
    ToggleBluetooth,
    Settings(PopoutKind),
    /// Join the network at this index of the Wi-Fi list.
    Wifi(usize),
}

#[derive(Clone, Copy, Debug)]
struct Hit {
    action: Action,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

/// What the network card shows; read off the shell thread.
#[derive(Clone, Debug)]
struct NetworkInfo {
    state: ConnectivitySnapshot,
    name: Option<String>,
    wifi: Vec<WifiNetwork>,
}

/// Output devices and per-app audio sessions; read off the shell thread.
#[derive(Clone, Debug)]
struct AudioInfo {
    devices: Vec<AudioDevice>,
    sessions: Vec<AudioSession>,
}

/// One card, ready to paint.
struct Card {
    title: &'static str,
    rows: Vec<(&'static str, String)>,
    /// A 0..=100 meter under the rows.
    meter: Option<u8>,
    /// Selectable list rows: label, detail on the right, highlighted, action.
    list: Vec<(String, String, bool, Action)>,
    buttons: Vec<(Action, &'static str)>,
}

/// Wi-Fi networks the network card lists.
const WIFI_ROWS: usize = 5;
const DEVICE_ROWS: usize = 4;
const SESSION_ROWS: usize = 5;
const LIST_ROW_H: i32 = 24;
const SESSION_ROW_H: i32 = 36;

pub(crate) struct Popout {
    pub(super) win: Drawer,
    kind: PopoutKind,
    /// Bar item centre the card lines up with, in device pixels.
    anchor_y: i32,
    hits: Vec<Hit>,
    hovered: Option<Action>,
    pointer_inside: bool,
    /// True once when switching cards (Sound / Network / Battery) while open.
    card_switched: bool,
    last_accent: [u8; 4],
    network: Arc<Mutex<Option<NetworkInfo>>>,
    audio: Arc<Mutex<Option<AudioInfo>>>,
}

impl Popout {
    pub(crate) fn new() -> windows::core::Result<Self> {
        Ok(Self {
            win: Drawer::new(POPOUT_CLASS, Some(popout_wndproc), (-SLIDE_DP, 0.0))?
                .slide_from_frame(),
            kind: PopoutKind::Sound,
            anchor_y: 0,
            hits: Vec::new(),
            hovered: None,
            pointer_inside: false,
            card_switched: false,
            last_accent: [255, 255, 255, 255],
            network: Arc::new(Mutex::new(None)),
            audio: Arc::new(Mutex::new(None)),
        })
    }

    pub(crate) fn is_open(&self) -> bool {
        self.win.anim.is_open_intent()
    }

    pub(crate) fn is_animating(&self) -> bool {
        self.win.is_animating()
    }

    /// The pointer is over the card, so it must stay open.
    pub(crate) fn pointer_inside(&self) -> bool {
        self.pointer_inside
    }

    /// Opens (or switches to) `kind`, lined up with bar item centre `anchor_y`
    /// (device pixels). Returns `true` when anything changed.
    pub(crate) fn show(&mut self, kind: PopoutKind, anchor_y: i32, thread_id: u32) -> bool {
        if self.win.anim.is_open_intent() && self.kind == kind && self.anchor_y == anchor_y {
            return false;
        }
        let was_open = self.win.anim.is_open_intent();
        let switched = self.kind != kind || !was_open;
        if was_open && self.kind != kind {
            self.card_switched = true;
        }
        self.kind = kind;
        self.anchor_y = anchor_y;
        self.hovered = None;
        if switched && kind == PopoutKind::Network {
            self.read_network(thread_id, 0);
        }
        if switched && kind == PopoutKind::Sound {
            self.read_audio(thread_id, 0);
        }
        if !self.win.anim.is_open_intent() {
            self.win.anim.open();
        }
        true
    }

    pub(crate) fn close(&mut self) {
        if self.win.anim.is_open_intent() {
            self.win.anim.close();
        }
        self.hovered = None;
        self.pointer_inside = false;
    }

    pub(crate) fn hide(&mut self) {
        self.win.hide();
        self.hovered = None;
        self.pointer_inside = false;
    }

    /// Reads network and Bluetooth state on its own thread, after
    /// `delay_ms`, then posts [`MSG_POPOUT_DATA`] to the shell thread.
    fn read_network(&self, thread_id: u32, delay_ms: u64) {
        let slot = Arc::clone(&self.network);
        let _ = std::thread::Builder::new()
            .name("termielle-popout-net".into())
            .spawn(move || {
                if delay_ms > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                }
                let info = NetworkInfo {
                    state: connectivity::query_connectivity(),
                    name: connectivity::internet_profile_name(),
                    wifi: super::wifi::list_networks(),
                };
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(info);
                }
                unsafe {
                    let _ = PostThreadMessageW(thread_id, MSG_POPOUT_DATA, WPARAM(0), LPARAM(0));
                }
            });
    }

    fn read_audio(&self, thread_id: u32, delay_ms: u64) {
        let slot = Arc::clone(&self.audio);
        let _ = std::thread::Builder::new()
            .name("termielle-popout-audio".into())
            .spawn(move || {
                if delay_ms > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                }
                let info = AudioInfo {
                    devices: volume::list_output_devices(),
                    sessions: volume::list_audio_sessions(),
                };
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(info);
                }
                unsafe {
                    let _ = PostThreadMessageW(thread_id, MSG_POPOUT_DATA, WPARAM(0), LPARAM(0));
                }
            });
    }

    pub(crate) fn step_anim(&mut self) -> bool {
        self.win.step()
    }

    /// Handles one input event; returns `true` when the card must redraw.
    pub(crate) fn handle_event(&mut self, ev: PopoutEvent, thread_id: u32) -> bool {
        let scale = self.win.scale.max(0.5);
        let to_dp = |v: i32| (v as f32 / scale).round() as i32;
        match ev {
            PopoutEvent::Leave => {
                self.pointer_inside = false;
                self.hovered.take().is_some()
            }
            PopoutEvent::Hover(x, y) => {
                self.pointer_inside = true;
                let next = self.hit_at(to_dp(x), to_dp(y));
                let changed = next != self.hovered;
                self.hovered = next;
                changed
            }
            PopoutEvent::Click(x, y) => {
                let (lx, ly) = (to_dp(x), to_dp(y));
                let hit = self
                    .hits
                    .iter()
                    .find(|h| lx >= h.x && ly >= h.y && lx < h.x + h.w && ly < h.y + h.h)
                    .copied();
                if let Some(h) = hit {
                    let [b, g, r, _] = self.last_accent;
                    self.win.bloom(
                        (
                            h.x as f32 * scale,
                            h.y as f32 * scale,
                            h.w as f32 * scale,
                            h.h as f32 * scale,
                        ),
                        10.0 * scale,
                        (x as f32, y as f32),
                        [b, g, r, 95],
                    );
                }
                match hit.map(|h| h.action) {
                    Some(Action::Mute) => {
                        // The volume change event redraws the card.
                        let _ = volume::toggle_mute();
                    }
                    Some(Action::MasterVolumeBar) => {
                        if let Some(h) = hit {
                            let pct = (((lx - h.x) as f32 / h.w.max(1) as f32) * 100.0)
                                .round()
                                .clamp(0.0, 100.0) as u8;
                            let _ = volume::set_volume(pct);
                        }
                    }
                    Some(Action::AudioDevice(i)) => {
                        let id = self
                            .audio
                            .lock()
                            .ok()
                            .and_then(|g| g.as_ref()?.devices.get(i).map(|d| d.id.clone()));
                        if let Some(id) = id {
                            let slot = Arc::clone(&self.audio);
                            std::thread::spawn(move || {
                                if let Err(err) = volume::set_default_output_device(&id) {
                                    super::push_notification("Audio", err);
                                }
                                let info = AudioInfo {
                                    devices: volume::list_output_devices(),
                                    sessions: volume::list_audio_sessions(),
                                };
                                if let Ok(mut guard) = slot.lock() {
                                    *guard = Some(info);
                                }
                                unsafe {
                                    let _ = PostThreadMessageW(
                                        thread_id,
                                        MSG_POPOUT_DATA,
                                        WPARAM(0),
                                        LPARAM(0),
                                    );
                                }
                            });
                        }
                    }
                    Some(Action::SessionMute(i)) => {
                        let exe = self
                            .audio
                            .lock()
                            .ok()
                            .and_then(|g| g.as_ref()?.sessions.get(i).map(|s| s.exe.clone()));
                        if let Some(exe) = exe {
                            let slot = Arc::clone(&self.audio);
                            std::thread::spawn(move || {
                                let _ = volume::toggle_session_mute(&exe);
                                let info = AudioInfo {
                                    devices: volume::list_output_devices(),
                                    sessions: volume::list_audio_sessions(),
                                };
                                if let Ok(mut guard) = slot.lock() {
                                    *guard = Some(info);
                                }
                                unsafe {
                                    let _ = PostThreadMessageW(
                                        thread_id,
                                        MSG_POPOUT_DATA,
                                        WPARAM(0),
                                        LPARAM(0),
                                    );
                                }
                            });
                        }
                    }
                    Some(Action::SessionVolume(i)) => {
                        if let Some(h) = hit {
                            let pct = (((lx - h.x) as f32 / h.w.max(1) as f32) * 100.0)
                                .round()
                                .clamp(0.0, 100.0) as u8;
                            let exe =
                                self.audio.lock().ok().and_then(|g| {
                                    g.as_ref()?.sessions.get(i).map(|s| s.exe.clone())
                                });
                            if let Some(exe) = exe {
                                if let Ok(mut guard) = self.audio.lock()
                                    && let Some(info) = guard.as_mut()
                                    && let Some(sess) = info.sessions.get_mut(i)
                                {
                                    sess.volume = pct;
                                    if pct > 0 {
                                        sess.muted = false;
                                    }
                                }
                                std::thread::spawn(move || {
                                    let _ = volume::set_session_volume(&exe, pct);
                                });
                                return true;
                            }
                        }
                    }
                    Some(Action::ToggleBluetooth) => {
                        shell::activate(ShellAction::ToggleBluetooth);
                        // The radio switches on another thread; read back after.
                        self.read_network(thread_id, 1500);
                    }
                    Some(Action::Wifi(i)) => {
                        let network = self
                            .network
                            .lock()
                            .ok()
                            .and_then(|g| g.as_ref().and_then(|n| n.wifi.get(i).cloned()));
                        match network {
                            Some(n) if n.connected => {}
                            Some(n) if n.profile.is_some() => {
                                std::thread::spawn(move || {
                                    if let Err(err) = super::wifi::connect(&n) {
                                        super::push_notification(
                                            "Wi-Fi",
                                            format!("{}: {err}", n.ssid),
                                        );
                                    }
                                });
                                // Read back once Windows has had time to join.
                                self.read_network(thread_id, 4000);
                            }
                            // A new network needs a password: Windows asks for it.
                            Some(_) => {
                                let _ = std::process::Command::new("explorer.exe")
                                    .arg("ms-availablenetworks:")
                                    .spawn();
                                self.close();
                            }
                            None => {}
                        }
                    }
                    Some(Action::Settings(kind)) => {
                        shell::activate(match kind {
                            PopoutKind::Sound => ShellAction::Sound,
                            PopoutKind::Network => ShellAction::Network,
                            PopoutKind::Battery => ShellAction::Power,
                        });
                        self.close();
                    }
                    None => {}
                }
                false
            }
        }
    }

    fn hit_at(&self, x: i32, y: i32) -> Option<Action> {
        self.hits
            .iter()
            .find(|h| x >= h.x && y >= h.y && x < h.x + h.w && y < h.y + h.h)
            .map(|h| h.action)
    }

    fn card(&self, volume: Option<VolumeSnapshot>, system: SystemStats) -> Card {
        match self.kind {
            PopoutKind::Sound => {
                let (level, muted) = volume.map_or((0, true), |v| (v.level.min(100), v.muted));
                Card {
                    title: "Sound",
                    rows: vec![
                        ("Volume", format!("{level}%")),
                        ("Output", if muted { "Muted" } else { "On" }.to_owned()),
                    ],
                    meter: Some(if muted { 0 } else { level }),
                    list: Vec::new(),
                    buttons: vec![
                        (Action::Mute, if muted { "Unmute" } else { "Mute" }),
                        (Action::Settings(PopoutKind::Sound), "Settings"),
                    ],
                }
            }
            PopoutKind::Network => {
                let info = self.network.lock().ok().and_then(|g| g.clone());
                let rows = match &info {
                    None => vec![("Internet", "Checking\u{2026}".to_owned())],
                    Some(n) => vec![
                        ("Internet", n.state.network.label().to_owned()),
                        ("Connection", n.state.link.label().to_owned()),
                        (
                            "Network",
                            n.name.clone().unwrap_or_else(|| "\u{2014}".to_owned()),
                        ),
                        ("Bluetooth", n.state.bluetooth.label().to_owned()),
                    ],
                };
                let bt_on = info
                    .as_ref()
                    .is_some_and(|n| n.state.bluetooth == BluetoothState::On);
                let list = info
                    .as_ref()
                    .map(|n| {
                        n.wifi
                            .iter()
                            .take(WIFI_ROWS)
                            .enumerate()
                            .map(|(i, w)| {
                                let detail = if w.connected {
                                    "Connected".to_owned()
                                } else if w.profile.is_none() {
                                    format!("{}% \u{00B7} new", w.signal)
                                } else {
                                    format!("{}%", w.signal)
                                };
                                (w.ssid.clone(), detail, w.connected, Action::Wifi(i))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Card {
                    title: "Network",
                    rows,
                    meter: None,
                    list,
                    buttons: vec![
                        (
                            Action::ToggleBluetooth,
                            if bt_on {
                                "Bluetooth off"
                            } else {
                                "Bluetooth on"
                            },
                        ),
                        (Action::Settings(PopoutKind::Network), "Settings"),
                    ],
                }
            }
            PopoutKind::Battery => {
                let mut rows = Vec::new();
                let mut meter = None;
                if let Some(pct) = system.battery {
                    rows.push(("Charge", format!("{pct}%")));
                    let status = if system.charging {
                        "Charging"
                    } else {
                        "On battery"
                    };
                    rows.push(("Status", status.to_owned()));
                    if let Some(left) = battery_time_left().filter(|_| !system.charging) {
                        rows.push(("Time left", left));
                    }
                    meter = Some(pct);
                } else {
                    rows.push(("Power", "Plugged in".to_owned()));
                }
                rows.push((
                    "Memory",
                    format!(
                        "{}% \u{00B7} {:.1} / {:.1} GB",
                        system.mem_pct, system.mem_used_gb, system.mem_total_gb
                    ),
                ));
                Card {
                    title: if system.battery.is_some() {
                        "Battery"
                    } else {
                        "Power"
                    },
                    rows,
                    meter,
                    list: Vec::new(),
                    buttons: vec![(Action::Settings(PopoutKind::Battery), "Power settings")],
                }
            }
        }
    }

    pub(crate) fn render(
        &mut self,
        monitor: RECT,
        scale: f32,
        left_inset_dp: u32,
        volume: Option<VolumeSnapshot>,
        system: SystemStats,
        scheme: CaelestiaScheme,
    ) {
        if !self.win.anim.is_active() {
            return;
        }
        let card = self.card(volume, system);
        let audio_info = (self.kind == PopoutKind::Sound)
            .then(|| self.audio.lock().ok().and_then(|g| g.clone()))
            .flatten();
        let w_dp = if self.kind == PopoutKind::Sound {
            SOUND_W_DP
        } else {
            W_DP
        };
        let pad = space::panel();
        let (row_gap, gap) = (space::gap(space::S), space::gap(space::M));
        let mut h = pad + 22 + row_gap + card.rows.len() as i32 * ROW_H;
        if card.meter.is_some() {
            h += row_gap + 10;
        }
        if !card.list.is_empty() {
            h += row_gap + card.list.len() as i32 * LIST_ROW_H;
        }
        if let Some(info) = &audio_info {
            let devs = info.devices.len().min(DEVICE_ROWS);
            let sess = info.sessions.len().min(SESSION_ROWS);
            if devs > 1 {
                h += gap + 18 + devs as i32 * LIST_ROW_H;
            }
            if sess > 0 {
                h += gap + 18 + sess as i32 * SESSION_ROW_H;
            }
        }
        h += gap + BUTTON_H as i32 + pad;

        self.win.begin(w_dp, h as u32, scale);
        ui::panel(&mut self.win.frame, w_dp, h as u32, scheme);
        self.hits.clear();

        let inner_w = w_dp - 2 * pad as u32;
        let mut y = pad;
        ui::text(
            &mut self.win.frame,
            card.title,
            (pad, y, inner_w, 22),
            ui::TITLE,
            true,
            scheme.primary,
        );
        y += 22 + row_gap;
        for (label, value) in &card.rows {
            ui::text(
                &mut self.win.frame,
                label,
                (pad, y, 80, ROW_H as u32),
                ui::CAPTION,
                false,
                scheme.secondary,
            );
            ui::text(
                &mut self.win.frame,
                value,
                (pad + 80, y, inner_w - 80, ROW_H as u32),
                ui::CAPTION,
                false,
                scheme.primary,
            );
            y += ROW_H;
        }
        if let Some(pct) = card.meter {
            y += row_gap;
            draw_progress_bar(
                &mut self.win.frame,
                pad,
                y,
                inner_w,
                8,
                pct,
                scheme.raised,
                scheme.accent,
            );
            if self.kind == PopoutKind::Sound {
                self.hits.push(Hit {
                    action: Action::MasterVolumeBar,
                    x: pad,
                    y: y - 4,
                    w: inner_w as i32,
                    h: 16,
                });
            }
            y += 10;
        }
        if let Some(info) = &audio_info {
            let devs: Vec<_> = info.devices.iter().take(DEVICE_ROWS).enumerate().collect();
            if devs.len() > 1 {
                y += gap;
                ui::text(
                    &mut self.win.frame,
                    "Output",
                    (pad, y, inner_w, 16),
                    ui::CAPTION,
                    true,
                    scheme.secondary,
                );
                y += 18;
                for (i, d) in devs {
                    let action = Action::AudioDevice(i);
                    let hovered = self.hovered == Some(action);
                    if hovered || d.is_default {
                        let fill = if hovered {
                            scheme.raised
                        } else {
                            scheme.selection
                        };
                        draw_rounded_rect(
                            &mut self.win.frame,
                            pad - 6,
                            y,
                            inner_w + 12,
                            LIST_ROW_H as u32,
                            10,
                            fill,
                            fill,
                        );
                    }
                    ui::text(
                        &mut self.win.frame,
                        &d.name,
                        (pad, y, inner_w - 22, LIST_ROW_H as u32),
                        ui::CAPTION,
                        d.is_default,
                        if d.is_default {
                            scheme.accent
                        } else {
                            scheme.primary
                        },
                    );
                    if d.is_default {
                        ui::right(
                            &mut self.win.frame,
                            "\u{2713}",
                            (pad + inner_w as i32 - 20, y, 20, LIST_ROW_H as u32),
                            ui::CAPTION,
                            true,
                            scheme.accent,
                        );
                    }
                    self.hits.push(Hit {
                        action,
                        x: pad - 6,
                        y,
                        w: inner_w as i32 + 12,
                        h: LIST_ROW_H,
                    });
                    y += LIST_ROW_H;
                }
            }
            let sess: Vec<_> = info
                .sessions
                .iter()
                .take(SESSION_ROWS)
                .enumerate()
                .collect();
            if !sess.is_empty() {
                y += gap;
                ui::text(
                    &mut self.win.frame,
                    "Apps",
                    (pad, y, inner_w, 16),
                    ui::CAPTION,
                    true,
                    scheme.secondary,
                );
                y += 18;
                for (i, s) in sess {
                    let mute_action = Action::SessionMute(i);
                    let vol_action = Action::SessionVolume(i);
                    let icon_glyph = if s.muted {
                        ui::icon::MUTED
                    } else {
                        ui::icon::VOLUME
                    };
                    let mute_ink = if s.muted {
                        ui::danger(scheme)
                    } else if self.hovered == Some(mute_action) {
                        scheme.accent
                    } else {
                        scheme.secondary
                    };
                    ui::centred(
                        &mut self.win.frame,
                        icon_glyph,
                        (pad - 4, y, 22, 18),
                        ui::ICON,
                        false,
                        mute_ink,
                    );
                    self.hits.push(Hit {
                        action: mute_action,
                        x: pad - 4,
                        y,
                        w: 22,
                        h: 18,
                    });
                    ui::text(
                        &mut self.win.frame,
                        &s.label,
                        (pad + 20, y, inner_w - 60, 18),
                        ui::CAPTION,
                        false,
                        scheme.primary,
                    );
                    let pct_txt = if s.muted {
                        "Mute".to_owned()
                    } else {
                        format!("{}%", s.volume)
                    };
                    ui::right(
                        &mut self.win.frame,
                        &pct_txt,
                        (pad + inner_w as i32 - 40, y, 40, 18),
                        ui::CAPTION,
                        false,
                        scheme.secondary,
                    );
                    let bar_y = y + 21;
                    let bar_fill = if s.muted { 0 } else { s.volume };
                    draw_progress_bar(
                        &mut self.win.frame,
                        pad + 20,
                        bar_y,
                        inner_w - 20,
                        6,
                        bar_fill,
                        scheme.raised,
                        if s.muted {
                            scheme.secondary
                        } else {
                            scheme.accent
                        },
                    );
                    self.hits.push(Hit {
                        action: vol_action,
                        x: pad + 20,
                        y: bar_y - 4,
                        w: (inner_w - 20) as i32,
                        h: 14,
                    });
                    y += SESSION_ROW_H;
                }
            }
        }
        if !card.list.is_empty() {
            y += row_gap;
            for (label, detail, active, action) in &card.list {
                let hovered = self.hovered == Some(*action);
                if hovered || *active {
                    let fill = if hovered {
                        scheme.raised
                    } else {
                        scheme.selection
                    };
                    draw_rounded_rect(
                        &mut self.win.frame,
                        pad - 6,
                        y,
                        inner_w + 12,
                        LIST_ROW_H as u32,
                        10,
                        fill,
                        fill,
                    );
                }
                let ink = if *active {
                    scheme.accent
                } else {
                    scheme.primary
                };
                ui::text(
                    &mut self.win.frame,
                    label,
                    (pad, y, inner_w - 84, LIST_ROW_H as u32),
                    ui::CAPTION,
                    *active,
                    ink,
                );
                ui::right(
                    &mut self.win.frame,
                    detail,
                    (pad + inner_w as i32 - 80, y, 80, LIST_ROW_H as u32),
                    ui::CAPTION,
                    false,
                    scheme.secondary,
                );
                self.hits.push(Hit {
                    action: *action,
                    x: pad - 6,
                    y,
                    w: inner_w as i32 + 12,
                    h: LIST_ROW_H,
                });
                y += LIST_ROW_H;
            }
        }
        y += gap;
        let n = card.buttons.len() as i32;
        let bw = (inner_w as i32 - row_gap * (n - 1)) / n;
        for (i, (action, label)) in card.buttons.iter().enumerate() {
            let x = pad + i as i32 * (bw + row_gap);
            let hovered = self.hovered == Some(*action);
            ui::button(
                &mut self.win.frame,
                label,
                (x, y, bw as u32, BUTTON_H),
                false,
                hovered,
                scheme,
            );
            self.hits.push(Hit {
                action: *action,
                x,
                y,
                w: bw,
                h: BUTTON_H as i32,
            });
        }

        let h_px = self.win.frame.height as i32;
        let origin_x =
            monitor.left + ((left_inset_dp as f32 + space::frame()) * scale).round() as i32;
        let edge = (space::frame() * scale).round() as i32;
        let origin_y = (self.anchor_y - h_px / 2).clamp(
            monitor.top + edge,
            (monitor.bottom - h_px - edge).max(monitor.top + edge),
        );
        let anchor = (0.0, (self.anchor_y - origin_y).clamp(0, h_px) as f32);
        self.last_accent = scheme.accent;
        self.win.set_anchor(Some(anchor));
        self.win.present((origin_x, origin_y));
        if std::mem::take(&mut self.card_switched) {
            self.win.pop_pulse(Some(anchor));
        }
    }
}

/// Windows' estimate of the battery time left, when it has one.
fn battery_time_left() -> Option<String> {
    let mut pwr = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&raw mut pwr) }.ok()?;
    let secs = pwr.BatteryLifeTime;
    if secs == u32::MAX {
        return None;
    }
    let mins = secs / 60;
    Some(if mins >= 60 {
        format!("{} h {} min", mins / 60, mins % 60)
    } else {
        format!("{mins} min")
    })
}
