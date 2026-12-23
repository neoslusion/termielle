//! The moving wallpaper's player: `--live-wallpaper <file>` and, per monitor,
//! nine numbers: its rectangle on screen, the opening of the shell's frame
//! within it, and the opening's corner radius, all in pixels.
//!
//! The shell runs it as a process of its own, so the memory video takes is
//! gone when it ends. It plays muted and for ever in windows under all others:
//! sharp inside the opening, blurred outside it, where the see-through bar and
//! frame lie on top. The file is decoded once for all monitors, and the
//! graphics chip does the drawing.
//!
//! `pause` and `play` lines on its input control it, and the input closing
//! ends it, so it never outlives the shell. On its output it sends small
//! pictures of what plays (see [`read_picture`]); the first one says that the
//! windows are showing.

use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HINSTANCE, HMODULE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_IGNORE, D2D1_BORDER_MODE_HARD,
    D2D1_COMPOSITE_MODE_SOURCE_COPY, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    CLSID_D2D1GaussianBlur, D2D1_BITMAP_BRUSH_PROPERTIES1, D2D1_BITMAP_OPTIONS,
    D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_CPU_READ, D2D1_BITMAP_OPTIONS_NONE,
    D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1, D2D1_DEVICE_CONTEXT_OPTIONS_NONE,
    D2D1_EXTEND_MODE_CLAMP, D2D1_GAUSSIANBLUR_PROP_BORDER_MODE,
    D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION, D2D1_INTERPOLATION_MODE,
    D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, D2D1_INTERPOLATION_MODE_LINEAR,
    D2D1_MAP_OPTIONS_READ, D2D1_PROPERTY_TYPE_ENUM, D2D1_PROPERTY_TYPE_FLOAT, D2D1_ROUNDED_RECT,
    D2D1CreateDevice, ID2D1Bitmap1, ID2D1DeviceContext, ID2D1Effect,
};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_PRESENT, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2, IDXGISurface, IDXGISwapChain1,
};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MFMediaEngineClassFactory, IMFAttributes, IMFDXGIDeviceManager, IMFMediaEngine,
    IMFMediaEngineClassFactory, IMFMediaEngineNotify, IMFMediaEngineNotify_Impl,
    MF_MEDIA_ENGINE_CALLBACK, MF_MEDIA_ENGINE_DXGI_MANAGER, MF_MEDIA_ENGINE_EVENT_ERROR,
    MF_MEDIA_ENGINE_FORCEMUTE, MF_MEDIA_ENGINE_READY_HAVE_CURRENT_DATA,
    MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, MF_VERSION, MFCreateAttributes, MFCreateDXGIDeviceManager,
    MFSTARTUP_FULL, MFStartup,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, FindWindowExW, GetMessageW, HTTRANSPARENT,
    HWND_BOTTOM, IsWindowVisible, MA_NOACTIVATE, MSG, PostMessageW, PostQuitMessage,
    RegisterClassW, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SetWindowPos, WINDOWPOS, WM_APP, WM_MOUSEACTIVATE, WM_NCHITTEST,
    WM_WINDOWPOSCHANGING, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    WS_POPUP,
};
use windows::core::{BSTR, Error, IUnknown, Interface, PCWSTR, Result, w};
use windows_numerics::Matrix3x2;

use crate::animation::{FrameBuffer, gif};

const CLASS: PCWSTR = w!("TermielleLiveWallpaper");
/// The drawing thread is done; `wparam` is the exit code.
const MSG_ENDED: u32 = WM_APP + 1;

const BAD_ARGUMENTS: i32 = 2;
const NOT_PLAYABLE: i32 = 3;

/// The blur works on a copy this much smaller, like the shell's own.
const SHRINK: i32 = 8;
/// As strong as the shell's three box blurs of radius 3 on such a copy.
const BLUR_DEVIATION: f32 = 3.46;
/// The longest side of the pictures sent to the shell, and how often.
const PICTURE_PX: f32 = 320.0;
const PICTURE_EVERY: Duration = Duration::from_secs(1);
/// How long a file may take to show its first picture.
const START_LIMIT: Duration = Duration::from_secs(15);

