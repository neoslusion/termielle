//! Caelestia-style dynamic Material You palette extracted from the desktop wallpaper
//! using OKLCH perceptual color space and Windows Imaging Component (WIC).

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED,
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::UI::Shell::{DWPOS_FILL, DesktopWallpaper, IDesktopWallpaper};
use windows::Win32::UI::WindowsAndMessaging::{
    SPI_GETDESKWALLPAPER, SPI_SETDESKWALLPAPER, SPIF_SENDCHANGE, SPIF_UPDATEINIFILE,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};
use windows::core::{HSTRING, PCWSTR, w};

/// Full Material You / Caelestia tonal scheme (BGRA `[b, g, r, a]`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaelestiaScheme {
    pub bar_tint: [u8; 4],
    pub surface: [u8; 4],
    pub raised: [u8; 4],
    pub border: [u8; 4],
    pub hover_border: [u8; 4],
    pub primary: [u8; 4],
    pub secondary: [u8; 4],
    pub accent: [u8; 4],
    pub accent_secondary: [u8; 4],
    pub selection: [u8; 4],
    pub on_accent: [u8; 4],
    pub danger: [u8; 4],
    pub on_danger: [u8; 4],
}

impl Default for CaelestiaScheme {
    fn default() -> Self {
        // Fallback: Caelestia signature soft periwinkle-violet (hue ~268 deg).
        scheme_from_hue(268.0, false)
    }
}

struct CachedScheme {
    path: Option<PathBuf>,
    modified: Option<SystemTime>,
    light: bool,
    scheme: CaelestiaScheme,
}

static CACHE: OnceLock<Mutex<Option<CachedScheme>>> = OnceLock::new();
static SCHEME_OVERRIDE: OnceLock<Mutex<Option<CaelestiaScheme>>> = OnceLock::new();
static NAMED_SCHEME: OnceLock<Mutex<Option<CaelestiaScheme>>> = OnceLock::new();

impl From<termielle_wm::dotfiles::ImportedScheme> for CaelestiaScheme {
    fn from(s: termielle_wm::dotfiles::ImportedScheme) -> Self {
        Self {
            bar_tint: s.bar_tint,
            surface: s.surface,
            raised: s.raised,
            border: s.border,
            hover_border: s.hover_border,
            primary: s.primary,
            secondary: s.secondary,
            accent: s.accent,
            accent_secondary: s.accent_secondary,
            selection: s.selection,
            on_accent: s.on_accent,
            danger: s.danger,
            on_danger: s.on_danger,
        }
    }
}

/// Installs or clears an explicit Caelestia `scheme.json` color override.
pub fn set_scheme_override(scheme: Option<CaelestiaScheme>) {
    let lock = SCHEME_OVERRIDE.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = scheme;
    }
}

/// Selects a built-in Caelestia scheme preset by name (e.g. `"catppuccin-mocha"`,
/// `"tokyonight"`, `"caelestia"`), or clears it for `"dynamic"` / `None`.
pub fn set_named_scheme(name: Option<&str>) -> bool {
    let lock = NAMED_SCHEME.get_or_init(|| Mutex::new(None));
    let resolved = match name.map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(n) if n.eq_ignore_ascii_case("dynamic") || n.eq_ignore_ascii_case("auto") => None,
        Some(n) => {
            let Some(preset) = termielle_wm::schemes::find_preset(n) else {
                return false;
            };
            Some(CaelestiaScheme::from(preset.scheme))
        }
    };
    if let Ok(mut guard) = lock.lock() {
        *guard = resolved;
    }
    true
}

