//! Caelestia's audio visualiser: bars on the desktop, under every window,
//! that move with what the speakers play. Off unless `shell.json` turns on
//! `background.visualiser`. It runs on its own thread, which captures the
//! output (Windows' loopback capture: it only listens, nothing is recorded or
//! sent), and costs nothing while hidden: the thread then waits, with the
//! capture stopped. With sound silent it stops redrawing once the bars rest.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HINSTANCE, RECT};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, HWND_BOTTOM, MSG, PM_REMOVE, PeekMessageW,
    RegisterClassW, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetWindowPos,
    ShowWindow, TranslateMessage, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use crate::animation::FrameBuffer;
use crate::runtime::layered::present_layered;

const CLASS: PCWSTR = w!("TermielleCaelestiaVisualiser");
/// Samples per analysis; about 43 ms at 48 kHz, enough for the bass.
const FFT_N: usize = 2048;
const FRAME: Duration = Duration::from_millis(33);
/// How often to look for sound while silent and the bars are down.
const REST: Duration = Duration::from_millis(500);
/// How fast bars fall back, per frame.
const DECAY: f32 = 0.88;

/// Where and how to draw, set by the shell thread.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Placement {
    /// Screen pixels the bars may use; they rise from its bottom.
    pub(crate) rect: RECT,
    pub(crate) bars: u16,
    pub(crate) center_gap: f32,
    /// Bar colour, buffer byte order, straight alpha.
    pub(crate) color: [u8; 4],
}

struct Shared {
    /// `None` while hidden.
    target: Mutex<(Option<Placement>, bool /* quit */)>,
    wake: Condvar,
}

pub(crate) struct Visualiser {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Visualiser {
    pub(crate) fn new() -> Self {
        let shared = Arc::new(Shared {
            target: Mutex::new((None, false)),
            wake: Condvar::new(),
        });
        let worker = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("caelestia-visualiser".into())
            .spawn(move || run(&worker))
            .ok();
        Self { shared, thread }
    }

    /// Shows the bars in `placement`, or hides them with `None`.
    pub(crate) fn set(&self, placement: Option<Placement>) {
        let Ok(mut t) = self.shared.target.lock() else {
            return;
        };
        if t.0 != placement {
            t.0 = placement;
            self.shared.wake.notify_all();
        }
    }
}

impl Drop for Visualiser {
    fn drop(&mut self) {
        if let Ok(mut t) = self.shared.target.lock() {
            t.1 = true;
            self.shared.wake.notify_all();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(shared: &Shared) {
    // Placements are in physical pixels; without this the window would be
    // scaled by the display's DPI.
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    if let Some(window) = Window::new() {
        let mut capture: Option<Capture> = None;
        let mut analyser = Analyser::default();
        let mut frame = FrameBuffer::default();
        let mut shown = false;
        loop {
            let placement = {
                let Ok(mut t) = shared.target.lock() else {
                    break;
                };
                // Hidden: stop listening and wait, without waking.
                while t.0.is_none() && !t.1 {
                    if shown {
                        unsafe {
                            let _ = ShowWindow(window.0, SW_HIDE);
                        }
                        shown = false;
                        frame = FrameBuffer::default();
                    }
                    capture = None;
                    analyser = Analyser::default();
                    t = match shared.wake.wait(t) {
                        Ok(t) => t,
                        Err(_) => return,
                    };
                }
                if t.1 {
                    break;
                }
                t.0
            };
            let Some(p) = placement else { continue };
            let started = Instant::now();
            window.pump();
            if capture.is_none() {
                capture = Capture::start().ok();
            }
            let fresh = capture
                .as_mut()
                .map(|c| c.read(&mut analyser.samples))
                .unwrap_or(Err(()));
            if fresh.is_err() {
                // The output device went away or changed; start again.
                capture = None;
            }
            let changed = analyser.step(p.bars, capture.as_ref().map_or(48_000, |c| c.rate));
            if changed || !shown {
                draw(&mut frame, &p, &analyser.values);
                let origin = (p.rect.left, p.rect.top);
                let _ = present_layered(window.0, &frame, origin, 255);
                if !shown {
                    unsafe {
                        let _ = SetWindowPos(
                            window.0,
                            Some(HWND_BOTTOM),
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                        );
                        crate::live_wallpaper::keep_under(window.0);
                    }
                    shown = true;
                }
            }
            // At rest (silence and the bars down), check far less often.
            let period = if analyser.resting() { REST } else { FRAME };
            std::thread::sleep(period.saturating_sub(started.elapsed()));
        }
        drop(capture);
    }
    if com {
        unsafe { CoUninitialize() };
    }
}

/// A click-through window under every other one, owned by this thread.
struct Window(windows::Win32::Foundation::HWND);

impl Window {
    fn new() -> Option<Self> {
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None).ok()?.into() };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(super::desktop_clock::clock_wndproc),
            hInstance: instance,
            lpszClassName: CLASS,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                CLASS,
                w!(""),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(instance),
                None,
            )
        }
        .ok()?;
        crate::win_util::mark_shell_overlay(hwnd);
        Some(Self(hwnd))
    }