/// One monitor to play on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Screen {
    pub monitor: RECT,
    /// The part the shell's bar and frame leave open, within the monitor.
    /// Everything around it is blurred.
    pub opening: RECT,
    pub radius: i32,
}

impl Screen {
    pub(crate) fn to_args(self) -> [String; 9] {
        let (m, o) = (self.monitor, self.opening);
        [
            m.left,
            m.top,
            m.right,
            m.bottom,
            o.left,
            o.top,
            o.right,
            o.bottom,
            self.radius,
        ]
        .map(|n| n.to_string())
    }

    fn size(&self) -> (i32, i32) {
        (
            self.monitor.right - self.monitor.left,
            self.monitor.bottom - self.monitor.top,
        )
    }

    /// Whether anything lies outside the opening.
    fn has_edges(&self) -> bool {
        let (w, h) = self.size();
        let o = self.opening;
        self.radius > 0 || o.left > 0 || o.top > 0 || o.right < w || o.bottom < h
    }
}

pub fn run(args: &[String]) -> i32 {
    let Some((file, screens)) = parse(args) else {
        eprintln!("usage: --live-wallpaper <file> <9 numbers per monitor>");
        return BAD_ARGUMENTS;
    };
    match play(file, screens) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{error}");
            NOT_PLAYABLE
        }
    }
}

fn parse(args: &[String]) -> Option<(PathBuf, Vec<Screen>)> {
    let (file, numbers) = args.split_first()?;
    let numbers: Vec<i32> = numbers
        .iter()
        .map(|n| n.parse().ok())
        .collect::<Option<_>>()?;
    let rect = |n: &[i32]| RECT {
        left: n[0],
        top: n[1],
        right: n[2],
        bottom: n[3],
    };
    let filled = |r: &RECT| r.right > r.left && r.bottom > r.top;
    let screens: Vec<Screen> = numbers
        .chunks(9)
        .map(|n| {
            let screen = (n.len() == 9).then(|| Screen {
                monitor: rect(n),
                opening: rect(&n[4..]),
                radius: n[8].max(0),
            })?;
            (filled(&screen.monitor) && filled(&screen.opening)).then_some(screen)
        })
        .collect::<Option<_>>()?;
    (!screens.is_empty()).then(|| (PathBuf::from(file), screens))
}

/// Shared between the threads.
#[derive(Default)]
struct Control {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    paused: bool,
    quit: bool,
    /// The media engine reported an error.
    failed: bool,
}

impl Control {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn change(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.state());
        self.changed.notify_all();
    }

    /// Waits up to `time`, less when something changes.
    fn wait(&self, time: Duration) {
        drop(self.changed.wait_timeout(self.state(), time));
    }

    /// Waits for as long as playing is paused; `false` once it is over.
    fn wait_while_paused(&self) -> bool {
        let state = self
            .changed
            .wait_while(self.state(), |s| s.paused && !s.quit)
            .unwrap_or_else(|e| e.into_inner());
        !state.quit
    }
}

fn play(file: PathBuf, screens: Vec<Screen>) -> Result<i32> {
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let windows = screens
        .iter()
        .map(|s| Ok(create_window(s.monitor)?.0 as isize))
        .collect::<Result<Vec<isize>>>()?;
    let first = windows[0];

    let control = Arc::new(Control::default());
    let input = control.clone();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            match line.as_deref().map(str::trim) {
                Ok("pause") => input.change(|s| s.paused = true),
                Ok("play") => input.change(|s| s.paused = false),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        input.change(|s| s.quit = true);
    });
    std::thread::spawn(move || {
        let mut shown = false;
        let code = match draw(&file, &windows, screens, &control, &mut shown) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{}: {error}", file.display());
                // Once it has played, an error means that the graphics chip
                // was reset, so the shell may start it again.
                if shown { 0 } else { NOT_PLAYABLE }
            }
        };
        let window = HWND(first as *mut _);
        let _ = unsafe { PostMessageW(Some(window), MSG_ENDED, WPARAM(code as usize), LPARAM(0)) };
    });

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe { DispatchMessageW(&msg) };
    }
    Ok(msg.wParam.0 as i32)
}

