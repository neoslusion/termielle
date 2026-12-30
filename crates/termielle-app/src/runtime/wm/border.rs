//! Native Windows 11 DWM window border styling.
//!
//! Instead of placing a topmost `WS_EX_LAYERED` overlay over the focused window
//! (which forces DWM to alpha-composite over the app's entire bounding rect and
//! breaks z-order over menus/popups), this uses native `DwmSetWindowAttribute`
//! (`DWMWA_BORDER_COLOR` + `DWMWA_WINDOW_CORNER_PREFERENCE`).
//!
//! Zero overlay windows, zero DWM overdraw, zero GPU/CPU overhead, and clean
//! restoration to `DWMWA_COLOR_DEFAULT` on blur or shutdown.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;

use crate::theme::wallpaper::CaelestiaScheme;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_EXTENDED_FRAME_BOUNDS, DWMWA_WINDOW_CORNER_PREFERENCE,
    DwmGetWindowAttribute, DwmSetWindowAttribute,
};
use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindow, IsWindowVisible, IsZoomed};

/// Restores Windows' default border color (`DWMWA_COLOR_DEFAULT = 0xFFFFFFFF`).
const DWMWA_COLOR_DEFAULT: u32 = 0xFFFF_FFFF;
/// Draws no border at all.
const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;

/// `DWM_WINDOW_CORNER_PREFERENCE` values from `dwmapi.h`.
const DWMWCP_DONOTROUND: u32 = 1;
const DWMWCP_ROUND: u32 = 2;
const DWMWCP_ROUNDSMALL: u32 = 3;

/// Converts a Termielle `[B, G, R, A]` color to a Win32 `COLORREF` (`0x00BBGGRR`).
#[inline]
pub(crate) fn bgra_to_colorref(bgra: [u8; 4]) -> u32 {
    u32::from(bgra[2]) | (u32::from(bgra[1]) << 8) | (u32::from(bgra[0]) << 16)
}

/// The border for windows without focus. Windows draws borders opaque, so a
/// see-through colour is mixed with the scheme's surface instead.
pub(crate) fn inactive_colorref(color: [u8; 4], surface: [u8; 4]) -> u32 {
    let alpha = u32::from(color[3]);
    if alpha == 0 {
        return DWMWA_COLOR_NONE;
    }
    let mix = |i: usize| {
        ((u32::from(color[i]) * alpha + u32::from(surface[i]) * (255 - alpha) + 127) / 255) as u8
    };
    bgra_to_colorref([mix(0), mix(1), mix(2), 255])
}

#[inline]
fn corner_pref_for_radius(corner_radius_dp: u32) -> u32 {
    if corner_radius_dp == 0 {
        DWMWCP_DONOTROUND
    } else if corner_radius_dp <= 6 {
        DWMWCP_ROUNDSMALL
    } else {
        DWMWCP_ROUND
    }
}

/// The corner radius Windows really draws, in logical pixels: it only offers
/// 0, 4 and 8.
fn drawn_window_radius(corner_radius_dp: u32) -> u32 {
    match corner_pref_for_radius(corner_radius_dp) {
        DWMWCP_DONOTROUND => 0,
        DWMWCP_ROUNDSMALL => 4,
        _ => 8,
    }
}

/// The screen frame's inner corner radius for windows asking for `window_dp`
/// corners. Caelestia's curves share a centre (window 15 + gap 10 = frame 25),
/// so the frame gives up as much radius as Windows takes from the windows.
pub(crate) fn frame_radius_dp(frame_dp: u32, window_dp: u32) -> u32 {
    let drawn = drawn_window_radius(window_dp);
    let lost = window_dp.saturating_sub(drawn);
    frame_dp.saturating_sub(lost).max(drawn.min(frame_dp))
}

/// Applies native DWM active border colors without creating any overlay window.
pub(crate) struct ActiveBorder {
    last_target: Option<HWND>,
    last_rect: Option<RECT>,
    last_colorref: Option<u32>,
    last_corner_pref: Option<u32>,
    /// The windows without focus we coloured, and how.
    inactive: HashMap<isize, u32>,
}

impl ActiveBorder {
    pub(crate) fn new() -> windows::core::Result<Self> {
        Ok(Self {
            last_target: None,
            last_rect: None,
            last_colorref: None,
            last_corner_pref: None,
            inactive: HashMap::new(),
        })
    }

    /// Colours the borders of `windows` other than `target`, and gives those
    /// coloured before but no longer listed their own border back. Call it
    /// before [`Self::sync`], which then leaves the previous target alone.
    pub(crate) fn sync_inactive(
        &mut self,
        target: Option<HWND>,
        windows: impl Iterator<Item = HWND>,
        colorref: Option<u32>,
    ) {
        let mut before = std::mem::take(&mut self.inactive);
        if let Some(colorref) = colorref {
            for hwnd in windows {
                if Some(hwnd) == target || unsafe { IsZoomed(hwnd) }.as_bool() {
                    continue;
                }
                if before.remove(&(hwnd.0 as isize)) != Some(colorref) {
                    set_border_color(hwnd, colorref);
                }
                self.inactive.insert(hwnd.0 as isize, colorref);
            }
        }
        for raw in before.into_keys() {
            reset_border_color(HWND(raw as *mut c_void));
        }
    }