    fn pump(&self) {
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

/// Loopback capture of the default output: what the speakers play.
struct Capture {
    client: IAudioClient,
    reader: IAudioCaptureClient,
    channels: usize,
    float: bool,
    rate: u32,
}

impl Capture {
    fn start() -> windows::core::Result<Self> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let format = client.GetMixFormat()?;
            let f = format.read_unaligned();
            let result = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                2_000_000,
                0,
                format,
                None,
            );
            CoTaskMemFree(Some(format.cast()));
            result?;
            let reader: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Self {
                client,
                reader,
                channels: usize::from(f.nChannels.max(1)),
                // The shared-mode mix format is 32-bit float on current
                // Windows; 16-bit integer is read too.
                float: f.wBitsPerSample == 32,
                rate: f.nSamplesPerSec.max(8_000),
            })
        }
    }

    /// Appends what arrived since the last call, mixed to mono, keeping the
    /// newest `FFT_N` samples.
    fn read(&mut self, out: &mut Vec<f32>) -> Result<(), ()> {
        loop {
            let size = unsafe { self.reader.GetNextPacketSize() }.map_err(|_| ())?;
            if size == 0 {
                break;
            }
            let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
            unsafe {
                self.reader
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
            }
            .map_err(|_| ())?;
            let count = frames as usize * self.channels;
            let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null();
            for i in 0..frames as usize {
                let mut sum = 0.0f32;
                if !silent {
                    for c in 0..self.channels {
                        let at = i * self.channels + c;
                        debug_assert!(at < count);
                        sum += unsafe {
                            if self.float {
                                *data.cast::<f32>().add(at)
                            } else {
                                f32::from(*data.cast::<i16>().add(at)) / 32_768.0
                            }
                        };
                    }
                }
                out.push(sum / self.channels as f32);
            }
            unsafe { self.reader.ReleaseBuffer(frames) }.map_err(|_| ())?;
        }
        if out.len() > FFT_N {
            out.drain(..out.len() - FFT_N);
        }
        Ok(())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

/// Turns the newest samples into bar heights, 0 to 1.
#[derive(Default)]
struct Analyser {
    samples: Vec<f32>,
    values: Vec<f32>,
    /// When the samples last changed; silence leaves them unchanged.
    stale_frames: u32,
    last_len_sum: f32,
}

impl Analyser {
    /// Updates `values`; true when they changed enough to redraw.
    fn step(&mut self, bars: u16, rate: u32) -> bool {
        let half = usize::from(bars.max(2)) / 2;
        if self.values.len() != half {
            self.values = vec![0.0; half];
        }
        // No new packets means silence: let the bars fall.
        let sum: f32 = self.samples.iter().rev().take(64).map(|s| s.abs()).sum();
        let fresh = (sum - self.last_len_sum).abs() > f32::EPSILON;
        self.last_len_sum = sum;
        self.stale_frames = if fresh {
            0
        } else {
            self.stale_frames.saturating_add(1)
        };
        let target = if self.stale_frames > 3 || self.samples.len() < FFT_N {
            vec![0.0; half]
        } else {
            bands(&self.samples, half, rate)
        };
        let mut changed = false;
        for (v, t) in self.values.iter_mut().zip(target) {
            let next = if t > *v { t } else { *v * DECAY };
            let next = if next < 0.004 { 0.0 } else { next };
            changed |= (next - *v).abs() > 0.002;
            *v = next;
        }
        changed
    }

    fn resting(&self) -> bool {
        self.stale_frames > 3 && self.values.iter().all(|v| *v == 0.0)
    }
}

/// `count` log-spaced frequency bands from 40 Hz to 12 kHz, as levels.
fn bands(samples: &[f32], count: usize, rate: u32) -> Vec<f32> {
    let n = FFT_N.min(samples.len());
    let mut re: Vec<f32> = samples[samples.len() - n..]
        .iter()
        .enumerate()
        // Hann window, so the edges of the slice don't ring.
        .map(|(i, s)| s * (0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / (n - 1) as f32).cos()))
        .collect();
    let mut im = vec![0.0f32; n];
    fft(&mut re, &mut im);
    let bin_hz = rate as f32 / n as f32;
    let (lo, hi) = (40.0f32, 12_000.0f32.min(rate as f32 / 2.0));
    (0..count)
        .map(|b| {
            let f0 = lo * (hi / lo).powf(b as f32 / count as f32);
            let f1 = lo * (hi / lo).powf((b + 1) as f32 / count as f32);
            let (k0, k1) = (
                (f0 / bin_hz) as usize,
                ((f1 / bin_hz) as usize).max((f0 / bin_hz) as usize + 1),
            );
            let peak = (k0..k1.min(n / 2))
                .map(|k| (re[k] * re[k] + im[k] * im[k]).sqrt())
                .fold(0.0f32, f32::max);
            // Amplitude to dB, then 60 dB of range onto 0..1.
            let db = 20.0 * (peak * 4.0 / n as f32 + 1e-9).log10();
            ((db + 60.0) / 60.0).clamp(0.0, 1.0)
        })
        .collect()
}

