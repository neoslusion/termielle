//! The moving wallpaper's player: `--live-wallpaper <file> <left> <top>
//! <right> <bottom>...`, one rectangle in screen pixels per monitor.
//!
//! The shell runs it as a process of its own, so the memory video takes is
//! gone when it ends. It plays muted and for ever in windows under all others.
//! `pause` and `play` lines on its input control it, and the input closing
//! ends it, so it never outlives the shell.

use std::cell::RefCell;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use windows::Win32::Foundation::{HINSTANCE, HMODULE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device, ID3D11Multithread,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, GetDC, HALFTONE, ReleaseDC, SRCCOPY,
    SetStretchBltMode, StretchDIBits,
};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MFMediaEngineClassFactory, IMFAttributes, IMFDXGIDeviceManager, IMFMediaEngine,
    IMFMediaEngineClassFactory, IMFMediaEngineEx, IMFMediaEngineNotify, IMFMediaEngineNotify_Impl,
    MF_MEDIA_ENGINE_CALLBACK, MF_MEDIA_ENGINE_DXGI_MANAGER, MF_MEDIA_ENGINE_EVENT_ENDED,
    MF_MEDIA_ENGINE_EVENT_ERROR, MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY,
    MF_MEDIA_ENGINE_EVENT_PLAYING, MF_MEDIA_ENGINE_PLAYBACK_HWND, MF_VERSION, MFCreateAttributes,
    MFCreateDXGIDeviceManager, MFSTARTUP_FULL, MFStartup, MFVideoNormalizedRect,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, HTTRANSPARENT, HWND_BOTTOM,
    IsWindowVisible, MA_NOACTIVATE, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetWindowPos, WINDOWPOS,
    WM_APP, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_WINDOWPOSCHANGING, WNDCLASSW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{BSTR, Interface, PCWSTR, w};

use crate::animation::gif;

const CLASS: PCWSTR = w!("TermielleLiveWallpaper");
/// A media engine event: the event, and the window's place in the list.
const MSG_MEDIA: u32 = WM_APP + 1;
const MSG_PAUSE: u32 = WM_APP + 2;
const MSG_PLAY: u32 = WM_APP + 3;
/// `wparam` is the exit code.
const MSG_QUIT: u32 = WM_APP + 4;

const BAD_ARGUMENTS: i32 = 2;
const NOT_PLAYABLE: i32 = 3;

pub fn run(args: &[String]) -> i32 {
    let Some((file, monitors)) = parse(args) else {
        eprintln!("usage: --live-wallpaper <file> <left> <top> <right> <bottom> ...");
        return BAD_ARGUMENTS;
    };
    match play(&file, &monitors) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{}: {error}", file.display());
            NOT_PLAYABLE
        }
    }
}

fn parse(args: &[String]) -> Option<(PathBuf, Vec<RECT>)> {
    let (file, numbers) = args.split_first()?;
    let numbers: Vec<i32> = numbers
        .iter()
        .map(|n| n.parse().ok())
        .collect::<Option<_>>()?;
    let monitors: Vec<RECT> = numbers
        .chunks(4)
        .map(|n| match *n {
            [left, top, right, bottom] if right > left && bottom > top => Some(RECT {
                left,
                top,
                right,
                bottom,
            }),
            _ => None,
        })
        .collect::<Option<_>>()?;
    (!monitors.is_empty()).then(|| (PathBuf::from(file), monitors))
}

/// What plays the file; the window procedure hands it the messages.
enum Player {
    Video(Vec<Engine>),
    Gif(Arc<GifControl>),
}

thread_local! {
    static PLAYER: RefCell<Option<Player>> = const { RefCell::new(None) };
}