    fn release(&self, hwnd: HWND) {
        if !self.inactive.contains_key(&(hwnd.0 as isize)) {
            reset_border_color(hwnd);
        }
    }

    pub(crate) fn hide(&mut self) {
        if let Some(prev) = self.last_target.take() {
            self.release(prev);
        }
        self.last_rect = None;
        self.last_colorref = None;
        self.last_corner_pref = None;
    }

    /// Updates native DWM border color & corner rounding on `target`.
    pub(crate) fn sync(
        &mut self,
        target: Option<HWND>,
        enabled: bool,
        border_width_dp: u32,
        corner_radius_dp: u32,
        scheme: CaelestiaScheme,
    ) {
        if !enabled || border_width_dp == 0 {
            self.hide();
            return;
        }
        let Some(target) = target else {
            self.hide();
            return;
        };
        unsafe {
            if !IsWindow(Some(target)).as_bool()
                || !IsWindowVisible(target).as_bool()
                || IsIconic(target).as_bool()
                || IsZoomed(target).as_bool()
            {
                self.hide();
                return;
            }
        }

        let colorref = bgra_to_colorref(scheme.accent);
        let corner_pref = corner_pref_for_radius(corner_radius_dp);

        if self.last_target == Some(target)
            && self.last_colorref == Some(colorref)
            && self.last_corner_pref == Some(corner_pref)
        {
            return;
        }

        if let Some(prev) = self.last_target {
            if prev != target {
                self.release(prev);
            }
        }

        let prev_rect = self.last_rect;
        let next_rect = extended_frame_rect(target);
        if let (Some(prev), Some(from), Some(to)) = (self.last_target, prev_rect, next_rect)
            && prev != target
            && from != to
        {
            crate::runtime::caelestia::glide_focus_border(
                from,
                to,
                drawn_window_radius(corner_radius_dp),
                border_width_dp,
            );
        }

        set_border_color(target, colorref);
        set_corner_preference(target, corner_pref);
        self.last_target = Some(target);
        self.last_rect = next_rect;
        self.last_colorref = Some(colorref);
        self.last_corner_pref = Some(corner_pref);
    }
}

fn extended_frame_rect(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            size_of::<RECT>() as u32,
        )
    }
    .ok()
    .map(|()| rect)
}

impl Drop for ActiveBorder {
    fn drop(&mut self) {
        self.sync_inactive(None, std::iter::empty(), None);
        self.hide();
    }
}

fn set_border_color(hwnd: HWND, colorref: u32) {
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return;
        }
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&colorref as *const u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        );
    }
}

fn reset_border_color(hwnd: HWND) {
    set_border_color(hwnd, DWMWA_COLOR_DEFAULT);
}

fn set_corner_preference(hwnd: HWND, pref: u32) {
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return;
        }
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&pref as *const u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_see_through_inactive_border_sinks_into_the_surface() {
        let surface = [0x18, 0x13, 0x13, 0xff];
        assert_eq!(
            inactive_colorref([0xd1, 0xc5, 0xc8, 0xff], surface),
            0x00d1_c5c8
        );
        assert_eq!(
            inactive_colorref([0xd1, 0xc5, 0xc8, 0x11], surface),
            0x0024_1f1f
        );
        assert_eq!(inactive_colorref([1, 2, 3, 0], surface), DWMWA_COLOR_NONE);
    }

    #[test]
    fn bgra_converts_to_win32_colorref_bgr() {
        // BGRA [0xAA, 0xBB, 0xCC, 0xFF] => R=0xCC, G=0xBB, B=0xAA => 0x00AA_BBCC
        assert_eq!(bgra_to_colorref([0xAA, 0xBB, 0xCC, 0xFF]), 0x00AA_BBCC);
    }

    #[test]
    fn corner_radius_maps_to_dwm_preference() {
        assert_eq!(corner_pref_for_radius(0), DWMWCP_DONOTROUND);
        assert_eq!(corner_pref_for_radius(4), DWMWCP_ROUNDSMALL);
        assert_eq!(corner_pref_for_radius(15), DWMWCP_ROUND);
    }

    #[test]
    fn frame_corner_shares_its_centre_with_the_window_corner() {
        // Caelestia's defaults: 8 as drawn by Windows, plus the gap of 10.
        assert_eq!(frame_radius_dp(25, 15), 18);
        assert_eq!(frame_radius_dp(18, 8), 18, "already matching");
        assert_eq!(frame_radius_dp(0, 15), 0, "square stays square");
        assert_eq!(frame_radius_dp(10, 15), 8, "never sharper than the window");
        assert_eq!(frame_radius_dp(25, 0), 25);
    }
}
