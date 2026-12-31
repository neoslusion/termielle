//! GPU spring-animated frosted-glass tooltip pill (`TermielleCaelestiaTooltip`)
//! shown beside hovered bar and tray items that do not open a full popout.

use crate::animation::notch::draw_rounded_rect;
use crate::animation::text_metrics;
use crate::theme::wallpaper::CaelestiaScheme;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, HTTRANSPARENT, MA_NOACTIVATE, WM_MOUSEACTIVATE, WM_NCHITTEST,
};
use windows::core::{PCWSTR, w};

use super::drawer::Drawer;
use super::space;
use super::ui;

const TOOLTIP_CLASS: PCWSTR = w!("TermielleCaelestiaTooltip");
const HEIGHT_DP: u32 = 28;
const MAX_W_DP: u32 = 260;
const SLIDE_DP: f32 = 8.0;

unsafe extern "system" fn tooltip_wndproc(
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

pub(crate) struct Tooltip {
    pub(super) win: Drawer,
    text: String,
    anchor_y: i32,
}

impl Tooltip {
    pub(crate) fn new() -> windows::core::Result<Self> {
        Ok(Self {
            win: Drawer::new(TOOLTIP_CLASS, Some(tooltip_wndproc), (-SLIDE_DP, 0.0))?,
            text: String::new(),
            anchor_y: 0,
        })
    }

    pub(crate) fn is_open(&self) -> bool {
        self.win.anim.is_open_intent()
    }

    pub(crate) fn is_animating(&self) -> bool {
        self.win.is_animating()
    }

    pub(crate) fn show(&mut self, text: String, anchor_y: i32) -> bool {
        if self.win.anim.is_open_intent() && self.text == text && self.anchor_y == anchor_y {
            return false;
        }
        self.text = text;
        self.anchor_y = anchor_y;
        if !self.win.anim.is_open_intent() {
            self.win.anim.open();
        }
        true
    }

    pub(crate) fn close(&mut self) {
        if self.win.anim.is_open_intent() {
            self.win.anim.close();
        }
    }

    pub(crate) fn hide(&mut self) {
        self.win.hide();
    }

    pub(crate) fn step_anim(&mut self) -> bool {
        self.win.step()
    }

    pub(crate) fn render(
        &mut self,
        monitor: RECT,
        scale: f32,
        left_inset_dp: u32,
        scheme: CaelestiaScheme,
    ) {
        if !self.win.anim.is_active() || self.text.is_empty() {
            return;
        }
        let measured = text_metrics::width(&self.text, ui::CAPTION, false, scale);
        let pad_x = space::pad(space::M) as u32;
        let w_dp = (measured + pad_x * 2).clamp(48, MAX_W_DP);
        self.win.begin(w_dp, HEIGHT_DP, scale);
        draw_rounded_rect(
            &mut self.win.frame,
            0,
            0,
            w_dp,
            HEIGHT_DP,
            HEIGHT_DP / 2,
            ui::tint(scheme, 246),
            ui::CLEAR,
        );
        ui::centred(
            &mut self.win.frame,
            &self.text,
            (pad_x as i32, 0, w_dp.saturating_sub(pad_x * 2), HEIGHT_DP),
            ui::CAPTION,
            false,
            scheme.primary,
        );
        let h_px = self.win.frame.height as i32;
        let origin_x = monitor.left + ((left_inset_dp + 6) as f32 * scale).round() as i32;
        let origin_y = (self.anchor_y - h_px / 2).clamp(
            monitor.top + 8,
            (monitor.bottom - h_px - 8).max(monitor.top + 8),
        );
        self.win.set_anchor(Some((0.0, h_px as f32 * 0.5)));
        self.win.present((origin_x, origin_y));
    }
}
