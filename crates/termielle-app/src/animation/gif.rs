//! The [`FrameBuffer`] everything draws into, and GIF decoding through the
//! Windows Imaging Component.

use std::path::Path;

use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapDecoder,
    IWICBitmapFrameDecode, IWICFormatConverter, IWICImagingFactory, IWICMetadataQueryReader,
    WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::System::Variant::{VT_UI1, VT_UI2};
use windows::core::{PCWSTR, w};

/// How a frame's rectangle is cleared after it is displayed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Disposal {
    Keep,
    Background,
    Previous,
}

/// The region a frame occupied on the logical screen.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Rect {
    left: u32,
    top: u32,
    width: u32,
    height: u32,
}

/// Why a frame could not be decoded.
///
/// Variants carry no path or payload, so a log line cannot leak
/// anything about the animation that failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum AnimationError {
    #[error("could not read the animation file")]
    ReadFailed,
    #[error("the animation contains no frames")]
    Empty,
    #[error("the animation is not a supported image")]
    Unsupported,
    #[error("image decoding failed with code {0}")]
    Win32(u32),
}

/// One composited frame in premultiplied BGRA, ready for a layered window.
///
/// `scale` is the physical pixels per logical pixel the frame was authored
/// at: paint operations interpret their coordinates as logical units and
/// scale them by this factor, so layout code always reads in design units
/// while the raster lands at device resolution. Decoded asset pixels and
/// icon caches are device data used only as blit *sources*, so they carry
/// the neutral `1.0`.
#[derive(Clone, Debug, PartialEq)]
pub struct FrameBuffer {
    pub width: u32,
    pub height: u32,
    pub pixels_pbgra: Vec<u8>,
    pub scale: f32,
}

impl FrameBuffer {
    /// Resizes the canvas to `width` x `height` device pixels at `scale` and
    /// clears it to fully transparent.
    ///
    /// The pixel buffer's allocation survives a resize to the same size, so a
    /// canvas that is repainted every frame stops paying for an allocation
    /// (and the page faults that come with a fresh multi-megabyte mapping)
    /// on every one of those frames.
    pub fn resize_cleared(&mut self, width: u32, height: u32, scale: f32) {
        let bytes = (width as usize)
            .checked_mul(height as usize)
            .and_then(|count| count.checked_mul(4))
            .unwrap_or_default();
        self.width = width;
        self.height = height;
        self.scale = scale;
        self.pixels_pbgra.clear();
        self.pixels_pbgra.resize(bytes, 0);
    }
}

impl Default for FrameBuffer {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            pixels_pbgra: Vec::new(),
            scale: 1.0,
        }
    }
}

/// Decodes the animation at `path`, handing each composited frame and its
/// delay in milliseconds to `on_frame`.
///
/// Only the current frame is held. COM is initialized for this thread while
/// decoding, so call it from a thread that has no other use for COM.
pub fn decode(
    path: &Path,
    mut on_frame: impl FnMut(&FrameBuffer, u32),
) -> Result<(), AnimationError> {
    // First, so it is dropped last: every COM object must be gone by then.
    let _com = ComInitialized::initialize()?;
    // Outlives the stream, which reads from it without copying.
    let bytes = std::fs::read(path).map_err(|_| AnimationError::ReadFailed)?;
    let factory: IWICImagingFactory =
        unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
            .map_err(win32)?;
    let stream = unsafe { factory.CreateStream() }.map_err(win32)?;
    unsafe { stream.InitializeFromMemory(&bytes) }.map_err(win32)?;
    let decoder = unsafe {
        factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
    }
    .map_err(win32)?;
    let frame_count = unsafe { decoder.GetFrameCount() }.map_err(win32)?;
    if frame_count == 0 {
        return Err(AnimationError::Empty);
    }
    let (width, height) = logical_screen_size(&decoder)?;
    if width > 4096 || height > 4096 {
        return Err(AnimationError::Unsupported);
    }

    let mut canvas = FrameBuffer::default();
    canvas.resize_cleared(width, height, 1.0);
    let mut saved = Vec::new();
    for index in 0..frame_count {
        let frame = unsafe { decoder.GetFrame(index) }.map_err(win32)?;
        let (width, height) = frame_size(&frame)?;
        let (left, top, delay_hundredths, disposal) = frame_metadata(&frame)?;
        if disposal == Disposal::Previous {
            saved.clone_from(&canvas.pixels_pbgra);
        }
        composite(&mut canvas, &convert(&factory, &frame)?, left, top);
        on_frame(&canvas, clamp_delay(delay_hundredths));
        match disposal {
            Disposal::Background => clear_rect(
                &mut canvas,
                Rect {
                    left,
                    top,
                    width,
                    height,
                },
            ),
            Disposal::Previous => canvas.pixels_pbgra.copy_from_slice(&saved),
            Disposal::Keep => {}
        }
    }
    Ok(())
}

