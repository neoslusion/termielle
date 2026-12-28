//! Caelestia right-edge Volume OSD pill (`TermielleCaelestiaOsd`).
//!
//! Appears automatically whenever system audio volume or mute state changes,
//! showing a vertical accent progress bar and percentage, then auto-hides
//! cleanly after 1.6 seconds (click-through, zero idle CPU).

use crate::animation::FrameBuffer;
use crate::animation::notch::draw_rounded_rect;
use crate::bar::volume::VolumeSnapshot;
use crate::runtime::layered::present_layered;
use crate::theme::wallpaper::CaelestiaScheme;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, HTTRANSPARENT, HWND_TOPMOST, LWA_ALPHA,
    MA_NOACTIVATE, RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_SHOWWINDOW, SetLayeredWindowAttributes, SetWindowPos, ShowWindow,
    WM_MOUSEACTIVATE, WM_NCHITTEST, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use super::anim::{DrawerAnimator, slide_offset_px};
use super::compose::{self, ComposedPanel};
use super::ui::{self, icon};

const OSD_CLASS: PCWSTR = w!("TermielleCaelestiaOsd");
const OSD_W_DP: u32 = 44;
const OSD_H_DP: u32 = 168;
const OSD_SLIDE_DP: f32 = 18.0;
/// How long the pill stays up after the last change, in ms.
pub(super) const HOLD_MS: u32 = 1600;

unsafe extern "system" fn osd_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Top and bottom of the pill, centred on the right edge.
pub(crate) fn vertical_span(monitor: RECT, scale: f32) -> (i32, i32) {
    let h_px = (OSD_H_DP as f32 * scale).round() as i32;
    let top = monitor.top + (monitor.bottom - monitor.top - h_px) / 2;
    (top, top + h_px)
}

pub(crate) struct VolumeOsd {
    hwnd: HWND,
    visible: bool,
    anim: DrawerAnimator,
    target_origin: (i32, i32),
    last_scale: f32,
    frame: FrameBuffer,
    composed: Option<ComposedPanel>,
}

