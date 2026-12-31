//! The look every panel shares: flat tonal surfaces without outlines, one
//! corner scale, and icons from Windows' own icon font.

use crate::animation::FrameBuffer;
use crate::animation::notch::{Align, Face, draw_label, draw_progress_bar, draw_rounded_rect};
use crate::theme::wallpaper::CaelestiaScheme;
use termielle_compose::TextStrip;

/// `x, y, w, h` in dp.
pub(super) type Rect = (i32, i32, u32, u32);

pub(super) const CLEAR: [u8; 4] = [0; 4];
pub(super) const PANEL_RADIUS: u32 = 22;
pub(super) const CARD_RADIUS: u32 = 16;

pub(super) use crate::animation::fonts::{BODY, CAPTION, HERO, LARGE, TITLE};

/// The icon sizes, in dp: a close button, beside text, leading a row or tile,
/// alone in an empty panel, and the current weather.
pub(super) const ICON_TINY: i32 = 10;
pub(super) const ICON: i32 = 14;
pub(super) const ICON_ROW: i32 = 16;
pub(super) const ICON_LARGE: i32 = 24;
pub(super) const ICON_HERO: i32 = 32;

/// Segoe Fluent Icons; `draw_label` picks that font for them.
pub(super) mod icon {
    /// Upright, from empty to full in tenths.
    pub(crate) const BATTERY: [&str; 11] = [
        "\u{F5F2}", "\u{F5F3}", "\u{F5F4}", "\u{F5F5}", "\u{F5F6}", "\u{F5F7}", "\u{F5F8}",
        "\u{F5F9}", "\u{F5FA}", "\u{F5FB}", "\u{F5FC}",
    ];
    pub(crate) const BATTERY_CHARGING: [&str; 11] = [
        "\u{F5FD}", "\u{F5FE}", "\u{F5FF}", "\u{F600}", "\u{F601}", "\u{F602}", "\u{F603}",
        "\u{F604}", "\u{F605}", "\u{F606}", "\u{F607}",
    ];
    pub(crate) const BELL: &str = "\u{EA8F}";
    pub(crate) const BLUETOOTH: &str = "\u{E702}";
    pub(crate) const BRIGHTNESS: &str = "\u{E706}";
    pub(crate) const CALENDAR: &str = "\u{E787}";
    pub(crate) const CALCULATOR: &str = "\u{E8EF}";
    pub(crate) const CAMERA: &str = "\u{E722}";
    pub(crate) const CLOSE: &str = "\u{E711}";
    pub(crate) const CLOUD: &str = "\u{E753}";
    pub(crate) const COMMAND: &str = "\u{E756}";
    pub(crate) const COFFEE: &str = "\u{EC32}";
    pub(crate) const CPU: &str = "\u{E950}";
    pub(crate) const FILE: &str = "\u{E8A5}";
    pub(crate) const GAME: &str = "\u{E7FC}";
    pub(crate) const LOCK: &str = "\u{E72E}";
    pub(crate) const MEMORY: &str = "\u{E964}";
    pub(crate) const LAN: &str = "\u{E839}";
    pub(crate) const MIC: &str = "\u{E720}";
    pub(crate) const MOON: &str = "\u{E708}";
    pub(crate) const MUSIC: &str = "\u{E8D6}";
    pub(crate) const MUTED: &str = "\u{E74F}";
    pub(crate) const NETWORK: &str = "\u{E774}";
    pub(crate) const NEXT: &str = "\u{E893}";
    pub(crate) const OFFLINE: &str = "\u{F384}";
    pub(crate) const PALETTE: &str = "\u{E790}";
    pub(crate) const PAUSE: &str = "\u{E769}";
    pub(crate) const PLAY: &str = "\u{E768}";
    pub(crate) const POWER: &str = "\u{E7E8}";
    pub(crate) const PREVIOUS: &str = "\u{E892}";
    pub(crate) const REPEAT: &str = "\u{E8EE}";
    pub(crate) const REPEAT_ONE: &str = "\u{E8ED}";
    pub(crate) const RESTART: &str = "\u{E72C}";
    pub(crate) const SEARCH: &str = "\u{E721}";
    pub(crate) const SHUFFLE: &str = "\u{E8B1}";
    pub(crate) const SIGN_OUT: &str = "\u{F3B1}";
    pub(crate) const VIDEO: &str = "\u{E714}";
    pub(crate) const VOLUME: &str = "\u{E767}";
    pub(crate) const WIFI: &str = "\u{E701}";
    pub(crate) const WIFI_1: &str = "\u{E872}";
    pub(crate) const WIFI_2: &str = "\u{E873}";
    pub(crate) const WIFI_3: &str = "\u{E874}";
    pub(crate) const WINDOW: &str = "\u{E737}";
}

