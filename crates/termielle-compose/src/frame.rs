//! Premultiplied BGRA frame buffer shared by the rasterizer, layered presenter,
//! and `Windows.UI.Composition` surfaces.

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
