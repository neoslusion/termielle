//! The window every slide-in panel is drawn on: its image, its place on
//! screen, and its open/close spring glide.
//!
//! When `Windows.UI.Composition` is available on the shell thread, panels use
//! `WS_EX_NOREDIRECTIONBITMAP` with live GPU `HostBackdropBrush` blur and
//! DWM-driven native-Hz spring animations. Otherwise (for example, in unit-test
//! threads like `previews.rs`), they fall back to `WS_EX_LAYERED`.

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, HWND_TOPMOST, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    SetWindowPos, ShowWindow, WNDPROC, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};
use windows::core::{PCWSTR, w};

use super::anim::{DrawerAnimator, slide_offset_px};
#[cfg(test)]
use super::backdrop::PanelBackdrop;
use super::compose::ComposedPanel;
use super::panel_window::PanelWindow;
use super::{space, ui};
use crate::animation::FrameBuffer;
use crate::animation::notch::Align;
use crate::runtime::layered::present_layered;
use termielle_compose::TextStrip;

pub(super) struct Drawer {
    pub(super) hwnd: HWND,
    pub(super) anim: DrawerAnimator,
    pub(super) frame: FrameBuffer,
    /// Texts of the current drawing that fade when they change.
    texts: Vec<TextStrip>,
    composed: Option<ComposedPanel>,
    #[cfg(test)]
    pub(super) backdrop: PanelBackdrop,
    /// Top-left corner at rest, in device pixels.
    pub(super) origin: (i32, i32),
    pub(super) scale: f32,
    /// How far from `origin` the closed panel sits, in dp.
    slide: (f32, f32),
    /// Slides its whole size out from under the frame.
    from_frame: bool,
}

impl Drawer {
    pub(super) fn new(
        class: PCWSTR,
        wndproc: WNDPROC,
        slide: (f32, f32),
    ) -> windows::core::Result<Self> {
        let (hwnd, composed) = PanelWindow {
            class,
            wndproc,
            title: w!(""),
            ex_style: WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            shadow: true,
            mark_fallback: false,
        }
        .create()?;
        Ok(Self {
            hwnd,
            anim: DrawerAnimator::default(),
            frame: FrameBuffer::default(),
            texts: Vec::new(),
            composed,
            #[cfg(test)]
            backdrop: PanelBackdrop::default(),
            origin: (0, 0),
            scale: 1.0,
            slide,
            from_frame: false,
        })
    }

    pub(super) fn is_animating(&self) -> bool {
        match self.composed.as_ref() {
            Some(panel) => panel.needs_tick(&self.anim),
            None => self.anim.is_animating(),
        }
    }

    /// Slides the whole panel out from under the frame. The layered fallback
    /// can't be cut off there, so it keeps its short slide.
    pub(super) fn slide_from_frame(mut self) -> Self {
        self.from_frame = true;
        self
    }

    /// Sets an explicit physical-pixel pop-in/pop-out anchor for the panel.
    pub(super) fn set_anchor(&mut self, anchor: Option<(f32, f32)>) {
        if let Some(panel) = self.composed.as_mut() {
            panel.set_anchor(anchor);
        }
    }

    /// Triggers a subtle pop-in pulse when switching content inside an open panel.
    pub(super) fn pop_pulse(&self, anchor: Option<(f32, f32)>) {
        if let Some(panel) = self.composed.as_ref() {
            panel.pop_pulse(anchor);
        }
    }

    /// Fires a one-shot GPU radial light bloom inside `rect` (physical pixels).
    pub(super) fn bloom(
        &mut self,
        rect: (f32, f32, f32, f32),
        radius_px: f32,
        click_at: (f32, f32),
        color_bgra: [u8; 4],
    ) {
        if let Some(panel) = self.composed.as_mut() {
            panel.bloom(rect, radius_px, click_at, color_bgra);
        }
    }

    /// Clears the image to `w` x `h` dp for a redraw.
    pub(super) fn begin(&mut self, w: u32, h: u32, scale: f32) {
        self.scale = scale;
        let px = |v: u32| (v as f32 * scale).round() as u32;
        self.frame.resize_cleared(px(w), px(h), scale);
        self.texts.clear();
    }

    /// Like `ui::text`, but fades when the text in `slot` changes. The layered
    /// fallback just draws it.
    pub(super) fn fading_text(
        &mut self,
        slot: &'static str,
        s: &str,
        rect: ui::Rect,
        size: i32,
        bold: bool,
        ink: [u8; 4],
    ) {
        if self.composed.is_some() {
            let strip = ui::strip(slot, self.scale, s, rect, size, bold, ink, Align::Left);
            self.texts.push(strip);
        } else {
            ui::text(&mut self.frame, s, rect, size, bold, ink);
        }
    }

    /// Shows the redrawn image at `origin`, slid by the current glide.
    pub(super) fn present(&mut self, origin: (i32, i32)) -> bool {
        self.origin = origin;
        if let Some(panel) = self.composed.as_mut() {
            if !self.anim.is_active() {
                self.hide();
                return false;
            }
            let radius_px = ui::PANEL_RADIUS as f32 * self.scale;
            crate::runtime::log_draw_result(panel.upload(
                self.hwnd,
                &self.frame,
                origin,
                radius_px,
                false,
            ));
            crate::runtime::log_draw_result(panel.set_texts(&self.texts, None));
            if self.from_frame {
                panel.slide_from_frame(space::frame());
            }
            panel.sync_animation(&self.anim, self.slide, self.scale);
            return panel.needs_tick(&self.anim);
        }
        #[cfg(test)]
        if self.anim.is_active() {
            self.backdrop.put_under(&mut self.frame, origin);
        }
        let animating = self.glide();
        if self.anim.is_active() {
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW;
            let _ = unsafe { SetWindowPos(self.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags) };
        }
        animating
    }

    /// One animation frame; returns whether more are needed.
    pub(super) fn step(&mut self) -> bool {
        if let Some(panel) = self.composed.as_mut() {
            if panel.check_close_done(&self.anim, self.slide, self.scale) {
                self.hide();
                return false;
            }
            return panel.needs_tick(&self.anim);
        }
        self.anim.is_active() && !self.frame.pixels_pbgra.is_empty() && self.glide()
    }

    fn glide(&mut self) -> bool {
        let s = self.anim.sample();
        if !s.active {
            self.hide();
            return false;
        }
        let dx = slide_offset_px(s.progress, self.slide.0, self.scale);
        let dy = slide_offset_px(s.progress, self.slide.1, self.scale);
        let at = (self.origin.0 + dx, self.origin.1 + dy);
        let _ = present_layered(self.hwnd, &self.frame, at, s.alpha);
        s.animating
    }

    /// Hides the window and frees its image; the next open redraws it.
    pub(super) fn hide(&mut self) {
        self.anim.snap_closed();
        self.frame = FrameBuffer::default();
        self.texts.clear();
        if let Some(panel) = self.composed.as_mut() {
            panel.hide(&self.anim);
        }
        let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
    }
}

impl Drop for Drawer {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}
