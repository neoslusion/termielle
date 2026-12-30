//! Text in the fonts the dotfiles ask for, drawn with DirectWrite, which can
//! set the axes of a variable font. Without such fonts, or with one of them
//! missing, `style` finds nothing and all text keeps the GDI look.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use termielle_wm::fonts::{FontStyle, Fonts};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory,
    ID2D1DCRenderTarget, ID2D1Factory,
};
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GdiFlush, SelectObject,
};
use windows::core::{HSTRING, Interface, Result, w};
use windows_numerics::Vector2;

use super::fonts::{BODY, CAPTION, HERO, LARGE, TITLE, best_match};
use super::text_cache::{Align, Coverage};
use crate::log::LogEvent;

/// What a piece of text is, where the dotfiles give it a family of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Face {
    Text,
    Clock,
    Workspaces,
}

/// An installed font and how to set it.
pub(crate) struct Style {
    /// Never used again for another style, so caches need no clearing.
    pub id: u32,
    pub size: f32,
    family: HSTRING,
    axes: Vec<DWRITE_FONT_AXIS_VALUE>,
    /// How far the middle of a capital is above the baseline, in ems.
    half_capital: f32,
}

/// The styles of one face, as `index` orders them.
type Styles = [Arc<Style>; 8];

struct Look {
    fonts: Fonts,
    /// `None` when a font is missing: old and new text never mix.
    faces: Option<[Styles; 3]>,
}

static LOOK: RwLock<Option<Look>> = RwLock::new(None);
/// 0 stands for the GDI look.
static NEXT_ID: AtomicU32 = AtomicU32::new(1);

fn index(size: i32, bold: bool) -> Option<usize> {
    Some(match (size, bold) {
        (CAPTION, false) => 0,
        (CAPTION, true) => 1,
        (BODY, false) => 2,
        (BODY, true) => 3,
        (TITLE, false) => 4,
        (TITLE, true) => 5,
        (LARGE, _) => 6,
        (HERO, _) => 7,
        _ => return None,
    })
}

/// The style for text of one of the shell's sizes, with its own size in dp.
/// Any other size is kept, in the font of titles.
pub(crate) fn style(face: Face, size: i32, bold: bool) -> Option<(Arc<Style>, f32)> {
    let look = LOOK.read().unwrap_or_else(PoisonError::into_inner);
    let styles = &look.as_ref()?.faces.as_ref()?[face as usize];
    Some(match index(size, bold) {
        Some(i) => (styles[i].clone(), styles[i].size),
        None => (styles[4 + usize::from(bold)].clone(), size as f32),
    })
}

/// Tells apart the looks a panel was drawn with.
pub(crate) fn look_id() -> u32 {
    style(Face::Text, CAPTION, false).map_or(0, |(style, _)| style.id)
}

/// Sets the fonts of all the shell's text.
pub(crate) fn set_fonts(fonts: Option<&Fonts>) {
    let current = |look: &Option<Look>| look.as_ref().map(|l| &l.fonts) == fonts;
    if current(&LOOK.read().unwrap_or_else(PoisonError::into_inner)) {
        return;
    }
    let look = fonts.map(|fonts| {
        let faces = resolve(fonts).unwrap_or_else(|error| {
            crate::runtime::log_window_error(LogEvent::DrawFailed, error.code().0);
            None
        });
        Look {
            fonts: fonts.clone(),
            faces,
        }
    });
    *LOOK.write().unwrap_or_else(PoisonError::into_inner) = look;
}

/// Gives up on the fonts, so all text draws alike again.
fn turn_off(error: &windows::core::Error) {
    crate::runtime::log_window_error(LogEvent::DrawFailed, error.code().0);
    if let Some(look) = &mut *LOOK.write().unwrap_or_else(PoisonError::into_inner) {
        look.faces = None;
    }
}

fn styles(fonts: &Fonts) -> [&FontStyle; 8] {
    [
        &fonts.caption,
        &fonts.caption_strong,
        &fonts.body,
        &fonts.body_strong,
        &fonts.title,
        &fonts.title_strong,
        &fonts.large,
        &fonts.hero,
    ]
}

/// The families `fonts` names that are not installed.
pub(crate) fn missing(fonts: &Fonts) -> Result<Vec<String>> {
    let installed = Installed::read()?;
    let mut missing: Vec<String> = styles(fonts)
        .map(|s| &s.family)
        .into_iter()
        .chain([&fonts.clock, &fonts.workspaces])
        .filter(|family| installed.find(family).is_none())
        .cloned()
        .collect();
    missing.sort();
    missing.dedup();
    Ok(missing)
}

fn resolve(fonts: &Fonts) -> Result<Option<[Styles; 3]>> {
    if !missing(fonts)?.is_empty() {
        crate::runtime::log_window_error(LogEvent::FontMissing, 0);
        return Ok(None);
    }
    let installed = Installed::read()?;
    let make = |family: Option<&String>| -> Result<Styles> {
        let mut out = Vec::with_capacity(8);
        for style in styles(fonts) {
            out.push(Arc::new(installed.style(family, style)?));
        }
        Ok(out.try_into().unwrap_or_else(|_| unreachable!("8 styles")))
    };
    Ok(Some([
        make(None)?,
        make(Some(&fonts.clock))?,
        make(Some(&fonts.workspaces))?,
    ]))
}

