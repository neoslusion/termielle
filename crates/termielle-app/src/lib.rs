//! Termielle: a Hyprland-style tiling window manager with a Caelestia shell,
//! for Windows.

mod animation;
mod bar;
mod launcher {
    pub mod calc;
    pub(crate) mod files;
    mod score;
}
mod live_wallpaper;
mod log;
pub mod runtime;
mod tasks;
mod theme;
mod toast;

pub(crate) use termielle_platform::{apartment, desktop, paths, power, win_util};