fn draw(
    file: &Path,
    windows: &[isize],
    screens: Vec<Screen>,
    control: &Arc<Control>,
    shown: &mut bool,
) -> Result<()> {
    let device = graphics_device()?;
    let mut painter = Painter::new(&device, windows, screens)?;
    let gif = file
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("gif"));
    if gif {
        draw_gif(file, &mut painter, control, shown)
    } else {
        draw_video(file, &device, &mut painter, control, shown)
    }
}

// ---- Windows --------------------------------------------------------------

fn create_window(m: RECT) -> Result<HWND> {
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

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_WINDOWPOSCHANGING => {
            // SAFETY: Windows passes a live `WINDOWPOS` with this message.
            let pos = unsafe { &mut *(lparam.0 as *mut WINDOWPOS) };
            pos.hwndInsertAfter = HWND_BOTTOM;
            pos.flags &= !SWP_NOZORDER;
            LRESULT(0)
        }
        MSG_ENDED => {
            unsafe { PostQuitMessage(wparam.0 as i32) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Puts players' windows back under `window`, which has just gone to the
/// bottom itself.
pub(crate) fn keep_under(window: HWND) {
    let mut player = None;
    while let Ok(next) = unsafe { FindWindowExW(None, player, CLASS, None) } {
        if next != window && unsafe { IsWindowVisible(next) }.as_bool() {
            send_to_bottom(next);
        }
        player = Some(next);
    }
}

/// Puts `window` under every other one, showing it if it was hidden.
fn send_to_bottom(window: HWND) {
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_ASYNCWINDOWPOS;
    let _ = unsafe { SetWindowPos(window, Some(HWND_BOTTOM), 0, 0, 0, 0, flags) };
}

// ---- Drawing --------------------------------------------------------------

fn graphics_device() -> Result<ID3D11Device> {
    let video = D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
    let create = |driver, flags| {
        let mut device = None::<ID3D11Device>;
        unsafe {
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                flags,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )?;
        }
        device.ok_or_else(Error::empty)
    };
    let device = create(D3D_DRIVER_TYPE_HARDWARE, video)
        // Without a graphics chip Windows draws on the processor.
        .or_else(|_| create(D3D_DRIVER_TYPE_WARP, D3D11_CREATE_DEVICE_BGRA_SUPPORT))?;
    // The media engine uses it from its own threads.
    let _ = unsafe {
        device
            .cast::<ID3D11Multithread>()?
            .SetMultithreadProtected(true)
    };
    Ok(device)
}

fn bitmap_kind(options: D2D1_BITMAP_OPTIONS) -> D2D1_BITMAP_PROPERTIES1 {
    D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_IGNORE,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: options,
        ..Default::default()
    }
}

/// A monitor's window and what is drawn into it.
struct Surface {
    screen: Screen,
    window: HWND,
    chain: IDXGISwapChain1,
    target: ID2D1Bitmap1,
    /// The small copy, before and after its blur. `None` without edges.
    small: Option<(ID2D1Bitmap1, ID2D1Bitmap1)>,
}

/// Draws one picture on every monitor.
struct Painter {
    context: ID2D1DeviceContext,
    blur: ID2D1Effect,
    surfaces: Vec<Surface>,
    /// The picture for the shell, and the copy the processor can read.
    report: Option<(ID2D1Bitmap1, ID2D1Bitmap1)>,
    reported: Option<Instant>,
}

impl Painter {
    fn new(device: &ID3D11Device, windows: &[isize], screens: Vec<Screen>) -> Result<Self> {
        let dxgi: IDXGIDevice = device.cast()?;
        unsafe {
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let context = D2D1CreateDevice(&dxgi, None)?
                .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let blur = context.CreateEffect(&CLSID_D2D1GaussianBlur)?;
            blur.SetValue(
                D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32,
                D2D1_PROPERTY_TYPE_FLOAT,
                &BLUR_DEVIATION.to_ne_bytes(),
            )?;
            // Without this the picture's rim would fade to black.
            blur.SetValue(
                D2D1_GAUSSIANBLUR_PROP_BORDER_MODE.0 as u32,
                D2D1_PROPERTY_TYPE_ENUM,
                &D2D1_BORDER_MODE_HARD.0.to_ne_bytes(),
            )?;
            let surfaces = windows
                .iter()
                .zip(screens)
                .map(|(&window, screen)| {
                    let window = HWND(window as *mut _);
                    let (w, h) = screen.size();
                    let desc = DXGI_SWAP_CHAIN_DESC1 {
                        Width: w as u32,
                        Height: h as u32,
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                        BufferCount: 2,
                        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                        ..Default::default()
                    };
                    let chain =
                        factory.CreateSwapChainForHwnd(device, window, &desc, None, None)?;
                    let buffer: IDXGISurface = chain.GetBuffer(0)?;
                    let target = context.CreateBitmapFromDxgiSurface(
                        &buffer,
                        Some(&bitmap_kind(
                            D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                        )),
                    )?;
                    let size = D2D_SIZE_U {
                        width: (w / SHRINK).max(1) as u32,
                        height: (h / SHRINK).max(1) as u32,
                    };
                    let kind = bitmap_kind(D2D1_BITMAP_OPTIONS_TARGET);
                    let small = || context.CreateBitmap(size, None, 0, &kind);
                    Ok(Surface {
                        screen,
                        window,
                        chain,
                        target,
                        small: if screen.has_edges() {
                            Some((small()?, small()?))
                        } else {
                            None
                        },
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(Self {
                context,
                blur,
                surfaces,
                report: None,
                reported: None,
            })
        }
    }

    /// Draws `picture` cropped to cover each monitor.
    fn paint(&mut self, picture: &ID2D1Bitmap1) -> Result<()> {
        let size = unsafe { picture.GetPixelSize() };
        let size = (size.width as f32, size.height as f32);
        for surface in &self.surfaces {
            self.paint_surface(surface, picture, size)?;
        }
        Ok(())
    }

    fn paint_surface(
        &self,
        surface: &Surface,
        picture: &ID2D1Bitmap1,
        size: (f32, f32),
    ) -> Result<()> {
        let c = &self.context;
        let (w, h) = surface.screen.size();
        let (w, h) = (w as f32, h as f32);
        let cover = Cover::new(size, (w, h));
        unsafe {
            if let Some((small, blurred)) = &surface.small {
                let part = cover.visible_part(w, h);
                self.copy(small, picture, Some(&part))?;
                self.blur.SetInput(0, small, true);
                c.SetTarget(blurred);
                c.BeginDraw();
                c.DrawImage(
                    &self.blur.GetOutput()?,
                    None,
                    None,
                    D2D1_INTERPOLATION_MODE_LINEAR,
                    D2D1_COMPOSITE_MODE_SOURCE_COPY,
                );
                c.EndDraw(None, None)?;
            }

            c.SetTarget(&surface.target);
            c.BeginDraw();
            if let Some((_, blurred)) = &surface.small {
                let all = rect(0.0, 0.0, w, h);
                c.DrawBitmap(
                    blurred,
                    Some(&all),
                    1.0,
                    D2D1_INTERPOLATION_MODE_LINEAR,
                    None,
                    None,
                );
            }
            let brush = c.CreateBitmapBrush(
                picture,
                Some(&D2D1_BITMAP_BRUSH_PROPERTIES1 {
                    extendModeX: D2D1_EXTEND_MODE_CLAMP,
                    extendModeY: D2D1_EXTEND_MODE_CLAMP,
                    interpolationMode: D2D1_INTERPOLATION_MODE_LINEAR,
                }),
                None,
            )?;
            brush.SetTransform(&Matrix3x2 {
                M11: cover.scale,
                M22: cover.scale,
                M31: cover.x,
                M32: cover.y,
                ..Default::default()
            });
            let o = surface.screen.opening;
            c.FillRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: rect(o.left as f32, o.top as f32, o.right as f32, o.bottom as f32),
                    radiusX: surface.screen.radius as f32,
                    radiusY: surface.screen.radius as f32,
                },
                &brush,
            );
            c.EndDraw(None, None)?;
            surface.chain.Present(0, DXGI_PRESENT(0)).ok()
        }
    }

    /// Draws `part` of `picture`, or all of it, over the whole of `target`.
    fn copy(
        &self,
        target: &ID2D1Bitmap1,
        picture: &ID2D1Bitmap1,
        part: Option<&D2D_RECT_F>,
    ) -> Result<()> {
        // A big step down needs the better filter, or details flicker.
        const FILTER: D2D1_INTERPOLATION_MODE = D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC;
        let c = &self.context;
        unsafe {
            let size = target.GetPixelSize();
            let all = rect(0.0, 0.0, size.width as f32, size.height as f32);
            c.SetTarget(target);
            c.BeginDraw();
            c.DrawBitmap(picture, Some(&all), 1.0, FILTER, part.map(|p| p as _), None);
            c.EndDraw(None, None)
        }
    }

    fn show(&self) {
        for surface in &self.surfaces {
            send_to_bottom(surface.window);
        }
    }

    /// Sends the shell a small copy of `picture`, unless one went recently.
    fn report(&mut self, picture: &ID2D1Bitmap1, now: bool) -> Result<()> {
        if !now && self.reported.is_some_and(|t| t.elapsed() < PICTURE_EVERY) {
            return Ok(());
        }
        self.reported = Some(Instant::now());
        unsafe {
            let full = picture.GetPixelSize();
            let k = (PICTURE_PX / full.width.max(full.height).max(1) as f32).min(1.0);
            let size = D2D_SIZE_U {
                width: ((full.width as f32 * k) as u32).max(1),
                height: ((full.height as f32 * k) as u32).max(1),
            };
            if self.report.is_none() {
                let create = |options| {
                    self.context
                        .CreateBitmap(size, None, 0, &bitmap_kind(options))
                };
                self.report = Some((
                    create(D2D1_BITMAP_OPTIONS_TARGET)?,
                    create(D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW)?,
                ));
            }
            let Some((small, readable)) = &self.report else {
                return Ok(());
            };
            self.copy(small, picture, None)?;
            readable.CopyFromBitmap(None, small, None)?;
            let map = readable.Map(D2D1_MAP_OPTIONS_READ)?;
            let row = size.width as usize * 4;
            let mut pixels = Vec::with_capacity(row * size.height as usize);
            for y in 0..size.height as usize {
                // SAFETY: the map holds `height` rows of `pitch` bytes, each at
                // least `row` long, until `Unmap`.
                let line = std::slice::from_raw_parts(map.bits.add(y * map.pitch as usize), row);
                pixels.extend_from_slice(line);
            }
            readable.Unmap()?;
            for pixel in pixels.chunks_exact_mut(4) {
                pixel[3] = 255;
            }
            // The shell being gone is noticed by the input closing.
            let _ = write_picture(&mut std::io::stdout(), size.width, size.height, &pixels);
        }
        Ok(())
    }
}

fn rect(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left,
        top,
        right,
        bottom,
    }
}

/// How a picture is scaled and placed to cover an area, cut off evenly.
#[derive(Debug, PartialEq)]
struct Cover {
    scale: f32,
    x: f32,
    y: f32,
}

impl Cover {
    fn new(picture: (f32, f32), area: (f32, f32)) -> Self {
        let scale = (area.0 / picture.0).max(area.1 / picture.1);
        Self {
            scale,
            x: (area.0 - picture.0 * scale) / 2.0,
            y: (area.1 - picture.1 * scale) / 2.0,
        }
    }

    /// The part of the picture that shows on an area of `w` by `h`.
    fn visible_part(&self, w: f32, h: f32) -> D2D_RECT_F {
        rect(
            -self.x / self.scale,
            -self.y / self.scale,
            (w - self.x) / self.scale,
            (h - self.y) / self.scale,
        )
    }
}

// ---- Pictures for the shell -----------------------------------------------

fn write_picture(to: &mut impl Write, w: u32, h: u32, pixels: &[u8]) -> std::io::Result<()> {
    to.write_all(&w.to_le_bytes())?;
    to.write_all(&h.to_le_bytes())?;
    to.write_all(pixels)?;
    to.flush()
}

/// Reads the next picture a player sends: width, height, then its pixels.
pub(crate) fn read_picture(from: &mut impl Read) -> std::io::Result<FrameBuffer> {
    let mut number = || {
        let mut bytes = [0; 4];
        from.read_exact(&mut bytes)
            .map(|()| u32::from_le_bytes(bytes))
    };
    let (width, height) = (number()?, number()?);
    let sides = 1..=PICTURE_PX as u32;
    if !sides.contains(&width) || !sides.contains(&height) {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut frame = FrameBuffer::default();
    frame.resize_cleared(width, height, 1.0);
    from.read_exact(&mut frame.pixels_pbgra)?;
    Ok(frame)
}

// ---- Video ----------------------------------------------------------------

/// Hears of errors, on the media engine's own threads.
#[windows::core::implement(IMFMediaEngineNotify)]
struct Notify(Arc<Control>);

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, _: usize, _: u32) -> Result<()> {
        if event == MF_MEDIA_ENGINE_EVENT_ERROR.0 as u32 {
            self.0.change(|s| s.failed = true);
        }
        Ok(())
    }
}

fn draw_video(
    file: &Path,
    device: &ID3D11Device,
    painter: &mut Painter,
    control: &Arc<Control>,
    shown: &mut bool,
) -> Result<()> {
    let media = open_video(file, device, control)?;
    let result = play_frames(&media, device, painter, control, shown);
    let _ = unsafe { media.Shutdown() };
    result
}

fn open_video(
    file: &Path,
    device: &ID3D11Device,
    control: &Arc<Control>,
) -> Result<IMFMediaEngine> {
    let notify: IMFMediaEngineNotify = Notify(control.clone()).into();
    let (mut token, mut manager) = (0, None::<IMFDXGIDeviceManager>);
    let mut attributes = None::<IMFAttributes>;
    unsafe {
        // Only here: decoding a GIF sets up its thread another way.
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager = manager.ok_or_else(Error::empty)?;
        manager.ResetDevice(device, token)?;
        MFCreateAttributes(&mut attributes, 3)?;
        let attributes = attributes.ok_or_else(Error::empty)?;
        attributes.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
        attributes.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &manager)?;
        attributes.SetUINT32(
            &MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT,
            DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32,
        )?;
        let factory: IMFMediaEngineClassFactory =
            CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
        let media = factory.CreateInstance(MF_MEDIA_ENGINE_FORCEMUTE.0 as u32, &attributes)?;
        media.SetLoop(true)?;
        media.SetSource(&BSTR::from(file.to_string_lossy().as_ref()))?;
        media.Play()?;
        Ok(media)
    }
}