fn play(file: &Path, monitors: &[RECT]) -> windows::core::Result<i32> {
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
    }
    let windows = monitors
        .iter()
        .map(|m| create_window(*m))
        .collect::<windows::core::Result<Vec<HWND>>>()?;
    let first = windows[0].0 as isize;
    let player = if file
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("gif"))
    {
        Player::Gif(play_gif(file.to_path_buf(), &windows, monitors))
    } else {
        Player::Video(play_video(file, &windows, monitors)?)
    };
    PLAYER.set(Some(player));
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            match line.as_deref().map(str::trim) {
                Ok("pause") => post(first, MSG_PAUSE, 0, 0),
                Ok("play") => post(first, MSG_PLAY, 0, 0),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        post(first, MSG_QUIT, 0, 0);
    });

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe { DispatchMessageW(&msg) };
    }
    if let Some(Player::Video(engines)) = PLAYER.take() {
        for engine in engines {
            let _ = unsafe { engine.media.Shutdown() };
        }
    }
    Ok(msg.wParam.0 as i32)
}

/// Window handles cross threads as numbers; posting is safe from any thread.
fn post(window: isize, message: u32, wparam: usize, lparam: isize) {
    let window = HWND(window as *mut _);
    let _ = unsafe { PostMessageW(Some(window), message, WPARAM(wparam), LPARAM(lparam)) };
}

fn create_window(m: RECT) -> windows::core::Result<HWND> {
    let instance: HINSTANCE = unsafe { GetModuleHandleW(None)?.into() };
    let class = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: instance,
        lpszClassName: CLASS,
        ..Default::default()
    };
    unsafe {
        // Fails for the second window, whose class exists already.
        RegisterClassW(&class);
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
            CLASS,
            w!(""),
            WS_POPUP,
            m.left,
            m.top,
            m.right - m.left,
            m.bottom - m.top,
            None,
            None,
            Some(instance),
            None,
        )
    }
}

/// Shows `window` under every other one, once it has a picture.
fn show(window: HWND) {
    if unsafe { IsWindowVisible(window) }.as_bool() {
        return;
    }
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW;
    let _ = unsafe { SetWindowPos(window, Some(HWND_BOTTOM), 0, 0, 0, 0, flags) };
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => return LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_WINDOWPOSCHANGING => {
            // SAFETY: Windows passes a live `WINDOWPOS` with this message.
            let pos = unsafe { &mut *(lparam.0 as *mut WINDOWPOS) };
            pos.hwndInsertAfter = HWND_BOTTOM;
            pos.flags &= !SWP_NOZORDER;
            return LRESULT(0);
        }
        MSG_QUIT => unsafe { PostQuitMessage(wparam.0 as i32) },
        MSG_MEDIA | MSG_PAUSE | MSG_PLAY => PLAYER.with_borrow(|player| match player {
            Some(Player::Video(engines)) => video_message(engines, msg, wparam, lparam),
            Some(Player::Gif(gif)) => gif.set_paused(msg == MSG_PAUSE),
            None => {}
        }),
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    LRESULT(0)
}

// ---- Video ----------------------------------------------------------------

struct Engine {
    media: IMFMediaEngine,
    window: HWND,
    size: (i32, i32),
}

/// Passes one engine's events, which come on other threads, to its window.
#[windows::core::implement(IMFMediaEngineNotify)]
struct Notify {
    window: isize,
    index: isize,
}

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, _: usize, _: u32) -> windows_core::Result<()> {
        post(self.window, MSG_MEDIA, event as usize, self.index);
        Ok(())
    }
}