/// The background of the bar, frame and panels: see-through when the look
/// asks for it, else at least `solid` opaque.
pub(super) fn tint(scheme: CaelestiaScheme, solid: u8) -> [u8; 4] {
    let [b, g, r, a] = scheme.bar_tint;
    let see_through = super::backdrop::is_on();
    [b, g, r, if see_through { a } else { a.max(solid) }]
}

pub(super) fn panel(f: &mut FrameBuffer, w: u32, h: u32, scheme: CaelestiaScheme) {
    draw_rounded_rect(f, 0, 0, w, h, PANEL_RADIUS, tint(scheme, 250), CLEAR);
}

pub(super) fn fill(f: &mut FrameBuffer, (x, y, w, h): Rect, radius: u32, color: [u8; 4]) {
    draw_rounded_rect(f, x, y, w, h, radius, color, CLEAR);
}

pub(super) fn card(f: &mut FrameBuffer, rect: Rect, scheme: CaelestiaScheme) {
    fill(f, rect, CARD_RADIUS, scheme.surface);
}

/// Left-aligned text, centred on the height of `rect`.
pub(super) fn text(f: &mut FrameBuffer, s: &str, rect: Rect, size: i32, bold: bool, ink: [u8; 4]) {
    draw_label(f, s, rect, size, bold, ink, Align::Left, Face::Text);
}

pub(super) fn centred(
    f: &mut FrameBuffer,
    s: &str,
    rect: Rect,
    size: i32,
    bold: bool,
    ink: [u8; 4],
) {
    draw_label(f, s, rect, size, bold, ink, Align::Centre, Face::Text);
}

/// Centred text in the family the dotfiles give to `face`.
pub(super) fn centred_in(
    f: &mut FrameBuffer,
    face: Face,
    s: &str,
    rect: Rect,
    size: i32,
    bold: bool,
    ink: [u8; 4],
) {
    draw_label(f, s, rect, size, bold, ink, Align::Centre, face);
}

/// Text ending at the right edge of `rect`.
pub(super) fn right(f: &mut FrameBuffer, s: &str, rect: Rect, size: i32, bold: bool, ink: [u8; 4]) {
    draw_label(f, s, rect, size, bold, ink, Align::Right, Face::Text);
}

