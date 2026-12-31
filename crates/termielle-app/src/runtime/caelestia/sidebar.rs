//! Notification sidebar on the right edge (`TermielleCaelestiaSidebar`), after
//! Caelestia's sidebar: the notification history, newest first, with a Do Not
//! Disturb switch, "Clear all", and a close button on each notification.
//! Opened with `caelestia:sidebar` (Super+N in Caelestia's keybinds) or
//! `--ctl toggle-sidebar`.

use crate::theme::wallpaper::CaelestiaScheme;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, IDC_HAND, LoadCursorW, MA_NOACTIVATE, SetCursor, WHEEL_DELTA, WM_APP,
    WM_KEYDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST,
    WM_SETCURSOR,
};
use windows::core::{PCWSTR, w};

use super::drawer::Drawer;
use super::input::InputQueue;
use super::notifications::{self, HistoryItem};
use super::space;
use super::ui::{self, icon};

const SIDEBAR_CLASS: PCWSTR = w!("TermielleCaelestiaSidebar");
const WM_MOUSELEAVE: u32 = 0x02A3;
pub(crate) const MSG_SIDEBAR_INPUT: u32 = WM_APP + 56;

const W_DP: u32 = 340;
const HEADER_H: i32 = 26;
const CONTROLS_H: u32 = 30;
const CARD_H: i32 = 58;
const EMPTY_H: i32 = 80;
const MORE_H: i32 = 22;
const CLOSE_DP: i32 = 22;
const SLIDE_DP: f32 = 20.0;

#[derive(Clone, Copy, Debug)]
pub(crate) enum SidebarEvent {
    Hover(i32, i32),
    Leave,
    Click(i32, i32),
    /// Wheel notches; positive scrolls toward newer notifications.
    Scroll(i32),
    Dismiss,
}

thread_local! {
    static INPUT: InputQueue<SidebarEvent> = const { InputQueue::new(MSG_SIDEBAR_INPUT) };
}

pub(crate) fn drain_sidebar_events() -> Vec<SidebarEvent> {
    INPUT.with(InputQueue::drain)
}

fn push_event(ev: SidebarEvent) {
    INPUT.with(|q| q.push(ev));
}

