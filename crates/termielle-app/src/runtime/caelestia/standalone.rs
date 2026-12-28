//! The shell's main thread: it starts and stops
//! - [`crate::runtime::wm::TilingManager`] (BSP/Master/Monocle tiler, native DWM borders, hotkeys, Alt+drag)
//! - [`super::CaelestiaShell`] (Left Vertical Bar, perimeter-only concave frame, Bottom Launcher, Top Dashboard, Right Session/OSD, dotfile hot-reload)
//! - [`crate::runtime::ctl::CtlServer`] (`--ctl` IPC named pipe)
//! - a message-only window with the tray icon

use std::cell::{Cell, RefCell};
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use termielle_core::{AppConfig, load_config, save_config_atomic};
use windows::Win32::Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    POWERBROADCAST_SETTING, RegisterPowerSettingNotification, UnregisterPowerSettingNotification,
};
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DEVICE_NOTIFY_WINDOW_HANDLE, DefWindowProcW,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, IDI_APPLICATION,
    KillTimer, LoadIconW, MF_SEPARATOR, MF_STRING, MSG, PBT_APMPOWERSTATUSCHANGE,
    PBT_POWERSETTINGCHANGE, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
    SPI_SETDESKWALLPAPER, SetForegroundWindow, SetTimer, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_ENDSESSION, WM_LBUTTONUP, WM_NULL,
    WM_POWERBROADCAST, WM_QUERYENDSESSION, WM_RBUTTONUP, WM_SETTINGCHANGE, WM_TIMER,
    WM_WTSSESSION_CHANGE, WNDCLASSW, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};
use windows::core::{PCWSTR, w};

use crate::paths::RuntimePaths;
use crate::runtime::ctl::CtlServer;
use crate::runtime::dotfiles;
use crate::runtime::wm::{self, WmCommand};
use crate::theme::wallpaper;

use super::CaelestiaShell;

const HOST_CLASS: PCWSTR = w!("TermielleCaelestiaHost");
const TRAY_ID: u32 = 0xCA31;
const MSG_TRAY_CALLBACK: u32 = WM_APP + 70;
const MSG_RELOAD_CONFIG: u32 = WM_APP + 71;
const MSG_POWER_OFF: u32 = WM_APP + 72;
const MSG_TRAY_ACTION: u32 = WM_APP + 73;
const MSG_TASKBAR_CREATED: u32 = WM_APP + 74;
const MSG_CONFIG_DIR_CHANGED: u32 = WM_APP + 75;

const TIMER_HOUSEKEEPING_ID: usize = 1;
/// Slow fallback timer (15 s) for taskbar re-hide safety; config reloads and
/// Explorer restarts are event-driven via `DirChangeWatcher` / `TaskbarCreated`.
const HOUSEKEEPING_MS: u32 = 15_000;

const CMD_LAUNCHER: u32 = 101;
const CMD_DASHBOARD: u32 = 102;
const CMD_SESSION: u32 = 103;
const CMD_RETILE: u32 = 104;
const CMD_CYCLE_LAYOUT: u32 = 105;
const CMD_SYNC_DOTFILES: u32 = 106;
const CMD_RESTART: u32 = 107;
const CMD_QUIT: u32 = 108;

thread_local! {
    static PENDING_TRAY_CMD: RefCell<Option<u32>> = const { RefCell::new(None) };
    static TASKBAR_CREATED_MSG: Cell<u32> = const { Cell::new(0) };
}

