//! Renders every panel with made-up data to raw images, to judge the design
//! without opening the shell. The windows sit far outside every screen.
//!
//! `TERMIELLE_PREVIEWS=<folder> cargo test -p termielle-app --lib
//! previews -- --ignored`
//! writes `<name>_<width>x<height>.bgra` files (premultiplied BGRA).

use std::path::Path;

use termielle_wm::fonts::Fonts;
use termielle_wm::snapshot::{WmSnapshot, WorkspaceInfo};
use windows::Win32::Foundation::RECT;

use super::bar::{StatusIcons, VerticalBar};
use super::dashboard::{DashTab, DashboardDrawer};
use super::popout::{Popout, PopoutKind};
use super::quick_settings::QuickSettingsDrawer;
use super::services::{ActiveWindow, Clock, SystemStats};
use super::session::SessionDrawer;
use super::settings::SettingsDrawer;
use super::sidebar::SidebarDrawer;
use super::weather::{Day, Weather};
use super::window_info::WindowInfoDrawer;
use super::{backdrop, notifications, weather};
use crate::animation::{FrameBuffer, dwrite};
use crate::bar::volume::VolumeSnapshot;
use crate::tasks::{MediaInfo, MediaTimeline, RepeatMode, ThumbBitmap};
use crate::theme::wallpaper::scheme_from_hue;

const MONITOR: RECT = RECT {
    left: -30000,
    top: -30000,
    right: -28080,
    bottom: -28920,
};
const SCALE: f32 = 1.5;

fn cover() -> ThumbBitmap {
    let pixels: Vec<u8> = (0..96 * 96)
        .flat_map(|i| {
            [
                (90 + i % 96) as u8,
                (40 + i / 96) as u8,
                (210 - i / 96) as u8,
                255,
            ]
        })
        .collect();
    ThumbBitmap {
        width: 96,
        height: 96,
        pixels_pbgra: pixels.into(),
    }
}

fn save(dir: &Path, name: &str, frame: &FrameBuffer) {
    assert!(!frame.pixels_pbgra.is_empty(), "{name} drew nothing");
    let file = format!("{name}_{}x{}.bgra", frame.width, frame.height);
    std::fs::write(dir.join(file), &frame.pixels_pbgra).unwrap();
}

#[test]
#[ignore = "writes design previews to TERMIELLE_PREVIEWS"]
fn previews() {
    let dir =
        std::env::var_os("TERMIELLE_PREVIEWS").expect("TERMIELLE_PREVIEWS names the output folder");
    let dir = Path::new(&dir);
    // Caelestia's own fonts, when they are installed.
    dwrite::set_fonts(Some(&Fonts::read(&serde_json::Value::Null)));
    for (mode, light) in [("dark", false), ("light", true)] {
        let out = dir.join(mode);
        std::fs::create_dir_all(&out).unwrap();
        render_all(&out, light);
        render_see_through(&out, light);
    }
}

/// The dashboard and quick settings over bright stripes, blurred.
fn render_see_through(dir: &Path, light: bool) {
    backdrop::set_look(termielle_wm::dotfiles::Transparency {
        enabled: true,
        ..Default::default()
    });
    let scheme = backdrop::styled(scheme_from_hue(268.0, light));
    let mut dash = DashboardDrawer::new().unwrap();
    dash.user_host = "user@desktop".to_owned();
    dash.win.anim.open();
    dash.win.backdrop = backdrop::PanelBackdrop::sample(MONITOR);
    let (clock, system) = (Clock::now(), SystemStats::read());
    let snap = WmSnapshot::default();
    dash.render(MONITOR, SCALE, 48, 10, &snap, scheme, clock, system);
    save(dir, "glass_dash", &dash.win.frame);

    let mut qs = QuickSettingsDrawer::new().unwrap();
    qs.win.anim.open();
    qs.win.backdrop = backdrop::PanelBackdrop::sample(MONITOR);
    qs.render(MONITOR, SCALE, 48, 10, scheme, None);
    save(dir, "glass_quick_settings", &qs.win.frame);
    backdrop::set_look(Default::default());
}