/// In-place radix-2 FFT; `re.len()` must be a power of two.
fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let angle = -std::f32::consts::TAU / len as f32;
        let (wr, wi) = (angle.cos(), angle.sin());
        for start in (0..n).step_by(len) {
            let (mut cr, mut ci) = (1.0f32, 0.0f32);
            for k in 0..len / 2 {
                let (a, b) = (start + k, start + k + len / 2);
                let (tr, ti) = (re[b] * cr - im[b] * ci, re[b] * ci + im[b] * cr);
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
                (cr, ci) = (cr * wr - ci * wi, cr * wi + ci * wr);
            }
        }
        len <<= 1;
    }
}

/// Mirrored bars from the middle outwards, low notes nearest the gap.
fn draw(frame: &mut FrameBuffer, p: &Placement, values: &[f32]) {
    let w = (p.rect.right - p.rect.left).max(1) as u32;
    let h = (p.rect.bottom - p.rect.top).max(1) as u32;
    if frame.width != w || frame.height != h {
        frame.resize_cleared(w, h, 1.0);
    } else {
        frame.pixels_pbgra.fill(0);
    }
    let count = values.len().max(1);
    let gap = (w as f32 * p.center_gap.clamp(0.0, 0.9)) as u32;
    let side = (w.saturating_sub(gap)) / 2;
    let slot = (side / count as u32).max(1);
    let bar_w = (slot * 3 / 4).max(1);
    let a = u32::from(p.color[3]) * 7 / 10;
    let px = [
        (u32::from(p.color[0]) * a / 255) as u8,
        (u32::from(p.color[1]) * a / 255) as u8,
        (u32::from(p.color[2]) * a / 255) as u8,
        a as u8,
    ];
    let center = w / 2;
    for (i, v) in values.iter().enumerate() {
        let bar_h = (v * h as f32) as u32;
        if bar_h == 0 {
            continue;
        }
        let offset = gap / 2 + i as u32 * slot + (slot - bar_w) / 2;
        for x0 in [center + offset, center.saturating_sub(offset + bar_w)] {
            fill(frame, x0, h - bar_h, bar_w, bar_h, px);
        }
    }
}

fn fill(frame: &mut FrameBuffer, x: u32, y: u32, w: u32, h: u32, px: [u8; 4]) {
    let (fw, fh) = (frame.width, frame.height);
    for row in y.min(fh)..(y + h).min(fh) {
        let start = ((row * fw + x.min(fw)) * 4) as usize;
        let end = ((row * fw + (x + w).min(fw)) * 4) as usize;
        for chunk in frame.pixels_pbgra[start..end].chunks_exact_mut(4) {
            chunk.copy_from_slice(&px);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pure_tone_lights_the_band_holding_its_frequency() {
        let rate = 48_000;
        let tone: Vec<f32> = (0..FFT_N)
            .map(|i| (std::f32::consts::TAU * 1_000.0 * i as f32 / rate as f32).sin() * 0.5)
            .collect();
        let levels = bands(&tone, 30, rate);
        let loudest = levels
            .iter()
            .enumerate()
            .fold((0, 0.0f32), |m, (i, v)| if *v > m.1 { (i, *v) } else { m })
            .0;
        // 1 kHz on a 40 Hz..12 kHz log scale sits a little past the middle.
        let expected = ((1_000.0f32 / 40.0).ln() / (12_000.0f32 / 40.0).ln() * 30.0) as usize;
        assert!(
            loudest.abs_diff(expected) <= 1,
            "loudest band {loudest}, expected {expected}: {levels:?}"
        );
        assert!(levels[0] < levels[loudest] * 0.5, "bass band stays low");
        let silence = bands(&vec![0.0; FFT_N], 30, rate);
        assert!(silence.iter().all(|v| *v == 0.0));
    }

    #[test]
    fn bars_mirror_around_the_gap_and_rise_from_the_bottom() {
        let p = Placement {
            rect: RECT {
                left: 0,
                top: 0,
                right: 200,
                bottom: 50,
            },
            bars: 4,
            center_gap: 0.2,
            color: [255, 0, 0, 255],
        };
        let mut frame = FrameBuffer::default();
        draw(&mut frame, &p, &[1.0, 0.0]);
        let lit = |x: u32, y: u32| frame.pixels_pbgra[((y * 200 + x) * 4 + 3) as usize] > 0;
        // The full first bar on each side of the 40 px gap, nothing in it.
        assert!(lit(125, 49) && lit(125, 0));
        assert!(lit(74, 49));
        assert!(!lit(100, 49));
        // The silent second bar draws nothing.
        assert!(!lit(165, 49));
    }
}
