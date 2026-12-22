//! The playing track (from Windows' media controls), its artwork, and icon
//! decoding.

mod bitmap;
pub mod transport;
pub(crate) use bitmap::{bitmap_dims, decode_icon, dib_bits, frame_from_bitmap};
use std::sync::Arc;
use std::time::Duration;

/// Edge length of a decoded media artwork thumbnail, in pixels (high-resolution).
pub const ICON_PX: u32 = 160;

/// A small premultiplied-BGRA bitmap (media artwork or window icon), drawn rounded.
#[derive(Clone, Debug, PartialEq)]
pub struct ThumbBitmap {
    pub width: u32,
    pub height: u32,
    pub pixels_pbgra: Arc<[u8]>,
}

/// Now-playing media from the System Media Transport Controls.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaInfo {
    pub title: String,
    pub artist: String,
    /// Source app user-model id (e.g. `Spotify.exe`), may be empty.
    pub app: String,
    pub playing: bool,
    /// Decoded artwork thumbnail (premultiplied BGRA), when the source
    /// exposes one. None on decode failure or absent artwork.
    pub thumbnail: Option<ThumbBitmap>,
    pub timeline: Option<MediaTimeline>,
    /// Shuffle on or off; `None` when the player has no shuffle.
    pub shuffle: Option<bool>,
    /// Repeat mode; `None` when the player has no repeat.
    pub repeat: Option<RepeatMode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepeatMode {
    Off,
    Track,
    List,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaTimeline {
    pub position_ms: u64,
    pub duration_ms: u64,
}

impl MediaTimeline {
    fn from_ticks(start: i64, end: i64, position: i64) -> Option<Self> {
        let duration = end.checked_sub(start)?;
        if duration < 10_000 {
            return None;
        }
        let offset = position.saturating_sub(start).clamp(0, duration);
        Some(Self {
            position_ms: (offset / 10_000) as u64,
            duration_ms: (duration / 10_000) as u64,
        })
    }
}

/// The last track (app, title, artist) and its decoded art.
type CachedThumb = ((String, String, String), Option<ThumbBitmap>);

/// Samples the System Media Transport Controls: `Some` for a playing or
/// paused session with a non-empty title/artist. Keeping paused metadata lets
/// the Termielle module remain a real transport control instead of vanishing
/// after the user presses Pause.
pub fn current_media() -> Option<MediaInfo> {
    let _apartment =
        crate::apartment::Apartment::new(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED)
            .ok()?;
    // Keeps the last track's decoded art, so polling the same track does not
    // decode it again.
    static LAST_THUMB: std::sync::Mutex<Option<CachedThumb>> = std::sync::Mutex::new(None);
    let mut last_thumb = LAST_THUMB.lock().ok()?;
    try_current_media(None, &mut last_thumb).ok().flatten()
}

fn try_current_media(
    wic: Option<&windows::Win32::Graphics::Imaging::IWICImagingFactory>,
    last_thumb: &mut Option<CachedThumb>,
) -> windows::core::Result<Option<MediaInfo>> {
    let Some(info) = current_media_inner(wic, last_thumb)? else {
        *last_thumb = None;
        return Ok(None);
    };
    Ok(Some(info))
}

fn current_media_inner(
    wic: Option<&windows::Win32::Graphics::Imaging::IWICImagingFactory>,
    last_thumb: &mut Option<CachedThumb>,
) -> windows::core::Result<Option<MediaInfo>> {
    use windows::Media::Control::{
        GlobalSystemMediaTransportControlsSessionManager as Sessions,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus as Playback,
    };
    let manager = block_async(
        Sessions::RequestAsync()?,
        |op| op.Status(),
        |op| op.GetResults(),
    )?;
    let session = match manager.GetCurrentSession() {
        Ok(session) => session,
        Err(_error) if manager.GetSessions()?.Size()? == 0 => return Ok(None),
        Err(error) => return Err(error),
    };
    let status = session.GetPlaybackInfo()?.PlaybackStatus()?;
    if !matches!(status, Playback::Playing | Playback::Paused) {
        return Ok(None);
    }
    let props = block_async(
        session.TryGetMediaPropertiesAsync()?,
        |op| op.Status(),
        |op| op.GetResults(),
    )?;
    let title = props.Title()?.to_string();
    let artist = props.Artist()?.to_string();
    if title.is_empty() && artist.is_empty() {
        return Ok(None);
    }
    let app = session
        .SourceAppUserModelId()
        .map(|id| id.to_string())
        .unwrap_or_default();
    let thumbnail = match last_thumb {
        // Players often send the track before its artwork, so a track
        // without art is looked at again.
        Some(((source, track, author), Some(cached)))
            if *source == app && *track == title && *author == artist =>
        {
            Some(cached.clone())
        }
        _ => {
            let decoded = decode_media_thumbnail(&props, wic).unwrap_or(None);
            let key = (app.clone(), title.clone(), artist.clone());
            *last_thumb = Some((key, decoded.clone()));
            decoded
        }
    };
    let timeline = session.GetTimelineProperties().ok().and_then(|timeline| {
        MediaTimeline::from_ticks(
            timeline.StartTime().ok()?.Duration,
            timeline.EndTime().ok()?.Duration,
            timeline.Position().ok()?.Duration,
        )
    });
    let (shuffle, repeat) = session.GetPlaybackInfo().map_or((None, None), |info| {
        let controls = info.Controls().ok();
        let shuffle = controls
            .as_ref()
            .is_some_and(|c| c.IsShuffleEnabled().unwrap_or(false))
            .then(|| {
                info.IsShuffleActive()
                    .and_then(|r| r.Value())
                    .unwrap_or(false)
            });
        let repeat = controls
            .as_ref()
            .is_some_and(|c| c.IsRepeatEnabled().unwrap_or(false))
            .then(|| {
                use windows::Media::MediaPlaybackAutoRepeatMode as Mode;
                match info.AutoRepeatMode().and_then(|r| r.Value()) {
                    Ok(Mode::Track) => RepeatMode::Track,
                    Ok(Mode::List) => RepeatMode::List,
                    _ => RepeatMode::Off,
                }
            });
        (shuffle, repeat)
    });
    Ok(Some(MediaInfo {
        title,
        artist,
        app,
        playing: status == Playback::Playing,
        thumbnail,
        timeline,
        shuffle,
        repeat,
    }))
}

/// Blocks a WinRT async operation by polling `Status()` on the worker thread
/// (2.5s budget). There is no blocking `get()` on `IAsyncOperation`, and this
/// must never run on the GUI thread.
pub(crate) fn block_async<T, Op>(
    op: Op,
    status: impl Fn(&Op) -> windows::core::Result<windows_future::AsyncStatus>,
    results: impl FnOnce(&Op) -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    use windows_future::AsyncStatus;
    for _ in 0..50 {
        match status(&op)? {
            AsyncStatus::Completed => return results(&op),
            AsyncStatus::Canceled | AsyncStatus::Error => {
                return Err(windows::core::Error::empty());
            }
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    Err(windows::core::Error::empty())
}

/// Decodes the SMTC artwork thumbnail to a small premultiplied BGRA bitmap.
/// The WinRT random-access stream is bridged to a COM IStream with
/// `CreateStreamOverRandomAccessStream`, then decoded through WIC and
/// scaled to [`ICON_PX`]. Fails soft: any error yields `None`.
fn decode_media_thumbnail(
    props: &windows::Media::Control::GlobalSystemMediaTransportControlsSessionMediaProperties,
    cached_factory: Option<&windows::Win32::Graphics::Imaging::IWICImagingFactory>,
) -> windows::core::Result<Option<ThumbBitmap>> {
    use windows::Win32::Graphics::Imaging::{
        GUID_WICPixelFormat32bppBGRA, WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::System::WinRT::CreateStreamOverRandomAccessStream;

    let stream_ref = props.Thumbnail()?;
    let stream = block_async(
        stream_ref.OpenReadAsync()?,
        |op| op.Status(),
        |op| op.GetResults(),
    )?;

    // Bridge WinRT stream -> COM IStream for WIC.
    let istream: windows::Win32::System::Com::IStream = unsafe {
        CreateStreamOverRandomAccessStream::<_, windows::Win32::System::Com::IStream>(&stream)?
    };

    let owned_factory;
    let factory = match cached_factory {
        Some(f) => f,
        None => {
            owned_factory = unsafe {
                windows::Win32::System::Com::CoCreateInstance(
                    &windows::Win32::Graphics::Imaging::CLSID_WICImagingFactory,
                    None,
                    windows::Win32::System::Com::CLSCTX_INPROC_SERVER,
                )?
            };
            &owned_factory
        }
    };
    let decoder = unsafe {
        factory.CreateDecoderFromStream(
            &istream,
            std::ptr::null(),
            WICDecodeMetadataCacheOnDemand,
        )?
    };
    let frame = unsafe { decoder.GetFrame(0)? };

    let converter = unsafe { factory.CreateFormatConverter()? };
    unsafe {
        converter.Initialize(
            &frame,
            &GUID_WICPixelFormat32bppBGRA,
            windows::Win32::Graphics::Imaging::WICBitmapDitherTypeNone,
            None,
            0.0,
            windows::Win32::Graphics::Imaging::WICBitmapPaletteTypeCustom,
        )?;
    }

    // Scale to the dashboard icon size through WIC (high-quality Fant filter).
    let scaler = unsafe { factory.CreateBitmapScaler()? };
    unsafe {
        scaler.Initialize(
            &converter,
            ICON_PX,
            ICON_PX,
            windows::Win32::Graphics::Imaging::WICBitmapInterpolationModeFant,
        )?;
    }

    let mut pixels = vec![0u8; (ICON_PX * ICON_PX * 4) as usize];
    unsafe {
        scaler.CopyPixels(std::ptr::null(), ICON_PX * 4, &mut pixels)?;
    }
    // WIC gives straight BGRA; force alpha opaque for premultiplied blit.
    for px in pixels.chunks_exact_mut(4) {
        px[3] = 255;
    }

    Ok(Some(ThumbBitmap {
        width: ICON_PX,
        height: ICON_PX,
        pixels_pbgra: pixels.into(),
    }))
}