fn play_video(
    file: &Path,
    windows: &[HWND],
    monitors: &[RECT],
) -> windows::core::Result<Vec<Engine>> {
    let factory: IMFMediaEngineClassFactory = unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
        CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?
    };
    // Without a graphics device the engine still plays, on the processor.
    let device = graphics_device().ok();
    let url = BSTR::from(file.to_string_lossy().as_ref());
    let mut engines = Vec::new();
    for (index, (&window, m)) in windows.iter().zip(monitors).enumerate() {
        let notify: IMFMediaEngineNotify = Notify {
            window: window.0 as isize,
            index: index as isize,
        }
        .into();
        let mut attributes: Option<IMFAttributes> = None;
        let media = unsafe {
            MFCreateAttributes(&mut attributes, 3)?;
            let attributes = attributes.ok_or_else(windows::core::Error::empty)?;
            attributes.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
            attributes.SetUINT64(&MF_MEDIA_ENGINE_PLAYBACK_HWND, window.0 as u64)?;
            if let Some(device) = &device {
                attributes.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, device)?;
            }
            let media = factory.CreateInstance(0, &attributes)?;
            media.SetMuted(true)?;
            media.SetLoop(true)?;
            media.SetSource(&url)?;
            media.Play()?;
            media
        };
        engines.push(Engine {
            media,
            window,
            size: (m.right - m.left, m.bottom - m.top),
        });
    }
    Ok(engines)
}

fn graphics_device() -> windows::core::Result<IMFDXGIDeviceManager> {
    let (mut device, mut token, mut manager) = (None::<ID3D11Device>, 0, None);
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
        let device = device.ok_or_else(windows::core::Error::empty)?;
        // The engine uses it from several threads at once.
        let _ = device
            .cast::<ID3D11Multithread>()?
            .SetMultithreadProtected(true);
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager: IMFDXGIDeviceManager = manager.ok_or_else(windows::core::Error::empty)?;
        manager.ResetDevice(&device, token)?;
        Ok(manager)
    }
}

fn video_message(engines: &[Engine], msg: u32, wparam: WPARAM, lparam: LPARAM) {
    match msg {
        MSG_PAUSE => engines.iter().for_each(|e| unsafe {
            let _ = e.media.Pause();
        }),
        MSG_PLAY => engines.iter().for_each(|e| unsafe {
            let _ = e.media.Play();
        }),
        _ => {
            let Some(engine) = engines.get(lparam.0 as usize) else {
                return;
            };
            let event = wparam.0 as i32;
            if event == MF_MEDIA_ENGINE_EVENT_ERROR.0 {
                unsafe { PostQuitMessage(NOT_PLAYABLE) };
            } else if event == MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY.0
                || event == MF_MEDIA_ENGINE_EVENT_PLAYING.0
            {
                fill_window(engine);
                show(engine.window);
            } else if event == MF_MEDIA_ENGINE_EVENT_ENDED.0 {
                // Only comes when a file cannot loop by itself.
                unsafe {
                    let _ = engine.media.SetCurrentTime(0.0);
                    let _ = engine.media.Play();
                }
            }
        }
    }
}

/// Crops the video to cover its window instead of leaving black bars.
fn fill_window(engine: &Engine) {
    let (mut w, mut h) = (0, 0);
    unsafe {
        let _ = engine.media.GetNativeVideoSize(Some(&mut w), Some(&mut h));
    }
    let Ok(media) = engine.media.cast::<IMFMediaEngineEx>() else {
        return;
    };
    let area = RECT {
        left: 0,
        top: 0,
        right: engine.size.0,
        bottom: engine.size.1,
    };
    let source = visible_part((w as i32, h as i32), engine.size);
    let _ = unsafe { media.UpdateVideoStream(Some(&source), Some(&area), None) };
}

/// The centred part of a `picture`, as shares of its size, that fills `area`.
fn visible_part(picture: (i32, i32), area: (i32, i32)) -> MFVideoNormalizedRect {
    let ratio = |(w, h): (i32, i32)| w.max(1) as f32 / h.max(1) as f32;
    let relative = ratio(area) / ratio(picture);
    // Past 1 the area is wider than the picture, so its height is cut.
    let (x, y) = (
        (1.0 - relative.min(1.0)) / 2.0,
        (1.0 - (1.0 / relative).min(1.0)) / 2.0,
    );
    MFVideoNormalizedRect {
        left: x,
        top: y,
        right: 1.0 - x,
        bottom: 1.0 - y,
    }
}

// ---- GIF ------------------------------------------------------------------