unsafe extern "system" fn host_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_created = TASKBAR_CREATED_MSG.get();
    if taskbar_created != 0 && msg == taskbar_created {
        unsafe {
            let _ = PostMessageW(Some(hwnd), MSG_TASKBAR_CREATED, WPARAM(0), LPARAM(0));
        }
        return LRESULT(0);
    }
    match msg {
        MSG_TRAY_CALLBACK => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            if ev == WM_LBUTTONUP {
                let _ = super::toggle_dashboard();
                return LRESULT(0);
            }
            if ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU {
                let choice = show_tray_menu(hwnd);
                if choice != 0 {
                    PENDING_TRAY_CMD.with(|c| *c.borrow_mut() = Some(choice));
                    unsafe {
                        let _ = PostMessageW(Some(hwnd), MSG_TRAY_ACTION, WPARAM(0), LPARAM(0));
                    }
                }
                return LRESULT(0);
            }
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            let kind = wparam.0 as u32;
            if kind == PBT_POWERSETTINGCHANGE && lparam.0 != 0 {
                // SAFETY: `lparam` points at a valid `POWERBROADCAST_SETTING` for this call.
                let setting = unsafe { &*(lparam.0 as *const POWERBROADCAST_SETTING) };
                if setting.PowerSetting == GUID_CONSOLE_DISPLAY_STATE {
                    super::set_session_visible(setting.Data[0] != 0);
                }
            } else if kind == PBT_APMPOWERSTATUSCHANGE {
                super::poke_status();
                super::notify_wm_or_theme_changed();
            }
            LRESULT(0)
        }
        WM_WTSSESSION_CHANGE => {
            match wparam.0 as u32 {
                WTS_SESSION_LOCK => super::set_session_visible(false),
                WTS_SESSION_UNLOCK => super::set_session_visible(true),
                _ => {}
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            if wparam.0 as u32 == SPI_SETDESKWALLPAPER.0
                || lparam_matches_wide(lparam, "ImmersiveColorSet")
            {
                super::notify_wallpaper_changed();
            }
            LRESULT(0)
        }
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                crate::bar::appbar::restore_taskbar();
                wm::recover_cloaked_windows();
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn lparam_matches_wide(lparam: LPARAM, target: &str) -> bool {
    if lparam.0 == 0 {
        return false;
    }
    // SAFETY: For `WM_SETTINGCHANGE`, non-null `lparam` points to a NUL-terminated UTF-16 string.
    let ptr = lparam.0 as *const u16;
    let mut len = 0usize;
    unsafe {
        while len < 64 && *ptr.add(len) != 0 {
            len += 1;
        }
        std::slice::from_raw_parts(ptr, len)
            .iter()
            .copied()
            .eq(target.encode_utf16())
    }
}

fn show_tray_menu(hwnd: HWND) -> u32 {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return 0;
        };
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            CMD_LAUNCHER as usize,
            w!("Launcher  (Super tap)"),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            CMD_DASHBOARD as usize,
            w!("Dashboard  (Win+K)"),
        );
        let _ = AppendMenuW(menu, MF_STRING, CMD_SESSION as usize, w!("Session / Power"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_RETILE as usize, w!("Retile Windows"));
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            CMD_CYCLE_LAYOUT as usize,
            w!("Cycle Layout"),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            CMD_SYNC_DOTFILES as usize,
            w!("Sync Hyprland & Caelestia Dotfiles"),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_RESTART as usize, w!("Restart Shell"));
        let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT as usize, w!("Quit"));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&raw mut pt);
        let _ = SetForegroundWindow(hwnd);
        let flags = TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD;
        let choice = TrackPopupMenu(menu, flags, pt.x, pt.y, None, hwnd, None).0;
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        choice.max(0) as u32
    }
}

fn install_tray_icon(hwnd: HWND) -> bool {
    let icon = unsafe { LoadIconW(None, IDI_APPLICATION) }.unwrap_or_default();
    let mut tip = [0u16; 128];
    for (dst, src) in tip
        .iter_mut()
        .zip("Termielle — Hyprland + Caelestia Shell".encode_utf16())
    {
        *dst = src;
    }
    let data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: MSG_TRAY_CALLBACK,
        hIcon: icon,
        szTip: tip,
        ..Default::default()
    };
    unsafe { Shell_NotifyIconW(NIM_ADD, &raw const data) }.as_bool()
}

fn remove_tray_icon(hwnd: HWND) {
    let data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ID,
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &raw const data);
    }
}