impl VolumeOsd {
    pub(crate) fn new() -> windows::core::Result<Self> {
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None)?.into() };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(osd_wndproc),
            hInstance: instance,
            lpszClassName: OSD_CLASS,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }
        let layered_style =
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        let create = |ex_style| unsafe {
            CreateWindowExW(
                ex_style,
                OSD_CLASS,
                w!(""),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(instance),
                None,
            )
        };
        let (hwnd, composed) = if compose::is_available() {
            let h = create(layered_style | WS_EX_NOREDIRECTIONBITMAP)?;
            let _ = unsafe { SetLayeredWindowAttributes(h, COLORREF(0), 255, LWA_ALPHA) };
            compose::configure_composed_window(h);
            match ComposedPanel::new(h) {
                Ok(mut panel) => {
                    panel.set_shadow(true);
                    (h, Some(panel))
                }
                Err(_) => {
                    let _ = unsafe { DestroyWindow(h) };
                    let fallback = create(layered_style)?;
                    crate::win_util::mark_shell_overlay(fallback);
                    (fallback, None)
                }
            }
        } else {
            let fallback = create(layered_style)?;
            crate::win_util::mark_shell_overlay(fallback);
            (fallback, None)
        };
        Ok(Self {
            hwnd,
            visible: false,
            anim: DrawerAnimator::default(),
            target_origin: (0, 0),
            last_scale: 1.0,
            frame: FrameBuffer::default(),
            composed,
        })
    }

    pub(crate) fn hide(&mut self) {
        self.anim.snap_closed();
        self.frame = FrameBuffer::default();
        if let Some(panel) = self.composed.as_mut() {
            panel.hide(&self.anim);
        }
        if self.visible {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
        }
    }

    pub(crate) fn is_animating(&self) -> bool {
        match self.composed.as_ref() {
            Some(panel) => panel.needs_tick(&self.anim),
            None => self.anim.is_animating(),
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.anim.is_open_intent()
    }

    pub(crate) fn step_anim(&mut self) -> bool {
        if let Some(panel) = self.composed.as_mut() {
            if panel.check_close_done(&self.anim, (OSD_SLIDE_DP, 0.0), self.last_scale) {
                self.hide();
                return false;
            }
            return panel.needs_tick(&self.anim);
        }
        if !self.anim.is_active() || self.frame.pixels_pbgra.is_empty() {
            return false;
        }
        let s = self.anim.sample();
        if s.just_closed || !s.active {
            // Fully closed: free the image; the next open redraws it.
            self.frame = FrameBuffer::default();
            if self.visible {
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
                self.visible = false;
            }
            return false;
        }
        let dx = slide_offset_px(s.progress, OSD_SLIDE_DP, self.last_scale);
        let _ = present_layered(
            self.hwnd,
            &self.frame,
            (self.target_origin.0 + dx, self.target_origin.1),
            s.alpha,
        );
        s.animating
    }

    /// Opens the pill showing `vol`. Returns true when it opened; the caller
    /// arms the hide timer.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn show(
        &mut self,
        vol: VolumeSnapshot,
        mic: Option<VolumeSnapshot>,
        brightness: Option<u8>,
        monitor: RECT,
        scale: f32,
        right_offset_dp: u32,
        scheme: CaelestiaScheme,
    ) {
        self.anim.open();
        self.render(
            vol,
            mic,
            brightness,
            monitor,
            scale,
            right_offset_dp,
            scheme,
        );
    }

    /// Starts closing the pill once its hold time is over.
    pub(crate) fn expire(&mut self) {
        self.anim.close();
    }

    #[allow(clippy::too_many_arguments)]
    fn render(
        &mut self,
        vol: VolumeSnapshot,
        mic: Option<VolumeSnapshot>,
        brightness: Option<u8>,
        monitor: RECT,
        scale: f32,
        right_offset_dp: u32,
        scheme: CaelestiaScheme,
    ) {
        let columns = 1 + u32::from(mic.is_some()) + u32::from(brightness.is_some());
        let w_dp = OSD_W_DP * columns;
        let w_px = (w_dp as f32 * scale).round() as u32;
        let h_px = (OSD_H_DP as f32 * scale).round() as u32;
        let total = (w_px as usize).saturating_mul(h_px as usize) * 4;
        self.frame.width = w_px;
        self.frame.height = h_px;
        self.frame.scale = scale;
        self.frame.pixels_pbgra.resize(total, 0);
        self.frame.pixels_pbgra.fill(0);

        ui::fill(
            &mut self.frame,
            (0, 0, w_dp, OSD_H_DP),
            OSD_W_DP / 2,
            ui::tint(scheme, 250),
        );

        let muted = vol.muted || vol.level == 0;
        self.draw_level(
            0,
            if muted { icon::MUTED } else { icon::VOLUME },
            vol.level,
            vol.muted,
            scheme,
        );
        let mut x = OSD_W_DP as i32;
        if let Some(mic) = mic {
            self.draw_level(x, icon::MIC, mic.level, mic.muted, scheme);
            x += OSD_W_DP as i32;
        }
        if let Some(level) = brightness {
            self.draw_level(x, icon::BRIGHTNESS, level, false, scheme);
        }

        self.last_scale = scale;
        let origin_x =
            monitor.right - w_px as i32 - (right_offset_dp as f32 * scale).round() as i32 - 10;
        let origin_y = vertical_span(monitor, scale).0;
        self.target_origin = (origin_x, origin_y);
        if let Some(panel) = self.composed.as_mut() {
            let radius_px = (OSD_W_DP / 2) as f32 * scale;
            let _ = panel.upload_with_backdrop(
                self.hwnd,
                &self.frame,
                (origin_x, origin_y),
                radius_px,
                false,
                true,
            );
            panel.sync_animation(&self.anim, (OSD_SLIDE_DP, 0.0), scale);
            self.visible = true;
            return;
        }
        let s = self.anim.sample();
        let dx = slide_offset_px(s.progress, OSD_SLIDE_DP, scale);
        let _ = present_layered(self.hwnd, &self.frame, (origin_x + dx, origin_y), s.alpha);
        if !self.visible {
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            self.visible = true;
        }
    }
}

impl VolumeOsd {
    /// One column of the pill at `x`: glyph, vertical level track, percent.
    fn draw_level(
        &mut self,
        x: i32,
        glyph: &str,
        level: u8,
        dimmed: bool,
        scheme: CaelestiaScheme,
    ) {
        let glyph_color = if dimmed {
            scheme.secondary
        } else {
            scheme.accent
        };
        ui::centred(
            &mut self.frame,
            glyph,
            (x, 9, OSD_W_DP, 22),
            ui::ICON_ROW,
            false,
            glyph_color,
        );
        let (track_x, track_y, track_w, track_h) = (x + 15, 36i32, 14u32, 98u32);
        draw_rounded_rect(
            &mut self.frame,
            track_x,
            track_y,
            track_w,
            track_h,
            7,
            scheme.raised,
            [0; 4],
        );
        let fill_h = ((track_h as f32) * (level.min(100) as f32 / 100.0)).round() as u32;
        if fill_h > 0 && !dimmed {
            let fill_y = track_y + (track_h - fill_h) as i32;
            draw_rounded_rect(
                &mut self.frame,
                track_x,
                fill_y,
                track_w,
                fill_h.max(6).min(track_h),
                7,
                scheme.accent,
                [0; 4],
            );
        }
        ui::centred(
            &mut self.frame,
            &level.min(100).to_string(),
            (x, OSD_H_DP as i32 - 28, OSD_W_DP, 20),
            ui::CAPTION,
            true,
            scheme.primary,
        );
    }
}

impl Drop for VolumeOsd {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