/// Returns the cached dynamic Caelestia scheme, checking in order:
/// 1. Explicit built-in scheme preset (`wm.scheme` / `--ctl scheme <name>`)
/// 2. Imported `scheme.json` override
/// 3. Dynamic OKLCH palette extracted from the Windows desktop wallpaper
pub fn current_scheme(light: bool) -> CaelestiaScheme {
    if let Some(lock) = NAMED_SCHEME.get() {
        if let Ok(guard) = lock.lock() {
            if let Some(named) = *guard {
                return named;
            }
        }
    }
    if let Some(lock) = SCHEME_OVERRIDE.get() {
        if let Ok(guard) = lock.lock() {
            if let Some(override_scheme) = *guard {
                return override_scheme;
            }
        }
    }
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = lock.lock() {
        if let Some(cached) = guard.as_ref() {
            if cached.light == light {
                return cached.scheme;
            }
        }
    }
    refresh_scheme(light)
}

/// Re-checks the Windows desktop wallpaper and regenerates the OKLCH scheme if
/// the wallpaper file or light/dark preference changed.
pub fn refresh_scheme(light: bool) -> CaelestiaScheme {
    let path = current_wallpaper_path();
    let modified = path
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| m.modified().ok());

    let lock = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = lock.lock() {
        if let Some(cached) = guard.as_ref() {
            if cached.light == light && cached.path == path && cached.modified == modified {
                return cached.scheme;
            }
        }
    }

    let hue = path
        .as_ref()
        .and_then(|p| sample_wallpaper_bgra(p))
        .and_then(|pixels| extract_dominant_hue(&pixels))
        .unwrap_or(268.0);
    let scheme = scheme_from_hue(hue, light);

    if let Ok(mut guard) = lock.lock() {
        *guard = Some(CachedScheme {
            path,
            modified,
            light,
            scheme,
        });
    }
    scheme
}

/// Invalidates the cached wallpaper scheme so the next call re-reads from disk.
pub fn invalidate_cache() {
    if let Some(lock) = CACHE.get() {
        if let Ok(mut guard) = lock.lock() {
            *guard = None;
        }
    }
}

struct ComInitGuard(bool);

impl ComInitGuard {
    fn enter() -> Self {
        let ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
        Self(ok)
    }
}

impl Drop for ComInitGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn desktop_wallpaper() -> Option<(ComInitGuard, IDesktopWallpaper)> {
    let guard = ComInitGuard::enter();
    let wall: IDesktopWallpaper =
        unsafe { CoCreateInstance(&DesktopWallpaper, None, CLSCTX_ALL) }.ok()?;
    Some((guard, wall))
}