/// Media Foundation does not play GIFs, so a thread decodes and paints them,
/// one frame at a time.
#[derive(Default)]
struct GifControl {
    paused: Mutex<bool>,
    changed: Condvar,
}

impl GifControl {
    fn set_paused(&self, paused: bool) {
        *self.paused.lock().unwrap_or_else(|e| e.into_inner()) = paused;
        self.changed.notify_all();
    }

    fn wait_while_paused(&self) {
        let paused = self.paused.lock().unwrap_or_else(|e| e.into_inner());
        drop(self.changed.wait_while(paused, |p| *p));
    }
}

fn play_gif(file: PathBuf, windows: &[HWND], monitors: &[RECT]) -> Arc<GifControl> {
    let control = Arc::new(GifControl::default());
    let shared = control.clone();
    let targets: Vec<(isize, (i32, i32))> = windows
        .iter()
        .zip(monitors)
        .map(|(w, m)| (w.0 as isize, (m.right - m.left, m.bottom - m.top)))
        .collect();
    std::thread::spawn(move || {
        loop {
            let mut frames = 0u32;
            let decoded = gif::decode(&file, |frame, delay_ms| {
                shared.wait_while_paused();
                let picture = (frame.width as i32, frame.height as i32);
                for &(window, size) in &targets {
                    let window = HWND(window as *mut _);
                    show(window);
                    paint(window, size, picture, &frame.pixels_pbgra);
                }
                frames += 1;
                // At most 30 frames a second.
                std::thread::sleep(Duration::from_millis(u64::from(delay_ms.max(33))));
            });
            if decoded.is_err() {
                post(targets[0].0, MSG_QUIT, NOT_PLAYABLE as usize, 0);
                return;
            }
            if frames <= 1 {
                return; // A still picture: painted once is enough.
            }
        }
    });
    control
}

fn paint(window: HWND, area: (i32, i32), picture: (i32, i32), pixels: &[u8]) {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: picture.0,
            biHeight: -picture.1,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    // The whole picture, sized so the visible part fills the window.
    let part = visible_part(picture, area);
    let w = (area.0 as f32 / (part.right - part.left)).round() as i32;
    let h = (area.1 as f32 / (part.bottom - part.top)).round() as i32;
    unsafe {
        let dc = GetDC(Some(window));
        SetStretchBltMode(dc, HALFTONE);
        StretchDIBits(
            dc,
            (area.0 - w) / 2,
            (area.1 - h) / 2,
            w,
            h,
            0,
            0,
            picture.0,
            picture.1,
            Some(pixels.as_ptr().cast()),
            &info,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
        ReleaseDC(Some(window), dc);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_file_and_one_rectangle_per_monitor() {
        let args = |s: &str| s.split(' ').map(str::to_owned).collect::<Vec<_>>();
        let (file, monitors) = parse(&args("a.mp4 0 0 1920 1080 -800 0 0 600")).unwrap();
        assert_eq!(file, PathBuf::from("a.mp4"));
        assert_eq!(monitors.len(), 2);
        assert_eq!((monitors[1].left, monitors[1].bottom), (-800, 600));
        for bad in ["a.mp4", "a.mp4 0 0 1920", "a.mp4 0 0 x 9", "a.mp4 5 0 5 9"] {
            assert!(parse(&args(bad)).is_none(), "{bad}");
        }
    }

    #[test]
    fn crops_the_picture_to_fill_the_monitor() {
        let part = |p, a| {
            let r = visible_part(p, a);
            [r.left, r.top, r.right, r.bottom].map(|v| (v * 1000.0).round() as i32)
        };
        assert_eq!(part((1920, 1080), (2560, 1440)), [0, 0, 1000, 1000]);
        assert_eq!(part((2000, 1000), (1000, 1000)), [250, 0, 750, 1000]);
        assert_eq!(part((1000, 2000), (1000, 1000)), [0, 250, 1000, 750]);
    }
}
