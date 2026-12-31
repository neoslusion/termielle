//! The one list of distances every panel picks from, with Caelestia's sizes.
//! `shell.json` scales the gaps between things and the padding inside them.

use std::sync::atomic::{AtomicU32, Ordering};

use termielle_wm::dotfiles::SpaceScale;

pub(super) const XS: i32 = 4;
pub(super) const S: i32 = 8;
pub(super) const M: i32 = 12;
pub(super) const L: i32 = 16;
pub(super) const XL: i32 = 20;

/// The bits of the two factors; panels draw on the shell's thread only.
static SPACING: AtomicU32 = AtomicU32::new(1.0f32.to_bits());
static PADDING: AtomicU32 = AtomicU32::new(1.0f32.to_bits());

pub(super) fn set_scale(scale: SpaceScale) {
    SPACING.store(scale.spacing.to_bits(), Ordering::Relaxed);
    PADDING.store(scale.padding.to_bits(), Ordering::Relaxed);
}

/// The distance between two things, in dp.
pub(super) fn gap(size: i32) -> i32 {
    scaled(size, f32::from_bits(SPACING.load(Ordering::Relaxed)))
}

/// The distance from an edge to what is inside it, in dp.
pub(super) fn pad(size: i32) -> i32 {
    scaled(size, f32::from_bits(PADDING.load(Ordering::Relaxed)))
}

/// Padding inside every panel, in dp.
pub(super) fn panel() -> i32 {
    pad(L)
}

/// The gap between a panel and the screen frame it slides out from, in dp.
pub(super) fn frame() -> f32 {
    gap(S) as f32
}

/// Cut to whole dp, as Caelestia does.
fn scaled(size: i32, factor: f32) -> i32 {
    (size as f32 * factor) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_like_caelestia() {
        assert_eq!([S, M, L].map(|s| scaled(s, 1.0)), [8, 12, 16]);
        assert_eq!([XS, M, XL].map(|s| scaled(s, 1.3)), [5, 15, 26]);
    }
}
