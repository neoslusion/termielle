//! Shared `FrameBuffer`, layered window presentation, and `Windows.UI.Composition` surfaces.

pub mod frame;
pub mod layered;
pub mod panel;
mod text_layer;
mod window_backdrop;

pub use frame::FrameBuffer;
pub use panel::{
    BackdropLook, ComposeThreadGuard, ComposedPanel, EdgeTouchGlow, FlipbookSpec, FocusGlide,
    MarqueeSpec, ShapeSize, clear_wallpaper_backdrops, configure_composed_window, content_xy,
    hit_test_shadow, is_available, set_backdrop_look, set_wallpaper_backdrop, shadow_inset,
};
pub use text_layer::TextStrip;
pub use window_backdrop::WindowBackdrop;