fn config_stamp(path: Option<&Path>) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path?).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Runs the shell until it is quit or turned off.
/// Returns `true` if the user requested a shell restart.
pub(crate) fn run_standalone_shell(
    mut config: AppConfig,
    config_path: Option<PathBuf>,
    paths: &RuntimePaths,
    try_mode: bool,
    spawn_watchdog: impl Fn(),
) -> bool {
    // 1. Minimal hidden message host window for tray, timers, and reload signals.
    let instance: HINSTANCE = match unsafe { GetModuleHandleW(None) } {
        Ok(h) => h.into(),
        Err(_) => return false,
    };
    let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    TASKBAR_CREATED_MSG.set(taskbar_created);
    let wc = WNDCLASSW {
        lpfnWndProc: Some(host_wndproc),
        hInstance: instance,
        lpszClassName: HOST_CLASS,
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&wc);
    }
    let Ok(host_hwnd) = (unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            HOST_CLASS,
            w!("Termielle Caelestia Shell"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    }) else {
        return false;
    };

    // 1b. Display on/off and lock/unlock notifications to pause idle work.
    let power_notify = unsafe {
        RegisterPowerSettingNotification(
            HANDLE(host_hwnd.0),
            &GUID_CONSOLE_DISPLAY_STATE,
            DEVICE_NOTIFY_WINDOW_HANDLE,
        )
        .ok()
    };
    let wts_registered =
        unsafe { WTSRegisterSessionNotification(host_hwnd, NOTIFY_FOR_THIS_SESSION) }.is_ok();

    let raw_host = host_hwnd.0 as usize;
    let post_reload = move || unsafe {
        let _ = PostMessageW(
            Some(HWND(raw_host as *mut _)),
            MSG_RELOAD_CONFIG,
            WPARAM(0),
            LPARAM(0),
        );
    };
    let post_power_off = move || unsafe {
        let _ = PostMessageW(
            Some(HWND(raw_host as *mut _)),
            MSG_POWER_OFF,
            WPARAM(0),
            LPARAM(0),
        );
    };

    // 2. Power off file watcher (so `--disable` shuts down gracefully).
    let _power_watch = paths.power_directory().and_then(|dir| {
        crate::power::PowerStore::new(dir)
            .watch(post_power_off)
            .ok()
    });

    // 3. Taskbar replacement + safety watchdog (pure Win32 ShowWindow, zero DLLs).
    let apply_taskbar = |cfg: &AppConfig| {
        if try_mode {
            return;
        }
        if cfg.island.bar.replace_taskbar {
            crate::bar::appbar::hide_taskbar();
            spawn_watchdog();
        } else {
            crate::bar::appbar::restore_taskbar();
        }
        // Hiding or showing the taskbar moves the work area's edge.
        let _ = wm::dispatch(WmCommand::Retile);
    };
    apply_taskbar(&config);

    // 4. Native tray icon.
    let _tray_ok = install_tray_icon(host_hwnd);

    // 5. Recover any previously cloaked windows & start pure Hyprland + Caelestia stack.
    if !try_mode {
        wm::recover_cloaked_windows();
    }
    wm::set_launcher_toggle(|| {
        let _ = super::toggle_launcher();
    });

    let mut tiling_manager = wm::TilingManager::default();
    let mut caelestia_shell = CaelestiaShell::default();

    let _ = wallpaper::set_named_scheme(config.island.wm.scheme.as_deref());
    // The dotfile sync loads the theme file; without it the picked theme still
    // lives there. No file just means no theme was picked.
    if !config.island.wm.dotfiles.enabled {
        let _ = super::theming::load_scheme_file();
    }
    let island = super::with_game_mode(&config.island);
    tiling_manager.configure(&island);
    caelestia_shell.configure_with_mode(&island, !try_mode);
    drop(island);
    super::set_reapply_hook(post_reload);
    super::notify_wm_or_theme_changed();

    // 6. Control pipe server (`--ctl`).
    let _ctl_server = CtlServer::spawn_with_callback(post_reload);

    let mut last_cfg_stamp = config_stamp(config_path.as_deref());
    let config_watcher = config_path
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .and_then(|dir| {
            let raw_hwnd = host_hwnd.0 as isize;
            super::watcher::DirChangeWatcher::start(vec![(dir, false)], move || unsafe {
                let _ = PostMessageW(
                    Some(HWND(raw_hwnd as *mut _)),
                    MSG_CONFIG_DIR_CHANGED,
                    WPARAM(0),
                    LPARAM(0),
                );
            })
        });
    let mut restart = false;

    unsafe {
        let _ = SetTimer(
            Some(host_hwnd),
            TIMER_HOUSEKEEPING_ID,
            HOUSEKEEPING_MS,
            None,
        );
    }

    // 7. Zero-polling Win32 message loop.
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.as_bool() {
        match msg.message {
            MSG_TASKBAR_CREATED => {
                if !try_mode && config.island.bar.replace_taskbar {
                    crate::bar::appbar::cover_taskbar_again();
                    let _ = wm::dispatch(WmCommand::Retile);
                }
            }
            MSG_POWER_OFF => {
                break;
            }
            MSG_RELOAD_CONFIG => {
                reload_config_live(
                    &mut config,
                    config_path.as_deref(),
                    &mut last_cfg_stamp,
                    &mut tiling_manager,
                    &mut caelestia_shell,
                    try_mode,
                    &apply_taskbar,
                );
            }
            MSG_CONFIG_DIR_CHANGED => {
                let current_stamp = config_stamp(config_path.as_deref());
                if current_stamp.is_some() && current_stamp != last_cfg_stamp {
                    reload_config_live(
                        &mut config,
                        config_path.as_deref(),
                        &mut last_cfg_stamp,
                        &mut tiling_manager,
                        &mut caelestia_shell,
                        try_mode,
                        &apply_taskbar,
                    );
                }
            }
            MSG_TRAY_ACTION => {
                let cmd = PENDING_TRAY_CMD.with(|c| c.borrow_mut().take());
                match cmd {
                    Some(CMD_LAUNCHER) => {
                        let _ = super::toggle_launcher();
                    }
                    Some(CMD_DASHBOARD) => {
                        let _ = super::toggle_dashboard();
                    }
                    Some(CMD_SESSION) => {
                        let _ = super::toggle_session();
                    }
                    Some(CMD_RETILE) => {
                        let _ = wm::dispatch(WmCommand::Retile);
                    }
                    Some(CMD_CYCLE_LAYOUT) => {
                        let _ = wm::dispatch(WmCommand::CycleLayout);
                    }
                    Some(CMD_SYNC_DOTFILES) => {
                        if let Some(path) = config_path.as_deref() {
                            if let Ok(mut fresh) = load_config(path) {
                                if dotfiles::apply_synced_dotfiles(&mut fresh).is_ok() {
                                    let _ = save_config_atomic(path, &fresh);
                                    reload_config_live(
                                        &mut config,
                                        Some(path),
                                        &mut last_cfg_stamp,
                                        &mut tiling_manager,
                                        &mut caelestia_shell,
                                        try_mode,
                                        &apply_taskbar,
                                    );
                                }
                            }
                        }
                    }
                    Some(CMD_RESTART) => {
                        restart = true;
                        break;
                    }
                    Some(CMD_QUIT) => {
                        break;
                    }
                    _ => {}
                }
            }
            WM_TIMER if msg.wParam.0 == TIMER_HOUSEKEEPING_ID => {
                // Non-blocking re-cover if Explorer flashed a taskbar back into view.
                if !try_mode
                    && config.island.bar.replace_taskbar
                    && crate::bar::appbar::cover_taskbar()
                {
                    let _ = wm::dispatch(WmCommand::Retile);
                }
                // Fallback when kernel directory watching is unavailable.
                if config_watcher.is_none() {
                    let current_stamp = config_stamp(config_path.as_deref());
                    if current_stamp.is_some() && current_stamp != last_cfg_stamp {
                        reload_config_live(
                            &mut config,
                            config_path.as_deref(),
                            &mut last_cfg_stamp,
                            &mut tiling_manager,
                            &mut caelestia_shell,
                            try_mode,
                            &apply_taskbar,
                        );
                    }
                }
            }
            _ => unsafe {
                let _ = TranslateMessage(&raw const msg);
                let _ = DispatchMessageW(&raw const msg);
            },
        }
    }

    // 8. Clean shutdown: restore DWM borders, uncloak workspaces, unregister AppBar, restore taskbar.
    unsafe {
        let _ = KillTimer(Some(host_hwnd), TIMER_HOUSEKEEPING_ID);
        if let Some(handle) = power_notify {
            let _ = UnregisterPowerSettingNotification(handle);
        }
        if wts_registered {
            let _ = WTSUnRegisterSessionNotification(host_hwnd);
        }
    }
    drop(config_watcher);
    drop(_ctl_server);
    drop(caelestia_shell);
    drop(tiling_manager);
    remove_tray_icon(host_hwnd);
    unsafe {
        let _ = DestroyWindow(host_hwnd);
    }
    crate::bar::appbar::restore_taskbar();
    let _ = crate::bar::appbar::finish_appbar_ops(std::time::Duration::from_secs(2));
    restart
}

fn reload_config_live(
    config: &mut AppConfig,
    config_path: Option<&Path>,
    last_stamp: &mut Option<(SystemTime, u64)>,
    tiling_manager: &mut wm::TilingManager,
    caelestia_shell: &mut CaelestiaShell,
    try_mode: bool,
    apply_taskbar: &impl Fn(&AppConfig),
) {
    let Some(path) = config_path else {
        return;
    };
    let Ok(mut fresh) = load_config(path) else {
        return;
    };
    if try_mode {
        crate::runtime::apply_try_mode(&mut fresh);
    }
    fresh.island.clamp();
    *last_stamp = config_stamp(Some(path));
    let _ = wallpaper::set_named_scheme(fresh.island.wm.scheme.as_deref());
    apply_taskbar(&fresh);
    let island = super::with_game_mode(&fresh.island);
    tiling_manager.configure(&island);
    caelestia_shell.configure_with_mode(&island, !try_mode);
    drop(island);
    let _ = wm::dispatch(WmCommand::RefreshTheme);
    super::notify_wm_or_theme_changed();
    *config = fresh;
}