fn render_all(dir: &Path, light: bool) {
    let scheme = scheme_from_hue(268.0, light);
    let clock = Clock {
        hour: 14,
        minute: 32,
        weekday: 2,
        month: 12,
        day: 22,
        year: 2026,
    };
    let system = SystemStats {
        mem_pct: 47,
        mem_used_gb: 14.9,
        mem_total_gb: 31.7,
        battery: Some(82),
        charging: false,
    };
    let volume = Some(VolumeSnapshot {
        level: 62,
        muted: false,
    });
    let snap = WmSnapshot {
        enabled: true,
        active_workspace: 2,
        workspaces: (1..=5)
            .map(|id| WorkspaceInfo {
                id,
                active: id == 2,
                occupied: id <= 3,
                window_count: usize::from(id <= 3),
                layout: Default::default(),
            })
            .collect(),
        ..Default::default()
    };
    weather::set_sample(Weather {
        temperature: 18.0,
        fahrenheit: false,
        code: 2,
        feels_like: Some(17.0),
        humidity: Some(64),
        wind: Some(12.0),
        days: (0..7)
            .map(|i| Day {
                weekday: (2 + i) % 7,
                code: [2, 61, 3, 0, 95, 71, 45][usize::from(i)],
                high: 19.0 + f32::from(i),
                low: 9.0,
            })
            .collect(),
    });

    let mut dash = DashboardDrawer::new().unwrap();
    dash.user_host = "user@desktop".to_owned();
    for (name, tab, playing) in [
        ("dash", DashTab::Dash, true),
        ("dash_idle", DashTab::Dash, false),
        ("dash_media", DashTab::Media, true),
        ("dash_perf", DashTab::Perf, true),
        ("dash_weather", DashTab::Weather, true),
    ] {
        dash.win.anim.open();
        dash.active_tab = tab;
        dash.cpu.pct = Some(23);
        *dash.media_slot.lock().unwrap() = playing.then(|| MediaInfo {
            title: "Midnight City".to_owned(),
            artist: "M83".to_owned(),
            app: "Spotify.exe".to_owned(),
            playing: true,
            thumbnail: Some(cover()),
            timeline: Some(MediaTimeline {
                position_ms: 84_000,
                duration_ms: 243_000,
            }),
            shuffle: Some(true),
            repeat: Some(RepeatMode::Off),
        });
        dash.render(MONITOR, SCALE, 48, 10, &snap, scheme, clock, system);
        save(dir, name, &dash.win.frame);
    }

    let mut qs = QuickSettingsDrawer::new().unwrap();
    qs.win.anim.open();
    qs.render(MONITOR, SCALE, 48, 10, scheme, volume);
    save(dir, "quick_settings", &qs.win.frame);

    let mut session = SessionDrawer::new().unwrap();
    session.win.anim.open();
    session.render(MONITOR, SCALE, 10, scheme);
    save(dir, "session", &session.win.frame);

    let mut sidebar = SidebarDrawer::new().unwrap();
    sidebar.win.anim.open();
    notifications::clear_notifications();
    sidebar.render(MONITOR, SCALE, 10, scheme);
    save(dir, "sidebar_empty", &sidebar.win.frame);
    notifications::push_notification("Build finished", "All 73 tests passed in 41 s");
    notifications::push_notification(
        "Calendar",
        "Design review starts in 10 minutes, in the large meeting room",
    );
    notifications::push_notification("Backup", "Completed");
    sidebar.render(MONITOR, SCALE, 10, scheme);
    save(dir, "sidebar", &sidebar.win.frame);

    let json = dir.join("shell.json");
    std::fs::write(&json, "{}").unwrap();
    let mut settings = SettingsDrawer::new().unwrap();
    settings.toggle(Some(json));
    settings.render(MONITOR, SCALE, 10, scheme);
    save(dir, "settings", &settings.win.frame);

    let mut popout = Popout::new().unwrap();
    popout.show(PopoutKind::Battery, 0, 0);
    popout.render(MONITOR, SCALE, 48, volume, system, scheme);
    save(dir, "popout_battery", &popout.win.frame);

    let mut info = WindowInfoDrawer::new().unwrap();
    info.win.anim.open();
    info.render(
        MONITOR,
        SCALE,
        48,
        &ActiveWindow::default(),
        &snap,
        false,
        scheme,
    );
    save(dir, "window_info", &info.win.frame);

    let mut bar = VerticalBar::new().unwrap();
    let icons = StatusIcons {
        lock_status: true,
        audio: true,
        network: true,
        battery: true,
    };
    while bar.render(&super::bar::BarInput {
        fullscreen_suppressed: false,
        reserve_appbar: false,
        monitor: MONITOR,
        scale: SCALE,
        width_dp: 48,
        wm_snap: &snap,
        scheme,
        clock,
        system,
        title: "termielle - Editor",
        icons,
        bar_clock: Default::default(),
        link: termielle_platform::link::NetworkLink::Lan,
    }) {}
    save(dir, "bar", &bar.frame);

    save(
        dir,
        "launcher",
        &super::launcher::sample_frame(scheme, SCALE, "fi"),
    );
    save(
        dir,
        "launcher_none",
        &super::launcher::sample_frame(scheme, SCALE, "zzz"),
    );
    for (name, frame) in super::island::sample_frames(scheme, SCALE, cover()) {
        save(dir, &format!("island_{name}"), &frame);
    }
}