/// Names a text for [`TextStrip::key`].
pub(super) fn text_key(s: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// The text `draw_label` would put at `rect`, on a layer of its own so that it
/// fades when it changes.
#[allow(clippy::too_many_arguments)]
pub(super) fn strip(
    slot: &'static str,
    scale: f32,
    s: &str,
    (x, y, w, h): Rect,
    size: i32,
    bold: bool,
    ink: [u8; 4],
    align: Align,
) -> TextStrip {
    let px = |v: f32| (v * scale).round();
    let mut strip = FrameBuffer::default();
    strip.resize_cleared(px(w as f32) as u32, px(h as f32) as u32, scale);
    draw_label(
        &mut strip,
        s,
        (0, 0, w, h),
        size,
        bold,
        ink,
        align,
        Face::Text,
    );
    TextStrip {
        slot,
        key: text_key(s),
        pos: (px(x as f32) as i32, px(y as f32) as i32),
        strip,
    }
}

/// The left edge and width of column `i` of `n` that together fill `w` exactly.
pub(super) fn column(x: i32, w: u32, i: usize, n: usize, gap: i32) -> (i32, u32) {
    let edge = |i: usize| i as i32 * (w as i32 + gap) / n as i32;
    (x + edge(i), (edge(i + 1) - edge(i) - gap) as u32)
}

/// Fill and text colour of something that can be on and hovered.
pub(super) fn state(on: bool, hovered: bool, scheme: CaelestiaScheme) -> ([u8; 4], [u8; 4]) {
    match (on, hovered) {
        (true, _) => (scheme.accent, scheme.on_accent),
        (false, true) => (scheme.selection, scheme.primary),
        (false, false) => (scheme.surface, scheme.primary),
    }
}

/// A pill button with a centred label.
pub(super) fn button(
    f: &mut FrameBuffer,
    label: &str,
    rect: Rect,
    on: bool,
    hovered: bool,
    scheme: CaelestiaScheme,
) {
    let (bg, ink) = state(on, hovered, scheme);
    fill(f, rect, rect.3 / 2, bg);
    centred(f, label, rect, CAPTION, true, ink);
}

/// A round button that only shows its background when hovered.
pub(super) fn icon_button(
    f: &mut FrameBuffer,
    glyph: &str,
    rect: Rect,
    size: i32,
    hovered: bool,
    scheme: CaelestiaScheme,
) {
    if hovered {
        fill(f, rect, rect.3 / 2, scheme.selection);
    }
    let ink = if hovered {
        scheme.primary
    } else {
        scheme.secondary
    };
    centred(f, glyph, rect, size, false, ink);
}

pub(super) fn meter(
    f: &mut FrameBuffer,
    (x, y, w, h): Rect,
    ratio: f32,
    color: [u8; 4],
    scheme: CaelestiaScheme,
) {
    let pct = (ratio.clamp(0.0, 1.0) * 100.0).round() as u8;
    draw_progress_bar(f, x, y, w, h, pct, scheme.raised, color);
}

/// Previous, play or pause, and next, centred in `rect`; returns where each
/// button landed.
pub(super) fn transport(
    f: &mut FrameBuffer,
    (x, y, w, h): Rect,
    playing: bool,
    hovered: Option<usize>,
    scheme: CaelestiaScheme,
) -> [Rect; 3] {
    let step = h as i32 + 16;
    let first = x + (w as i32 - (3 * h as i32 + 32)) / 2;
    let rects = [0, 1, 2].map(|i| (first + i * step, y, h, h));
    let glyphs = [
        icon::PREVIOUS,
        if playing { icon::PAUSE } else { icon::PLAY },
        icon::NEXT,
    ];
    for (i, (rect, glyph)) in rects.into_iter().zip(glyphs).enumerate() {
        if i == 1 {
            fill(f, rect, h / 2, scheme.accent);
            centred(f, glyph, rect, ICON, false, scheme.on_accent);
        } else {
            icon_button(f, glyph, rect, ICON, hovered == Some(i), scheme);
        }
    }
    rects
}

/// `1 window`, `3 windows`.
pub(super) fn count(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// First and last pixel column with ink.
    fn ink(
        s: &str,
        size: i32,
        draw: fn(&mut FrameBuffer, &str, Rect, i32, bool, [u8; 4]),
    ) -> (usize, usize) {
        let mut f = FrameBuffer::default();
        f.resize_cleared(300, 60, 1.5);
        draw(&mut f, s, (0, 0, 200, 40), size, true, [255; 4]);
        let lit = |x: &usize| (0..60).any(|y| f.pixels_pbgra[(y * 300 + x) * 4 + 3] > 40);
        (0..300)
            .find(lit)
            .zip((0..300).rfind(lit))
            .expect("text is drawn")
    }

    #[test]
    fn numbers_line_up_and_keep_their_place() {
        for size in [CAPTION, BODY, TITLE, LARGE] {
            // Right-aligned values end at the edge, whatever their length.
            for value in ["7%", "11%", "100%"] {
                assert!(ink(value, size, right).1 >= 296, "{value} at {size}");
            }
            // A changing minute doesn't move the hour.
            assert_eq!(
                ink("20:11", size, centred).0,
                ink("20:48", size, centred).0,
                "size {size}"
            );
        }
    }

    #[test]
    fn columns_fill_the_whole_width() {
        for (w, n, gap) in [(348, 4, 4), (276, 3, 8), (764, 7, 8)] {
            let (x, last) = column(14, w, n - 1, n, gap);
            assert_eq!(x + last as i32, 14 + w as i32);
            assert_eq!(column(14, w, 0, n, gap).0, 14);
        }
    }

    #[test]
    fn a_text_on_its_own_layer_looks_as_if_drawn_in_place() {
        for scale in [1.0, 1.25, 1.5] {
            for align in [Align::Left, Align::Centre] {
                let (rect, ink) = ((13, 7, 90, 18), [200, 220, 240, 255]);
                let mut direct = FrameBuffer::default();
                direct.resize_cleared(200, 60, scale);
                let mut layered = direct.clone();
                draw_label(
                    &mut direct,
                    "Song gy",
                    rect,
                    BODY,
                    false,
                    ink,
                    align,
                    Face::Text,
                );
                let text = strip("t", scale, "Song gy", rect, BODY, false, ink, align);
                let (w, x) = (text.strip.width as usize, text.pos.0 as usize);
                for (row, line) in text.strip.pixels_pbgra.chunks_exact(w * 4).enumerate() {
                    let at = ((row + text.pos.1 as usize) * 200 + x) * 4;
                    layered.pixels_pbgra[at..at + w * 4].copy_from_slice(line);
                }
                let off = direct
                    .pixels_pbgra
                    .iter()
                    .zip(&layered.pixels_pbgra)
                    .map(|(a, b)| a.abs_diff(*b))
                    .max();
                assert!(off <= Some(1), "scale {scale}: off by {off:?}");
            }
        }
    }
}
