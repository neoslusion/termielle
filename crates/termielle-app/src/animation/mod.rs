//! Drawing into premultiplied BGRA frames, text, and springs.

pub(crate) mod gif;
pub mod notch;
pub(crate) mod spring;
mod text_cache;
pub(crate) mod text_metrics;

pub use gif::FrameBuffer;
pub use notch::resample_bilinear;