/// Converts one decoded frame to premultiplied BGRA at its native size.
fn convert(
    factory: &IWICImagingFactory,
    frame: &IWICBitmapFrameDecode,
) -> Result<FrameBuffer, AnimationError> {
    let converter: IWICFormatConverter =
        unsafe { factory.CreateFormatConverter() }.map_err(win32)?;
    unsafe {
        converter.Initialize(
            frame,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
    }
    .map_err(win32)?;

    let mut width = 0;
    let mut height = 0;
    unsafe { converter.GetSize(&mut width, &mut height) }.map_err(win32)?;
    if width > 4096 || height > 4096 {
        return Err(AnimationError::Unsupported);
    }

    let stride_usize = (width as usize)
        .checked_mul(4)
        .ok_or(AnimationError::Unsupported)?;
    let total_bytes = stride_usize
        .checked_mul(height as usize)
        .ok_or(AnimationError::Unsupported)?;
    let stride = u32::try_from(stride_usize).map_err(|_| AnimationError::Unsupported)?;
    let mut pixels = vec![0u8; total_bytes];
    unsafe { converter.CopyPixels(std::ptr::null(), stride, &mut pixels) }.map_err(win32)?;

    Ok(FrameBuffer {
        width,
        height,
        pixels_pbgra: pixels,
        scale: 1.0,
    })
}

/// RAII for one `CoInitializeEx`/`CoUninitialize` pair.
struct ComInitialized;

impl ComInitialized {
    fn initialize() -> Result<Self, AnimationError> {
        // SAFETY: standard apartment init with no reserved pointer.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        hr.ok()
            .map_err(|error| AnimationError::Win32(win32_code(&error)))?;
        Ok(Self)
    }
}

impl Drop for ComInitialized {
    fn drop(&mut self) {
        // SAFETY: balances the matching `CoInitializeEx` from `initialize`.
        unsafe { CoUninitialize() };
    }
}

/// The logical screen size from GIF metadata, falling back to the first
/// frame's dimensions when the metadata is absent.
fn logical_screen_size(decoder: &IWICBitmapDecoder) -> Result<(u32, u32), AnimationError> {
    if let Ok(reader) = unsafe { decoder.GetMetadataQueryReader() } {
        if let (Some(width), Some(height)) = (
            prop_u16(&reader, w!("/logscrdesc/Width")),
            prop_u16(&reader, w!("/logscrdesc/Height")),
        ) {
            if width > 0 && height > 0 {
                return Ok((width as u32, height as u32));
            }
        }
    }

    let first = unsafe { decoder.GetFrame(0) }.map_err(win32)?;
    let (width, height) = frame_size(&first)?;
    if width == 0 || height == 0 {
        return Err(AnimationError::Unsupported);
    }
    Ok((width, height))
}

/// The decoded size of one frame.
fn frame_size(frame: &IWICBitmapFrameDecode) -> Result<(u32, u32), AnimationError> {
    let mut width = 0;
    let mut height = 0;
    unsafe { frame.GetSize(&mut width, &mut height) }.map_err(win32)?;
    Ok((width, height))
}

/// Reads a frame's offset, delay, and disposal metadata, defaulting every
/// missing property to its neutral value.
fn frame_metadata(
    frame: &IWICBitmapFrameDecode,
) -> Result<(u32, u32, u32, Disposal), AnimationError> {
    let query = unsafe { frame.GetMetadataQueryReader() };
    let Ok(reader) = query else {
        return Ok((0, 0, 0, Disposal::Keep));
    };

    let left = prop_u16(&reader, w!("/imgdesc/Left")).unwrap_or(0) as u32;
    let top = prop_u16(&reader, w!("/imgdesc/Top")).unwrap_or(0) as u32;
    let delay_hundredths = prop_u16(&reader, w!("/grctlext/Delay")).unwrap_or(0) as u32;
    let disposal = match prop_u8(&reader, w!("/grctlext/Disposal")).unwrap_or(0) {
        2 => Disposal::Background,
        3 => Disposal::Previous,
        _ => Disposal::Keep,
    };

    Ok((left, top, delay_hundredths, disposal))
}

/// Reads a `VT_UI2` metadata property, or `None` when absent or mistyped.
fn prop_u16(reader: &IWICMetadataQueryReader, name: PCWSTR) -> Option<u16> {
    let mut value = PROPVARIANT::default();
    // SAFETY: `value` is a live out-parameter exactly as long as `PROPVARIANT`,
    // and the union reads below only happen after `vt` confirms the member.
    unsafe {
        if reader.GetMetadataByName(name, &mut value).is_err() {
            return None;
        }
        if value.Anonymous.Anonymous.vt != VT_UI2 {
            return None;
        }
        Some(value.Anonymous.Anonymous.Anonymous.uiVal)
    }
}

/// Reads a `VT_UI1` metadata property, or `None` when absent or mistyped.
fn prop_u8(reader: &IWICMetadataQueryReader, name: PCWSTR) -> Option<u8> {
    let mut value = PROPVARIANT::default();
    // SAFETY: as `prop_u16`: the out-parameter is live and `vt` gates the read.
    unsafe {
        if reader.GetMetadataByName(name, &mut value).is_err() {
            return None;
        }
        if value.Anonymous.Anonymous.vt != VT_UI1 {
            return None;
        }
        Some(value.Anonymous.Anonymous.Anonymous.bVal)
    }
}

/// Delays are GIF hundredths of a second; missing or zero delays clamp to 20 ms.
fn clamp_delay(delay_hundredths: u32) -> u32 {
    if delay_hundredths == 0 {
        20
    } else {
        delay_hundredths * 10
    }
}

/// Draws one premultiplied-BGRA frame over the canvas at its offset.
fn composite(canvas: &mut FrameBuffer, frame: &FrameBuffer, left: u32, top: u32) {
    for y in 0..frame.height {
        for x in 0..frame.width {
            let cx = left + x;
            let cy = top + y;
            if cx >= canvas.width || cy >= canvas.height {
                continue;
            }
            let source = ((y * frame.width + x) * 4) as usize;
            let dest = ((cy * canvas.width + cx) * 4) as usize;
            let alpha = frame.pixels_pbgra[source + 3] as u32;
            let inverse = 255 - alpha;
            canvas.pixels_pbgra[dest] = (frame.pixels_pbgra[source] as u32
                + canvas.pixels_pbgra[dest] as u32 * inverse / 255)
                as u8;
            canvas.pixels_pbgra[dest + 1] = (frame.pixels_pbgra[source + 1] as u32
                + canvas.pixels_pbgra[dest + 1] as u32 * inverse / 255)
                as u8;
            canvas.pixels_pbgra[dest + 2] = (frame.pixels_pbgra[source + 2] as u32
                + canvas.pixels_pbgra[dest + 2] as u32 * inverse / 255)
                as u8;
            canvas.pixels_pbgra[dest + 3] =
                (alpha + canvas.pixels_pbgra[dest + 3] as u32 * inverse / 255) as u8;
        }
    }
}

/// Zeroes one rectangle of the canvas.
fn clear_rect(canvas: &mut FrameBuffer, rect: Rect) {
    for y in rect.top..(rect.top + rect.height).min(canvas.height) {
        for x in rect.left..(rect.left + rect.width).min(canvas.width) {
            let dest = ((y * canvas.width + x) * 4) as usize;
            canvas.pixels_pbgra[dest..dest + 4].fill(0);
        }
    }
}

/// Extracts the numeric Win32 HRESULT from a `windows` error.
fn win32_code(error: &windows::core::Error) -> u32 {
    error.code().0 as u32
}

fn win32(error: windows::core::Error) -> AnimationError {
    AnimationError::Win32(win32_code(&error))
}