/// Paints each new frame of `media` until the shell ends it.
fn play_frames(
    media: &IMFMediaEngine,
    device: &ID3D11Device,
    painter: &mut Painter,
    control: &Control,
    shown: &mut bool,
) -> Result<()> {
    let started = Instant::now();
    let mut picture: Option<(ID3D11Texture2D, ID2D1Bitmap1, RECT)> = None;
    let mut last = None;
    loop {
        let (paused, quit, failed) = {
            let s = control.state();
            (s.paused, s.quit, s.failed)
        };
        if quit {
            return Ok(());
        }
        if failed || (!*shown && started.elapsed() > START_LIMIT) {
            return Err(Error::new(
                windows::Win32::Foundation::E_FAIL,
                "Windows cannot play this file",
            ));
        }
        if paused && *shown {
            unsafe { media.Pause()? };
            if let Some((_, bitmap, _)) = &picture {
                painter.report(bitmap, true)?;
            }
            if !control.wait_while_paused() {
                return Ok(());
            }
            unsafe { media.Play()? };
        }

        let turn = Instant::now();
        // Until the next screen refresh. While the screens are off it can
        // return at once, so make sure that the loop rests.
        if unsafe { DwmFlush() }.is_err() || turn.elapsed() < Duration::from_millis(1) {
            control.wait(Duration::from_millis(15));
        }
        // The time only changes with a new frame.
        let Ok(time) = (unsafe { media.OnVideoStreamTick() }) else {
            continue;
        };
        let ready = MF_MEDIA_ENGINE_READY_HAVE_CURRENT_DATA.0 as u16;
        if last == Some(time) || unsafe { media.GetReadyState() } < ready {
            continue;
        }
        if picture.is_none() {
            picture = Some(video_texture(media, device, painter)?);
        }
        let Some((texture, bitmap, area)) = &picture else {
            continue;
        };
        let texture: IUnknown = texture.cast()?;
        if unsafe { media.TransferVideoFrame(&texture, None, area, None) }.is_err() {
            continue; // Not ready yet; the next one will be.
        }
        last = Some(time);
        painter.paint(bitmap)?;
        if !*shown {
            painter.show();
            *shown = true;
        }
        painter.report(bitmap, false)?;
    }
}