pub(crate) fn current_wallpaper_path() -> Option<PathBuf> {
    if let Some((_guard, wall)) = desktop_wallpaper() {
        if let Ok(raw) = unsafe { wall.GetWallpaper(PCWSTR::null()) } {
            let text = unsafe { raw.to_string() }.unwrap_or_default();
            unsafe { CoTaskMemFree(Some(raw.0.cast())) };
            if !text.is_empty() {
                let path = PathBuf::from(text);
                if path.exists() {
                    return Some(path);
                }
            }
        }
    }
    let mut buf = [0u16; 1024];
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETDESKWALLPAPER,
            buf.len() as u32,
            Some(buf.as_mut_ptr().cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok();
    if !ok {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    if len == 0 {
        return None;
    }
    let path = PathBuf::from(String::from_utf16_lossy(&buf[..len]));
    path.exists().then_some(path)
}

/// Whether Windows shows the desktop wallpaper with its "Fill" fit, queried
/// via `IDesktopWallpaper::GetPosition` with a registry fallback.
pub(crate) fn wallpaper_is_fill() -> bool {
    if let Some((_guard, wall)) = desktop_wallpaper() {
        if let Ok(pos) = unsafe { wall.GetPosition() } {
            return pos == DWPOS_FILL;
        }
    }
    let mut value = [0u16; 8];
    let mut bytes = size_of_val(&value) as u32;
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Control Panel\Desktop"),
            w!("WallpaperStyle"),
            RRF_RT_REG_SZ,
            None,
            Some(value.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    read.is_ok() && String::from_utf16_lossy(&value).trim_end_matches('\0') == "10"
}

/// Sets the desktop wallpaper via `IDesktopWallpaper::SetWallpaper`, falling
/// back to `SystemParametersInfoW(SPI_SETDESKWALLPAPER)` if COM is unavailable.
pub(crate) fn set_desktop_wallpaper(image: &std::path::Path) -> windows::core::Result<()> {
    if let Some((_guard, wall)) = desktop_wallpaper() {
        let wide = HSTRING::from(image.as_os_str());
        if unsafe { wall.SetWallpaper(PCWSTR::null(), &wide) }.is_ok() {
            return Ok(());
        }
    }
    use std::os::windows::ffi::OsStrExt;
    let mut wide: Vec<u16> = image.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        SystemParametersInfoW(
            SPI_SETDESKWALLPAPER,
            0,
            Some(wide.as_mut_ptr().cast()),
            SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
        )
    }
}

/// Uses Windows Imaging Component (WIC) to decode any wallpaper format (JPEG/PNG/BMP/WebP)
/// into a tiny 48x48 BGRA sample buffer.
fn sample_wallpaper_bgra(path: &std::path::Path) -> Option<Vec<u8>> {
    decode_scaled(path, |_, _| (48, 48)).map(|(_, _, pixels)| pixels)
}

/// Decodes the image at `path` to BGRA at the size `fit` gives for the
/// image's own size. Returns that size and the pixels.
pub(crate) fn decode_scaled(
    path: &std::path::Path,
    fit: impl FnOnce(u32, u32) -> (u32, u32),
) -> Option<(u32, u32, Vec<u8>)> {
    let wide: Vec<u16> = path
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let factory: IWICImagingFactory =
        unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()? };
    let decoder = unsafe {
        factory
            .CreateDecoderFromFilename(
                PCWSTR(wide.as_ptr()),
                None,
                windows::Win32::Foundation::GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .ok()?
    };
    let frame = unsafe { decoder.GetFrame(0).ok()? };
    let scaler = unsafe { factory.CreateBitmapScaler().ok()? };
    let (mut iw, mut ih) = (0, 0);
    unsafe { frame.GetSize(&mut iw, &mut ih).ok()? };
    if iw == 0 || ih == 0 {
        return None;
    }
    let (width, height) = fit(iw, ih);
    unsafe {
        scaler
            .Initialize(&frame, width, height, WICBitmapInterpolationModeFant)
            .ok()?;
    }
    let converter = unsafe { factory.CreateFormatConverter().ok()? };
    unsafe {
        converter
            .Initialize(
                &scaler,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
    }
    let stride = width * 4;
    let mut pixels = vec![0u8; stride as usize * height as usize];
    unsafe {
        converter
            .CopyPixels(std::ptr::null(), stride, &mut pixels)
            .ok()?;
    }
    Some((width, height, pixels))
}

/// Extracts the most vibrant dominant hue (degrees 0..360) from BGRA pixels using
/// chroma-weighted circular histogramming in OKLCH space.
pub fn extract_dominant_hue(bgra_pixels: &[u8]) -> Option<f32> {
    const BINS: usize = 36; // 10-degree hue buckets
    let mut bin_weight = [0.0f32; BINS];
    let mut bin_sin = [0.0f32; BINS];
    let mut bin_cos = [0.0f32; BINS];

    for px in bgra_pixels.chunks_exact(4) {
        let r = srgb_to_linear(f32::from(px[2]) / 255.0);
        let g = srgb_to_linear(f32::from(px[1]) / 255.0);
        let b = srgb_to_linear(f32::from(px[0]) / 255.0);
        let (l, c, h_deg) = linear_srgb_to_oklch(r, g, b);
        // Ignore near-black, near-white, and neutral gray pixels.
        if c < 0.035 || !(0.12..=0.92).contains(&l) {
            continue;
        }
        // Favor saturated, mid-tone pixels (Material You scoring spirit).
        let mid_bonus = 1.0 - (l - 0.55).abs().min(0.45);
        let weight = c * c * (0.4 + mid_bonus);
        let bin = ((h_deg.rem_euclid(360.0) / 10.0) as usize).min(BINS - 1);
        let rad = h_deg.to_radians();
        bin_weight[bin] += weight;
        bin_sin[bin] += rad.sin() * weight;
        bin_cos[bin] += rad.cos() * weight;
    }

    // Smooth neighboring bins (circular 3-bin kernel) to pick the dominant cluster.
    let mut best_bin = None;
    let mut best_score = 0.0f32;
    for i in 0..BINS {
        let prev = (i + BINS - 1) % BINS;
        let next = (i + 1) % BINS;
        let score = bin_weight[prev] * 0.5 + bin_weight[i] + bin_weight[next] * 0.5;
        if score > best_score {
            best_score = score;
            best_bin = Some(i);
        }
    }

    let center = best_bin?;
    if best_score < 0.001 {
        return None;
    }
    let prev = (center + BINS - 1) % BINS;
    let next = (center + 1) % BINS;
    let sum_sin = bin_sin[prev] + bin_sin[center] + bin_sin[next];
    let sum_cos = bin_cos[prev] + bin_cos[center] + bin_cos[next];
    Some(sum_sin.atan2(sum_cos).to_degrees().rem_euclid(360.0))
}

/// Builds the tonal scheme from one OKLCH hue.
pub fn scheme_from_hue(hue_deg: f32, light: bool) -> CaelestiaScheme {
    let h = hue_deg.rem_euclid(360.0);
    let h_secondary = (h + 34.0).rem_euclid(360.0);
    if light {
        let bar_tint = oklch_to_bgra(0.95, 0.015, h, 228);
        CaelestiaScheme {
            bar_tint,
            surface: oklch_to_bgra(0.91, 0.022, h, 236),
            raised: oklch_to_bgra(0.86, 0.032, h, 248),
            border: oklch_to_bgra(0.45, 0.070, h, 56),
            hover_border: oklch_to_bgra(0.45, 0.100, h, 118),
            primary: oklch_to_bgra(0.20, 0.020, h, 255),
            secondary: oklch_to_bgra(0.44, 0.035, h, 255),
            accent: ensure_contrast(
                oklch_to_bgra(0.52, 0.155, h, 255),
                bar_tint,
                4.5,
                [0, 0, 0, 255],
            ),
            accent_secondary: ensure_contrast(
                oklch_to_bgra(0.56, 0.145, h_secondary, 255),
                bar_tint,
                4.5,
                [0, 0, 0, 255],
            ),
            selection: oklch_to_bgra(0.84, 0.075, h, 240),
            on_accent: oklch_to_bgra(0.98, 0.010, h, 255),
            danger: termielle_wm::schemes::DANGER_LIGHT,
            on_danger: termielle_wm::schemes::ON_DANGER_LIGHT,
        }
    } else {
        let bar_tint = oklch_to_bgra(0.16, 0.024, h, 218);
        CaelestiaScheme {
            bar_tint,
            surface: oklch_to_bgra(0.22, 0.030, h, 232),
            raised: oklch_to_bgra(0.29, 0.044, h, 246),
            border: oklch_to_bgra(0.75, 0.095, h, 56),
            hover_border: oklch_to_bgra(0.80, 0.125, h, 128),
            primary: oklch_to_bgra(0.94, 0.014, h, 255),
            secondary: oklch_to_bgra(0.76, 0.036, h, 255),
            accent: ensure_contrast(
                oklch_to_bgra(0.79, 0.145, h, 255),
                bar_tint,
                5.0,
                [255, 255, 255, 255],
            ),
            accent_secondary: ensure_contrast(
                oklch_to_bgra(0.76, 0.135, h_secondary, 255),
                bar_tint,
                5.0,
                [255, 255, 255, 255],
            ),
            selection: oklch_to_bgra(0.35, 0.088, h, 240),
            on_accent: oklch_to_bgra(0.18, 0.035, h, 255),
            danger: termielle_wm::schemes::DANGER_DARK,
            on_danger: termielle_wm::schemes::ON_DANGER_DARK,
        }
    }
}

fn relative_luminance([b, g, r, _]: [u8; 4]) -> f32 {
    let ch = |v: u8| srgb_to_linear(f32::from(v) / 255.0);
    0.2126 * ch(r) + 0.7152 * ch(g) + 0.0722 * ch(b)
}

fn contrast_ratio(a: [u8; 4], b: [u8; 4]) -> f32 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// Nudges `color` toward `toward` until it reaches `min_ratio` WCAG contrast
/// against `bg` (adapted from Smooth's `color::readable`).
fn ensure_contrast(mut color: [u8; 4], bg: [u8; 4], min_ratio: f32, toward: [u8; 4]) -> [u8; 4] {
    for _ in 0..8 {
        if contrast_ratio(color, bg) >= min_ratio {
            break;
        }
        for i in 0..3 {
            let v = f32::from(color[i]) + (f32::from(toward[i]) - f32::from(color[i])) * 0.08;
            color[i] = v.round().clamp(0.0, 255.0) as u8;
        }
    }
    color
}

// ---- OKLCH / sRGB math (Bjorn Ottosson's OKLab) ---------------------------

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(c: f32) -> f32 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.003_130_8 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

fn linear_srgb_to_oklch(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let l = 0.412_221_46 * r + 0.536_332_55 * g + 0.051_445_995 * b;
    let m = 0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b;
    let s = 0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b;
    let l_ = l.cbrt();
    let m_ = m.cbrt();
    let s_ = s.cbrt();
    let ok_l = 0.210_454_26 * l_ + 0.793_617_8 * m_ - 0.004_072_047 * s_;
    let ok_a = 1.977_998_5 * l_ - 2.428_592_2 * m_ + 0.450_593_7 * s_;
    let ok_b = 0.025_904_037 * l_ + 0.782_771_77 * m_ - 0.808_675_77 * s_;
    let c = ok_a.hypot(ok_b);
    let h = ok_b.atan2(ok_a).to_degrees().rem_euclid(360.0);
    (ok_l, c, h)
}

pub fn oklch_to_bgra(l: f32, c: f32, h_deg: f32, alpha: u8) -> [u8; 4] {
    let rad = h_deg.to_radians();
    let a = c * rad.cos();
    let b = c * rad.sin();
    let l_ = l + 0.396_337_78 * a + 0.215_803_76 * b;
    let m_ = l - 0.105_561_346 * a - 0.063_854_17 * b;
    let s_ = l - 0.089_484_18 * a - 1.291_485_5 * b;
    let l3 = l_ * l_ * l_;
    let m3 = m_ * m_ * m_;
    let s3 = s_ * s_ * s_;
    let r = 4.076_741_7 * l3 - 3.307_711_6 * m3 + 0.230_969_94 * s3;
    let g = -1.268_438 * l3 + 2.609_757_4 * m3 - 0.341_319_38 * s3;
    let bl = -0.004_196_086_3 * l3 - 0.703_418_6 * m3 + 1.707_614_7 * s3;
    let to_u8 = |v: f32| (linear_to_srgb(v) * 255.0).round().clamp(0.0, 255.0) as u8;
    [to_u8(bl), to_u8(g), to_u8(r), alpha]
}

fn bgra_to_hex6(c: [u8; 4]) -> String {
    format!("{:02x}{:02x}{:02x}", c[2], c[1], c[0])
}

/// Formats a [`CaelestiaScheme`] into upstream Caelestia `scheme.json` format
/// (`~/.local/state/caelestia/scheme.json`) so terminals and external tools stay
/// in sync with the live Windows wallpaper palette.
pub fn export_caelestia_scheme_json(scheme: CaelestiaScheme, name: &str, light: bool) -> String {
    let mode = if light { "light" } else { "dark" };
    serde_json::json!({
        "name": name,
        "flavour": "default",
        "mode": mode,
        "variant": "tonalspot",
        "colours": {
            "primary": bgra_to_hex6(scheme.accent),
            "secondary": bgra_to_hex6(scheme.accent_secondary),
            "tertiary": bgra_to_hex6(scheme.accent_secondary),
            "surface": bgra_to_hex6(scheme.bar_tint),
            "surfaceContainer": bgra_to_hex6(scheme.surface),
            "surfaceContainerHigh": bgra_to_hex6(scheme.raised),
            "onSurface": bgra_to_hex6(scheme.primary),
            "onSurfaceVariant": bgra_to_hex6(scheme.secondary),
            "outline": bgra_to_hex6(scheme.border),
            "outlineVariant": bgra_to_hex6(scheme.border),
            "onPrimary": bgra_to_hex6(scheme.on_accent),
            "primaryContainer": bgra_to_hex6(scheme.selection),
            "error": bgra_to_hex6(scheme.danger),
            "onError": bgra_to_hex6(scheme.on_danger),
        }
    })
    .to_string()
}

/// Palette of the current Windows wallpaper, or an error when there is no image
/// to read it from.
pub fn wallpaper_scheme(light: bool) -> Result<CaelestiaScheme, String> {
    if current_wallpaper_path().is_none() {
        return Err("the Windows wallpaper image was not found".to_owned());
    }
    Ok(refresh_scheme(light))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_dominant_hue_from_synthetic_wallpaper() {
        // Pure vibrant teal-cyan wallpaper (BGRA: B=210, G=195, R=40, A=255).
        let mut pixels = Vec::with_capacity(64 * 4);
        for _ in 0..64 {
            pixels.extend_from_slice(&[210, 195, 40, 255]);
        }
        let hue = extract_dominant_hue(&pixels).expect("chromatic wallpaper should yield hue");
        assert!(
            (180.0..=230.0).contains(&hue),
            "expected cyan/teal OKLCH hue, got {hue}"
        );

        let scheme = scheme_from_hue(hue, false);
        assert_eq!(scheme.primary[3], 255);
        assert_eq!(scheme.accent[3], 255);
        assert!(scheme.bar_tint[3] > 180);

        // Exported scheme.json must round-trip cleanly through upstream Caelestia parser.
        let json = export_caelestia_scheme_json(scheme, "dynamic", false);
        let parsed = termielle_wm::dotfiles::parse_caelestia_scheme_str(&json)
            .expect("exported scheme.json should parse");
        assert!(!parsed.light);
        assert_eq!(&parsed.accent[..3], &scheme.accent[..3]);
        assert_eq!(&parsed.primary[..3], &scheme.primary[..3]);
        assert_eq!(parsed.danger, scheme.danger);
        assert_eq!(parsed.on_danger, scheme.on_danger);
    }

    #[test]
    fn every_built_in_red_can_be_read() {
        for preset in termielle_wm::schemes::PRESETS {
            let s = preset.scheme;
            for (ink, on) in [(s.danger, s.surface), (s.on_danger, s.danger)] {
                let ratio = contrast_ratio(ink, on);
                assert!(ratio >= 4.0, "{}: {ratio}", preset.id);
            }
        }
    }

    #[test]
    fn monochrome_wallpaper_falls_back_gracefully() {
        let mut gray = Vec::with_capacity(64 * 4);
        for _ in 0..64 {
            gray.extend_from_slice(&[120, 120, 120, 255]);
        }
        assert!(extract_dominant_hue(&gray).is_none());
    }

    #[test]
    fn scheme_accents_meet_wcag_contrast_targets() {
        for hue in [240.0, 265.0, 290.0, 30.0] {
            let dark = scheme_from_hue(hue, false);
            assert!(
                contrast_ratio(dark.accent, dark.bar_tint) >= 5.0,
                "dark accent contrast too low for hue {hue}"
            );
            assert!(
                contrast_ratio(dark.accent_secondary, dark.bar_tint) >= 5.0,
                "dark secondary accent contrast too low for hue {hue}"
            );
            let light = scheme_from_hue(hue, true);
            assert!(
                contrast_ratio(light.accent, light.bar_tint) >= 4.5,
                "light accent contrast too low for hue {hue}"
            );
            assert!(
                contrast_ratio(light.accent_secondary, light.bar_tint) >= 4.5,
                "light secondary accent contrast too low for hue {hue}"
            );
        }
    }
}
