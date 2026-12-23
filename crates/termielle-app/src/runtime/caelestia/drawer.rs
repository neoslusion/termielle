//! The layered window every slide-in panel is drawn on: its image, its place
//! on screen and its open/close glide.

use windows::Win32::Foundation::{HINSTANCE, HWND};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_TOPMOST, RegisterClassW, SW_HIDE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetWindowPos, ShowWindow, WNDCLASSW, WNDPROC,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use super::anim::{DrawerAnimator, slide_offset_px};
use super::backdrop::PanelBackdrop;
use crate::animation::FrameBuffer;
use crate::runtime::layered::present_layered;

pub(super) struct Drawer {
    pub(super) hwnd: HWND,
    pub(super) anim: DrawerAnimator,
    pub(super) frame: FrameBuffer,
    pub(super) backdrop: PanelBackdrop,
    /// Top-left corner at rest, in device pixels.
    pub(super) origin: (i32, i32),
    pub(super) scale: f32,
    /// How far from `origin` the closed panel sits, in dp.
    slide: (f32, f32),
}

impl Drawer {
    pub(super) fn new(
        class: PCWSTR,
        wndproc: WNDPROC,
        slide: (f32, f32),
    ) -> windows::core::Result<Self> {
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None)?.into() };
        let wc = WNDCLASSW {
            lpfnWndProc: wndproc,
            hInstance: instance,
            lpszClassName: class,
            ..Default::default()
        };
        let ex_style = WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        let hwnd = unsafe {
            let _ = RegisterClassW(&wc);
            CreateWindowExW(
                ex_style,
                class,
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
            )?
        };
        Ok(Self {
            hwnd,
            anim: DrawerAnimator::default(),
            frame: FrameBuffer::default(),
            backdrop: PanelBackdrop::default(),
            origin: (0, 0),
            scale: 1.0,
            slide,
        })
    }

    /// Clears the image to `w` x `h` dp for a redraw.
    pub(super) fn begin(&mut self, w: u32, h: u32, scale: f32) {
        self.scale = scale;
        let px = |v: u32| (v as f32 * scale).round() as u32;
        self.frame.resize_cleared(px(w), px(h), scale);
    }

    /// Shows the redrawn image at `origin`, slid by the current glide.
    pub(super) fn present(&mut self, origin: (i32, i32)) -> bool {
        self.origin = origin;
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
        self.backdrop.clear();
        let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
    }
}

impl Drop for Drawer {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}