unsafe extern "system" fn sidebar_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => {
            if let Some(hit) = super::compose::hit_test_shadow(hwnd, lparam) {
                return hit;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR => {
            if let Ok(cursor) = unsafe { LoadCursorW(None, IDC_HAND) } {
                unsafe {
                    SetCursor(Some(cursor));
                }
            }
            LRESULT(1)
        }
        WM_KEYDOWN if wparam.0 as u16 == VK_ESCAPE.0 => {
            push_event(SidebarEvent::Dismiss);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            INPUT.with(|q| q.track_leave(hwnd));
            let (x, y) = super::compose::content_xy(hwnd, lparam);
            push_event(SidebarEvent::Hover(x, y));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            INPUT.with(|q| q.left(SidebarEvent::Leave));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = super::compose::content_xy(hwnd, lparam);
            push_event(SidebarEvent::Click(x, y));
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = i32::from((wparam.0 >> 16) as u16 as i16);
            push_event(SidebarEvent::Scroll(delta / WHEEL_DELTA as i32));
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Target {
    Dnd,
    ClearAll,
    Open(u64),
    Close(u64),
}

#[derive(Clone, Copy, Debug)]
struct Hit {
    target: Target,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

/// How many cards fit in `avail_dp` of list height, and whether a
/// "+N older" line is needed for the rest.
fn fit_cards(total: usize, avail_dp: i32) -> (usize, bool) {
    let card_gap = space::gap(space::S);
    let fits = |n: i32| n * CARD_H + (n - 1).max(0) * card_gap;
    let all = total as i32;
    if fits(all) <= avail_dp {
        return (total, false);
    }
    let mut n = all;
    while n > 0 && fits(n) + card_gap + MORE_H > avail_dp {
        n -= 1;
    }
    (n as usize, true)
}

/// The slice of `total` notifications to show from `scroll`, in
/// `avail_dp` of list height: (first index, count, more below). Scrolling
/// stops once the oldest notification is in view.
fn window_cards(total: usize, scroll: usize, avail_dp: i32) -> (usize, usize, bool) {
    let card_gap = space::gap(space::S);
    let mut first = scroll.min(total.saturating_sub(1));
    loop {
        let line = if first > 0 { card_gap + MORE_H } else { 0 };
        let (shown, more) = fit_cards(total - first, avail_dp - line);
        // Past the end: step back while the cards above would still fit.
        if !more && first > 0 {
            let back_line = if first > 1 { card_gap + MORE_H } else { 0 };
            let (back_shown, back_more) = fit_cards(total - first + 1, avail_dp - back_line);
            if !back_more && back_shown == total - first + 1 {
                first -= 1;
                continue;
            }
        }
        return (first, shown, more);
    }
}

pub(crate) struct SidebarDrawer {
    pub(super) win: Drawer,
    hits: Vec<Hit>,
    hovered: Option<Target>,
    /// Index of the first notification shown; 0 is the newest.
    scroll: usize,
}

impl SidebarDrawer {
    pub(crate) fn new() -> windows::core::Result<Self> {
        Ok(Self {
            win: Drawer::new(SIDEBAR_CLASS, Some(sidebar_wndproc), (SLIDE_DP, 0.0))?
                .slide_from_frame(),
            hits: Vec::new(),
            hovered: None,
            scroll: 0,
        })
    }

    pub(crate) fn hwnd(&self) -> HWND {
        self.win.hwnd
    }

    pub(crate) fn is_open(&self) -> bool {
        self.win.anim.is_open_intent()
    }

    pub(crate) fn is_animating(&self) -> bool {
        self.win.is_animating()
    }

    pub(crate) fn toggle(&mut self) {
        if self.win.anim.is_open_intent() {
            self.win.anim.close();
            self.hovered = None;
        } else {
            self.scroll = 0;
            self.win.anim.open();
        }
    }

    pub(crate) fn hide(&mut self) {
        self.win.hide();
        self.hovered = None;
    }

    pub(crate) fn step_anim(&mut self) -> bool {
        self.win.step()
    }

    /// Handles one input event; returns `true` when the sidebar must redraw.
    pub(crate) fn handle_event(&mut self, ev: SidebarEvent) -> bool {
        let scale = self.win.scale.max(0.5);
        let to_dp = |v: i32| (v as f32 / scale).round() as i32;
        match ev {
            SidebarEvent::Dismiss => {
                self.win.anim.close();
                self.hovered = None;
                true
            }
            SidebarEvent::Leave => self.hovered.take().is_some(),
            SidebarEvent::Scroll(notches) => {
                // Clamped to the history at the next render.
                let next = if notches > 0 {
                    self.scroll.saturating_sub(notches as usize)
                } else {
                    self.scroll.saturating_add(notches.unsigned_abs() as usize)
                };
                let changed = next != self.scroll;
                self.scroll = next;
                changed
            }
            SidebarEvent::Hover(x, y) => {
                let next = self.hit_at(to_dp(x), to_dp(y));
                let changed = next != self.hovered;
                self.hovered = next;
                changed
            }
            SidebarEvent::Click(x, y) => match self.hit_at(to_dp(x), to_dp(y)) {
                Some(Target::Dnd) => {
                    notifications::set_dnd(!notifications::is_dnd());
                    true
                }
                Some(Target::ClearAll) => {
                    super::clear_notifications();
                    true
                }
                Some(Target::Open(id)) => {
                    notifications::open_notification(id);
                    true
                }
                Some(Target::Close(id)) => {
                    notifications::dismiss_notification(id);
                    true
                }
                None => false,
            },
        }
    }

    fn hit_at(&self, x: i32, y: i32) -> Option<Target> {
        self.hits
            .iter()
            .rev()
            .find(|h| x >= h.x && y >= h.y && x < h.x + h.w && y < h.y + h.h)
            .map(|h| h.target)
    }

    pub(crate) fn render(
        &mut self,
        monitor: RECT,
        scale: f32,
        edge_dp: u32,
        scheme: CaelestiaScheme,
    ) {
        if !self.win.anim.is_active() {
            return;
        }
        let (pad, gap) = (space::panel(), space::gap(space::M));
        let card_gap = space::gap(space::S);
        let (_, history) = notifications::history();
        let dnd = notifications::is_dnd();

        let mon_h_dp = ((monitor.bottom - monitor.top) as f32 / scale) as i32;
        let max_h = mon_h_dp - 2 * (edge_dp as i32 + space::frame() as i32);
        let top = pad + HEADER_H + gap + CONTROLS_H as i32 + gap;
        let avail = max_h - top - pad;
        let (first, shown, more) = window_cards(history.len(), self.scroll, avail);
        self.scroll = first;
        let newer = first > 0;
        let list_h = if history.is_empty() {
            EMPTY_H
        } else {
            let n = shown as i32;
            let lines = i32::from(newer) + i32::from(more);
            n * CARD_H + (n - 1).max(0) * card_gap + lines * (card_gap + MORE_H)
        };
        let h = (top + list_h + pad).min(max_h.max(top + EMPTY_H + pad));

        self.win.begin(W_DP, h as u32, scale);
        ui::panel(&mut self.win.frame, W_DP, h as u32, scheme);
        self.hits.clear();
        let inner_w = W_DP - 2 * pad as u32;

        let mut y = pad;
        ui::text(
            &mut self.win.frame,
            "Notifications",
            (pad, y, inner_w, HEADER_H as u32),
            ui::TITLE,
            true,
            scheme.primary,
        );
        if !history.is_empty() {
            let count = history.len().to_string();
            ui::right(
                &mut self.win.frame,
                &count,
                (pad, y, inner_w - 4, HEADER_H as u32),
                ui::BODY,
                true,
                scheme.secondary,
            );
        }
        y += HEADER_H + gap;

        let bw = (inner_w as i32 - card_gap) / 2;
        let controls = [
            (Target::Dnd, "Do not disturb", dnd),
            (Target::ClearAll, "Clear all", false),
        ];
        for (i, (target, label, active)) in controls.into_iter().enumerate() {
            let x = pad + i as i32 * (bw + card_gap);
            let hovered = self.hovered == Some(target);
            ui::button(
                &mut self.win.frame,
                label,
                (x, y, bw as u32, CONTROLS_H),
                active,
                hovered,
                scheme,
            );
            self.hits.push(Hit {
                target,
                x,
                y,
                w: bw,
                h: CONTROLS_H as i32,
            });
        }
        y += CONTROLS_H as i32 + gap;

        if history.is_empty() {
            ui::centred(
                &mut self.win.frame,
                icon::BELL,
                (pad, y + 6, inner_w, 30),
                ui::ICON_LARGE,
                false,
                scheme.accent,
            );
            ui::centred(
                &mut self.win.frame,
                "No notifications",
                (pad, y + 42, inner_w, 20),
                ui::BODY,
                false,
                scheme.secondary,
            );
        }
        let list_top = y;
        if newer {
            let label = format!("\u{2191} {first} newer");
            ui::centred(
                &mut self.win.frame,
                &label,
                (pad, y, inner_w, MORE_H as u32),
                ui::CAPTION,
                false,
                scheme.secondary,
            );
            y += MORE_H + card_gap;
        }
        let cards_top = y;
        for item in history.iter().skip(first).take(shown) {
            self.paint_card(item, y, inner_w, scheme);
            y += CARD_H + card_gap;
        }
        let cards_bottom = (y - card_gap).max(cards_top);
        if more {
            let rest = history.len() - first - shown;
            let label = format!("+{rest} older");
            ui::centred(
                &mut self.win.frame,
                &label,
                (pad, y, inner_w, MORE_H as u32),
                ui::CAPTION,
                false,
                scheme.secondary,
            );
        }
        if !history.is_empty() {
            let fade_h = 18u32;
            if newer && cards_bottom > list_top + fade_h as i32 {
                crate::animation::notch::draw_vertical_fade(
                    &mut self.win.frame,
                    (pad, cards_top, inner_w, fade_h),
                    scheme.bar_tint,
                    true,
                );
            }
            if more && cards_bottom > cards_top + fade_h as i32 {
                crate::animation::notch::draw_vertical_fade(
                    &mut self.win.frame,
                    (pad, cards_bottom - fade_h as i32, inner_w, fade_h),
                    scheme.bar_tint,
                    false,
                );
            }
        }

        let w_px = self.win.frame.width as i32;
        let edge_px = ((edge_dp as f32 + space::frame()) * scale).round() as i32;
        let origin_x = monitor.right - w_px - edge_px;
        let origin_y = monitor.top + edge_px;
        self.win.present((origin_x, origin_y));
    }

    fn paint_card(&mut self, item: &HistoryItem, y: i32, inner_w: u32, scheme: CaelestiaScheme) {
        let pad = space::panel();
        ui::card(
            &mut self.win.frame,
            (pad, y, inner_w, CARD_H as u32),
            scheme,
        );
        self.hits.push(Hit {
            target: Target::Open(item.id),
            x: pad,
            y,
            w: inner_w as i32,
            h: CARD_H,
        });
        let mut text_x = pad + 12;
        if let Some(avatar) = item.avatar.as_ref() {
            crate::animation::notch::blit_rounded_pixels(
                &mut self.win.frame,
                &avatar.pixels_pbgra,
                avatar.width,
                avatar.height,
                pad + 10,
                y + 12,
                34,
                34,
                8,
            );
            text_x += 40;
        }
        let close_x = pad + inner_w as i32 - 8 - CLOSE_DP;
        let time_w = 40;
        let title_w = (close_x - 6 - time_w - text_x).max(0) as u32;
        ui::text(
            &mut self.win.frame,
            &item.title,
            (text_x, y + 7, title_w, 20),
            ui::BODY,
            true,
            scheme.primary,
        );
        let time = format!(
            "{:02}:{:02}",
            super::services::shown_hour(item.time.0),
            item.time.1
        );
        ui::right(
            &mut self.win.frame,
            &time,
            (close_x - 4 - time_w, y + 7, time_w as u32, 20),
            ui::CAPTION,
            false,
            scheme.secondary,
        );
        let body_w = (pad + inner_w as i32 - 12 - text_x).max(0) as u32;
        ui::text(
            &mut self.win.frame,
            &item.body,
            (text_x, y + 30, body_w, 20),
            ui::CAPTION,
            false,
            scheme.secondary,
        );

        let target = Target::Close(item.id);
        let hovered = self.hovered == Some(target);
        let cy = y + 6;
        ui::icon_button(
            &mut self.win.frame,
            icon::CLOSE,
            (close_x, cy, CLOSE_DP as u32, CLOSE_DP as u32),
            ui::ICON_TINY,
            hovered,
            scheme,
        );
        self.hits.push(Hit {
            target,
            x: close_x,
            y: cy,
            w: CLOSE_DP,
            h: CLOSE_DP,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cards_fit_or_leave_room_for_the_older_line() {
        assert_eq!(fit_cards(0, 500), (0, false));
        assert_eq!(
            fit_cards(3, 3 * CARD_H + 2 * space::gap(space::S)),
            (3, false)
        );
        // One short of fitting all four: drop cards until "+N older" fits too.
        let avail = 4 * CARD_H + 3 * space::gap(space::S) - 1;
        let (n, more) = fit_cards(4, avail);
        assert!(more);
        assert!(
            n * CARD_H as usize
                + n.saturating_sub(1) * space::gap(space::S) as usize
                + (space::gap(space::S) + MORE_H) as usize
                <= avail as usize
        );
        assert_eq!(n, 3);
    }

    #[test]
    fn scrolling_walks_the_history_and_stops_at_the_oldest() {
        let avail = 3 * CARD_H + 2 * space::gap(space::S) + 2 * (space::gap(space::S) + MORE_H);
        // Top: no "newer" line, cards then "+N older".
        let (first, shown, more) = window_cards(10, 0, avail);
        assert_eq!(first, 0);
        assert!(more && shown >= 3);
        // Middle: both lines.
        let (first, shown, more) = window_cards(10, 4, avail);
        assert_eq!((first, more), (4, true));
        assert!(shown >= 1);
        // Far past the end: clamps so the oldest card is the last one shown.
        let (first, shown, more) = window_cards(10, 99, avail);
        assert!(!more);
        assert_eq!(first + shown, 10);
        assert!(shown >= 3, "the last page stays full: {shown}");
        // Everything fits: never scrolls.
        assert_eq!(window_cards(2, 5, avail), (0, 2, false));
    }
}