/// The texture frames go into: as big as the video, or as the biggest monitor
/// needs when the video is bigger.
fn video_texture(
    media: &IMFMediaEngine,
    device: &ID3D11Device,
    painter: &Painter,
) -> Result<(ID3D11Texture2D, ID2D1Bitmap1, RECT)> {
    let (mut w, mut h) = (0, 0);
    unsafe { media.GetNativeVideoSize(Some(&mut w), Some(&mut h))? };
    let size = (w.max(1) as f32, h.max(1) as f32);
    let needed = painter
        .surfaces
        .iter()
        .map(|s| {
            let (w, h) = s.screen.size();
            Cover::new(size, (w as f32, h as f32)).scale
        })
        .fold(0.0, f32::max)
        .min(1.0);
    let (w, h) = (
        (size.0 * needed).round() as u32,
        (size.1 * needed).round() as u32,
    );
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        ..Default::default()
    };
    let mut texture = None::<ID3D11Texture2D>;
    unsafe {
        device.CreateTexture2D(&desc, None, Some(&mut texture))?;
        let texture = texture.ok_or_else(Error::empty)?;
        let bitmap = painter.context.CreateBitmapFromDxgiSurface(
            &texture.cast::<IDXGISurface>()?,
            Some(&bitmap_kind(D2D1_BITMAP_OPTIONS_NONE)),
        )?;
        let area = RECT {
            left: 0,
            top: 0,
            right: w as i32,
            bottom: h as i32,
        };
        Ok((texture, bitmap, area))
    }
}

