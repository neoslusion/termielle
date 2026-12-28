//! Shared `FrameBuffer`, layered window presentation, and `Windows.UI.Composition` surfaces.

pub mod frame;
pub mod layered;
pub mod panel;

pub use frame::FrameBuffer;
pub use panel::{
    BackdropLook, ComposeThreadGuard, ComposedPanel, EdgeTouchGlow, MarqueeSpec,
    configure_composed_window, is_available, set_backdrop_look,
};
