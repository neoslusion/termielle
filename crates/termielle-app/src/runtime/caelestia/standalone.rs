//! The shell's main thread: it starts and stops
//! - [`crate::runtime::wm::TilingManager`] (BSP/Master/Monocle tiler, native DWM borders, hotkeys, Alt+drag)
//! - [`super::CaelestiaShell`] (Left Vertical Bar, perimeter-only concave frame, Bottom Launcher, Top Dashboard, Right Session/OSD, dotfile hot-reload)
//! - [`crate::runtime::ctl::CtlServer`] (`--ctl` IPC named pipe)
//! - a message-only window with the tray icon

use std::cell::RefCell;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use termielle_core::{AppConfig, load_config, save_config_atomic};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, IDI_APPLICATION, KillTimer, LoadIconW,
    MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
    SetForegroundWindow, SetTimer, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE,
    WM_CONTEXTMENU, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_TIMER, WNDCLASSW,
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

const TIMER_HOUSEKEEPING_ID: usize = 1;
const HOUSEKEEPING_MS: u32 = 1_500;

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
}

unsafe extern "system" fn host_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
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
        WM_CLOSE => {
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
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
    spawn_watchdog: impl Fn(),
) -> bool {
    // 1. Minimal hidden message host window for tray, timers, and reload signals.
    let instance: HINSTANCE = match unsafe { GetModuleHandleW(None) } {
        Ok(h) => h.into(),
        Err(_) => return false,
    };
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
    wm::recover_cloaked_windows();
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
    caelestia_shell.configure(&island);
    drop(island);
    super::set_reapply_hook(post_reload);
    super::notify_wm_or_theme_changed();

    // 6. Control pipe server (`--ctl`).
    let _ctl_server = CtlServer::spawn_with_callback(post_reload);

    let mut last_cfg_stamp = config_stamp(config_path.as_deref());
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
                    &apply_taskbar,
                );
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
                // Re-assert taskbar hiding if Explorer restarted.
                if config.island.bar.replace_taskbar && crate::bar::appbar::hide_taskbar() {
                    // The hidden taskbar's strip was handed back.
                    let _ = wm::dispatch(WmCommand::Retile);
                }
                // Detect external edits to `config.json` (e.g. `--ctl scheme`, `--ctl import-dotfiles`).
                let current_stamp = config_stamp(config_path.as_deref());
                if current_stamp.is_some() && current_stamp != last_cfg_stamp {
                    reload_config_live(
                        &mut config,
                        config_path.as_deref(),
                        &mut last_cfg_stamp,
                        &mut tiling_manager,
                        &mut caelestia_shell,
                        &apply_taskbar,
                    );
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
    }
    drop(_ctl_server);
    drop(caelestia_shell);
    drop(tiling_manager);
    remove_tray_icon(host_hwnd);
    unsafe {
        let _ = DestroyWindow(host_hwnd);
    }
    crate::bar::appbar::restore_taskbar();
    restart
}

fn reload_config_live(
    config: &mut AppConfig,
    config_path: Option<&Path>,
    last_stamp: &mut Option<(SystemTime, u64)>,
    tiling_manager: &mut wm::TilingManager,
    caelestia_shell: &mut CaelestiaShell,
    apply_taskbar: &impl Fn(&AppConfig),
) {
    let Some(path) = config_path else {
        return;
    };
    let Ok(mut fresh) = load_config(path) else {
        return;
    };
    fresh.island.clamp();
    *last_stamp = config_stamp(Some(path));
    let _ = wallpaper::set_named_scheme(fresh.island.wm.scheme.as_deref());
    apply_taskbar(&fresh);
    let island = super::with_game_mode(&fresh.island);
    tiling_manager.configure(&island);
    caelestia_shell.configure(&island);
    drop(island);
    let _ = wm::dispatch(WmCommand::RefreshTheme);
    super::notify_wm_or_theme_changed();
    *config = fresh;
}