// ---- GIF ------------------------------------------------------------------

/// Media Foundation does not play GIFs, so they are decoded here, one frame
/// at a time.
fn draw_gif(file: &Path, painter: &mut Painter, control: &Control, shown: &mut bool) -> Result<()> {
    let mut bitmap = None::<ID2D1Bitmap1>;
    loop {
        let mut frames = 0;
        let mut result = Ok(());
        let decoded = gif::decode(file, |frame, delay_ms| {
            if result.is_err() || control.state().quit {
                return;
            }
            let due = Instant::now() + Duration::from_millis(u64::from(delay_ms.max(33)));
            result = gif_frame(painter, &mut bitmap, frame);
            *shown |= result.is_ok();
            frames += 1;
            while let Some(left) = due.checked_duration_since(Instant::now()) {
                if control.state().quit {
                    return;
                }
                control.wait(left);
            }
            if control.state().paused {
                if let Some(bitmap) = &bitmap {
                    let _ = painter.report(bitmap, true);
                }
                control.wait_while_paused();
            }
        });
        result?;
        if control.state().quit {
            return Ok(());
        }
        if decoded.is_err() || frames == 0 {
            return Err(Error::new(
                windows::Win32::Foundation::E_FAIL,
                "this GIF cannot be read",
            ));
        }
        if frames == 1 {
            // A still picture: painted once is enough.
            drop(control.changed.wait_while(control.state(), |s| !s.quit));
            return Ok(());
        }
    }
}