/// The installed families, a variable font counting as one.
struct Installed {
    fonts: IDWriteFontCollection,
    names: Vec<String>,
}

impl Installed {
    fn read() -> Result<Self> {
        unsafe {
            let write: IDWriteFactory6 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let fonts: IDWriteFontCollection = write
                .GetSystemFontCollection(false, DWRITE_FONT_FAMILY_MODEL_TYPOGRAPHIC)?
                .cast()?;
            let mut names = Vec::new();
            for i in 0..fonts.GetFontFamilyCount() {
                let all = fonts.GetFontFamily(i)?.GetFamilyNames()?;
                let (mut at, mut exists) = (0, false.into());
                all.FindLocaleName(w!("en-us"), &mut at, &mut exists)?;
                let at = if exists.as_bool() { at } else { 0 };
                let mut name = vec![0; all.GetStringLength(at)? as usize + 1];
                all.GetString(at, &mut name)?;
                name.pop();
                names.push(String::from_utf16_lossy(&name));
            }
            Ok(Self { fonts, names })
        }
    }

    fn find(&self, family: &str) -> Option<String> {
        best_match(family, self.names.clone())
    }

    /// `style`, in `family` when given.
    fn style(&self, family: Option<&String>, style: &FontStyle) -> Result<Style> {
        let wanted = family.unwrap_or(&style.family);
        let name = self.find(wanted).unwrap_or_else(|| wanted.clone());
        let at = self.names.iter().position(|n| *n == name).unwrap_or(0);
        let mut metrics = DWRITE_FONT_METRICS::default();
        unsafe {
            self.fonts
                .GetFontFamily(at as u32)?
                .GetFirstMatchingFont(
                    DWRITE_FONT_WEIGHT_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    DWRITE_FONT_STYLE_NORMAL,
                )?
                .GetMetrics(&mut metrics);
        }
        let axis = |tag: [u8; 4], value| DWRITE_FONT_AXIS_VALUE {
            axisTag: DWRITE_FONT_AXIS_TAG(u32::from_le_bytes(tag)),
            value,
        };
        let mut axes = vec![axis(*b"wght", f32::from(style.weight))];
        if style.italic {
            axes.push(axis(*b"ital", 1.0));
        }
        for (tag, value) in &style.axes {
            match <[u8; 4]>::try_from(tag.as_bytes()) {
                Ok(tag) if tag != *b"wght" => axes.push(axis(tag, *value)),
                _ => {}
            }
        }
        Ok(Style {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            size: style.size,
            family: HSTRING::from(name),
            axes,
            half_capital: f32::from(metrics.capHeight)
                / f32::from(metrics.designUnitsPerEm.max(1))
                / 2.0,
        })
    }
}

struct Writer {
    write: IDWriteFactory6,
    target: ID2D1DCRenderTarget,
    /// Makes digits equally wide.
    digits: IDWriteTypography,
    /// The formats in use, by style and size: finding a font is slow.
    formats: RefCell<Vec<((u32, u32), IDWriteTextFormat3)>>,
}

thread_local! {
    static WRITER: RefCell<Option<Writer>> = const { RefCell::new(None) };
}

/// Runs `f` with this thread's writer. A failure turns the fonts off.
fn with<T>(f: impl FnOnce(&Writer) -> Result<T>) -> Option<T> {
    let result = WRITER.with_borrow_mut(|writer| {
        let writer = match writer {
            Some(writer) => writer,
            None => writer.insert(Writer::new()?),
        };
        f(writer)
    });
    result.inspect_err(turn_off).ok()
}

/// The coverage of one line of text, `size` pixels high, in an area of `w` x
/// `h` pixels. A label sits with its capitals on the middle of the area.
pub(super) fn mask(
    text: &str,
    area: (u32, u32),
    style: &Style,
    size: i32,
    align: Align,
) -> Option<Coverage> {
    with(|writer| writer.draw(text, area, style, size as f32, align))
}

/// The width of `text` in pixels.
pub(super) fn width(text: &str, style: &Style, size: i32) -> Option<f32> {
    with(|writer| {
        let mut metrics = DWRITE_TEXT_METRICS::default();
        unsafe {
            writer
                .layout(text, style, size as f32, 100_000.0)?
                .GetMetrics(&mut metrics)?;
        }
        Ok(metrics.widthIncludingTrailingWhitespace)
    })
}

