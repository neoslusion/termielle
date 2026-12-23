//! Termielle: a Hyprland-style tiling window manager with a Caelestia shell,
//! for Windows.

mod animation;
mod apartment;
mod bar;
mod desktop;
/// The launcher's calculator and document index.
mod launcher {
    pub mod calc;
    pub(crate) mod files;
    mod score;
}
mod live_wallpaper;
mod log;
mod paths;
mod power;
pub mod runtime;
mod tasks;
mod theme;
mod toast;
mod win_util;