fn gif_frame(
    painter: &mut Painter,
    bitmap: &mut Option<ID2D1Bitmap1>,
    frame: &FrameBuffer,
) -> Result<()> {
    let pitch = frame.width * 4;
    let pixels = frame.pixels_pbgra.as_ptr().cast();
    if bitmap.is_none() {
        let size = D2D_SIZE_U {
            width: frame.width,
            height: frame.height,
        };
        let kind = bitmap_kind(D2D1_BITMAP_OPTIONS_NONE);
        *bitmap = Some(unsafe { painter.context.CreateBitmap(size, None, pitch, &kind)? });
    }
    let Some(bitmap) = bitmap else {
        return Ok(());
    };
    unsafe { bitmap.CopyFromMemory(None, pixels, pitch)? };
    painter.paint(bitmap)?;
    if painter.reported.is_none() {
        painter.show();
    }
    painter.report(bitmap, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_back_the_arguments_the_shell_gives() {
        let area = |left, top, right, bottom| RECT {
            left,
            top,
            right,
            bottom,
        };
        let screens = vec![
            Screen {
                monitor: area(0, 0, 2560, 1440),
                opening: area(60, 8, 2552, 1432),
                radius: 16,
            },
            Screen {
                monitor: area(-800, 0, 0, 600),
                opening: area(0, 0, 800, 600),
                radius: 0,
            },
        ];
        assert!(screens[0].has_edges() && !screens[1].has_edges());
        let mut args = vec!["my clip.mp4".to_owned()];
        args.extend(screens.iter().flat_map(|s| s.to_args()));
        let parsed = parse(&args);
        assert_eq!(parsed, Some((PathBuf::from("my clip.mp4"), screens)));
        assert!(parse(&args[..1]).is_none(), "no monitor");
        assert!(parse(&args[..9]).is_none(), "a number missing");
    }

    #[test]
    fn covers_the_monitor_and_cuts_off_evenly() {
        let wide = Cover::new((2000.0, 1000.0), (1000.0, 1000.0));
        assert_eq!((wide.scale, wide.x, wide.y), (1.0, -500.0, 0.0));
        assert_eq!(
            wide.visible_part(1000.0, 1000.0),
            rect(500.0, 0.0, 1500.0, 1000.0)
        );
        let tall = Cover::new((500.0, 1000.0), (1000.0, 1000.0));
        assert_eq!((tall.scale, tall.x, tall.y), (2.0, 0.0, -500.0));
    }

    #[test]
    fn pictures_survive_the_way_to_the_shell() {
        let mut sent = Vec::new();
        write_picture(&mut sent, 2, 1, &[1, 2, 3, 255, 4, 5, 6, 255]).unwrap();
        let mut from = sent.as_slice();
        let read = read_picture(&mut from).unwrap();
        assert_eq!((read.width, read.height), (2, 1));
        assert_eq!(read.pixels_pbgra, [1, 2, 3, 255, 4, 5, 6, 255]);
        assert!(read_picture(&mut from).is_err(), "the player has ended");
        assert!(read_picture(&mut [255u8; 64].as_slice()).is_err());
    }
}