impl Writer {
    fn new() -> Result<Self> {
        unsafe {
            let write: IDWriteFactory6 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let target = d2d.CreateDCRenderTarget(&D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            })?;
            // ClearType needs an opaque background; the panels are see-through.
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let params = write
                .cast::<IDWriteFactory>()?
                .CreateCustomRenderingParams(
                    1.8,
                    0.5,
                    0.0,
                    DWRITE_PIXEL_GEOMETRY_FLAT,
                    DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
                )?;
            target.SetTextRenderingParams(&params);
            let digits = write.CreateTypography()?;
            digits.AddFontFeature(DWRITE_FONT_FEATURE {
                nameTag: DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES,
                parameter: 1,
            })?;
            Ok(Self {
                write,
                target,
                digits,
                formats: RefCell::default(),
            })
        }
    }

    /// One line of text, cut off with "…".
    fn format(&self, style: &Style, size: f32) -> Result<IDWriteTextFormat3> {
        let key = (style.id, size.to_bits());
        let mut formats = self.formats.borrow_mut();
        if let Some((_, format)) = formats.iter().find(|(k, _)| *k == key) {
            return Ok(format.clone());
        }
        let format = unsafe {
            let format =
                self.write
                    .CreateTextFormat(&style.family, None, &style.axes, size, w!("en-us"))?;
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            let sign = self.write.CreateEllipsisTrimmingSign(&format)?;
            let trimming = DWRITE_TRIMMING {
                granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                ..Default::default()
            };
            format.SetTrimming(&trimming, &sign)?;
            format
        };
        if formats.len() == 32 {
            formats.remove(0);
        }
        formats.push((key, format.clone()));
        Ok(format)
    }

    fn layout(
        &self,
        text: &str,
        style: &Style,
        size: f32,
        width: f32,
    ) -> Result<IDWriteTextLayout> {
        let format = self.format(style, size)?;
        let wide: Vec<u16> = text.encode_utf16().collect();
        let all = DWRITE_TEXT_RANGE {
            startPosition: 0,
            length: wide.len() as u32,
        };
        unsafe {
            let layout = self.write.CreateTextLayout(&wide, &format, width, 1000.0)?;
            layout.SetTypography(&self.digits, all)?;
            Ok(layout)
        }
    }

    fn draw(
        &self,
        text: &str,
        (w, h): (u32, u32),
        style: &Style,
        size: f32,
        align: Align,
    ) -> Result<Coverage> {
        if w == 0 || h == 0 {
            return Ok(Vec::new());
        }
        unsafe {
            let layout = self.layout(text, style, size, w as f32)?;
            layout.SetTextAlignment(match align {
                Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                Align::Centre => DWRITE_TEXT_ALIGNMENT_CENTER,
                Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
            })?;
            // Text with a line break in it has more lines; the first counts.
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut metrics)?;
            let mut lines = vec![DWRITE_LINE_METRICS::default(); metrics.lineCount.max(1) as usize];
            let mut count = 0;
            layout.GetLineMetrics(Some(&mut lines), &mut count)?;
            // A whole-pixel baseline keeps the feet of letters sharp.
            let baseline = (h as f32 / 2.0 + size * style.half_capital).round();
            let top = baseline - lines[0].baseline;

            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let dc = CreateCompatibleDC(None);
            let mut bits = std::ptr::null_mut();
            let dib = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(dib) => dib,
                Err(error) => {
                    let _ = DeleteDC(dc);
                    return Err(error);
                }
            };
            let old = SelectObject(dc, dib.into());
            let drawn = (|| {
                let area = RECT {
                    left: 0,
                    top: 0,
                    right: w as i32,
                    bottom: h as i32,
                };
                self.target.BindDC(dc, &area)?;
                let white = D2D1_COLOR_F {
                    r: 1.0,
                    g: 1.0,
                    b: 1.0,
                    a: 1.0,
                };
                let brush = self.target.CreateSolidColorBrush(&white, None)?;
                self.target.BeginDraw();
                self.target.Clear(None);
                self.target.DrawTextLayout(
                    Vector2 { X: 0.0, Y: top },
                    &layout,
                    &brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                );
                self.target.EndDraw(None, None)
            })();
            let _ = GdiFlush();
            let pixels = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);
            let mask = pixels
                .chunks_exact(4)
                .enumerate()
                .filter(|(_, p)| p[3] > 0)
                .map(|(i, p)| ((i as u32 % w) as u16, (i as u32 / w) as u16, p[3]))
                .collect();
            SelectObject(dc, old);
            let _ = DeleteObject(dib.into());
            let _ = DeleteDC(dc);
            drawn.map(|()| mask)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_missing_font_keeps_windows_own_look() {
        let font = |clock: &str| {
            let group = serde_json::json!({"family": "Segoe UI"});
            Fonts::read(&serde_json::json!({
                "headline": group, "title": group, "body": group, "label": group,
                "clock": clock, "workspaces": "segoeui"
            }))
        };
        assert!(resolve(&font("Segoe UI")).unwrap().is_some());
        let fonts = font("No Such Font");
        assert_eq!(missing(&fonts).unwrap(), ["No Such Font"]);
        assert!(resolve(&fonts).unwrap().is_none());
    }
}
