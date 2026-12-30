//! Bounded per-render-thread metrics for the same supersampled GDI font used
//! by notch text. No desktop pixels or additional window text are read.
use std::{cell::RefCell, collections::VecDeque};
use windows::{
    Win32::{Foundation::SIZE, Graphics::Gdi::*},
    core::w,
};

use super::dwrite::{self, Face};

#[derive(Clone, PartialEq, Eq)]
struct Key {
    text: String,
    font: i32,
    bold: bool,
    scale: u32,
    /// The `dwrite::Style`, 0 for none.
    style: u32,
}

/// Explicit text-metrics memoization cache (pure, bounded to 128 entries).
/// One render-thread instance below; tests can construct their own.
#[derive(Default)]
struct MetricsCache {
    entries: VecDeque<(Key, u32)>,
}

impl MetricsCache {
    fn get(&self, text: &str, font: i32, bold: bool, scale_bits: u32, style: u32) -> Option<u32> {
        self.entries
            .iter()
            .find(|(k, _)| {
                k.text == text
                    && k.font == font
                    && k.bold == bold
                    && k.scale == scale_bits
                    && k.style == style
            })
            .map(|(_, v)| *v)
    }

    fn insert(&mut self, key: Key, value: u32) {
        if self.entries.len() == 128 {
            self.entries.pop_back();
        }
        self.entries.push_front((key, value));
    }
}

thread_local! { static CACHE: RefCell<MetricsCache> = const { RefCell::new(MetricsCache{entries: VecDeque::new()}) }; }

pub fn width(text: &str, font_size: i32, bold: bool, scale: f32) -> u32 {
    if text.is_empty() || font_size <= 0 {
        return 0;
    }
    let scale = if scale.is_finite() {
        scale.clamp(0.5, 8.0)
    } else {
        1.0
    };
    // Only bounded labels are needed; long media titles already ellipsize.
    let end = text
        .char_indices()
        .nth(512)
        .map(|(i, _)| i)
        .unwrap_or(text.len());
    let bounded = &text[..end];
    let font = font_size.clamp(1, 128);
    let style = dwrite::style(Face::Text, font_size, bold);
    let style_id = style.as_ref().map_or(0, |(style, _)| style.id);
    // The hot path borrows the label: no font/DC creation or String allocation.
    if let Some(w) = CACHE.with(|c| {
        c.borrow()
            .get(bounded, font, bold, scale.to_bits(), style_id)
    }) {
        return w;
    }
    let key = Key {
        text: bounded.to_owned(),
        font,
        bold,
        scale: scale.to_bits(),
        style: style_id,
    };
    let physical_font = (key.font as f32 * scale).round().max(1.0) as i32;
    let wide: Vec<u16> = key.text.encode_utf16().collect();
    let styled = style.and_then(|(style, size)| {
        let size = (size * scale).round() as i32;
        Some(dwrite::width(&key.text, &style, size)? / scale)
    });
    let measured = styled.or_else(|| unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            None
        } else {
            let font = CreateFontW(
                -physical_font * 2,
                0,
                0,
                0,
                if bold { 700 } else { 400 },
                0,
                0,
                0,
                FONT_CHARSET(0),
                FONT_OUTPUT_PRECISION(0),
                FONT_CLIP_PRECISION(0),
                FONT_QUALITY(4),
                0,
                w!("Segoe UI Variable Text"),
            );
            let result = if font.is_invalid() {
                None
            } else {
                let old = SelectObject(dc, HGDIOBJ(font.0));
                let mut size = SIZE::default();
                let ok = GetTextExtentPoint32W(dc, &wide, &mut size).as_bool();
                let _ = SelectObject(dc, old);
                let _ = DeleteObject(HGDIOBJ(font.0));
                ok.then_some(size.cx.max(0) as f32 / 2.0 / scale)
            };
            let _ = DeleteDC(dc);
            result
        }
    });
    // Small rounding guard prevents fractional advances clipping the last glyph.
    let value = (measured
        .unwrap_or(key.text.chars().count() as f32 * key.font as f32)
        .ceil() as u32)
        .saturating_add(2)
        .min(4096);
    CACHE.with(|c| {
        c.borrow_mut().insert(key, value);
    });
    value
}
