//! Live rounded Workspace Overview (`Super+Tab`, `TermielleCaelestiaOverview`):
//! frosted-glass overlay showing active workspaces and their windows with live
//! DWM thumbnails (`LivePreview`), type-to-filter navigation, click-to-focus,
//! and quick workspace switching/moving (`1..9` / `Shift+1..9`).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::animation::FrameBuffer;
use crate::animation::notch::draw_rounded_rect;
use crate::runtime::layered::present_layered;
use crate::runtime::wm::{self, WmCommand};
use crate::theme::wallpaper::CaelestiaScheme;
use termielle_wm::snapshot::{ClientInfo, WindowId};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetFocus, SetFocus, VK_BACK, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RETURN,
    VK_RIGHT, VK_SHIFT, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, GetForegroundWindow,
    GetWindowRect, HC_ACTION, HHOOK, HWND_TOPMOST, IDC_HAND, LoadCursorW, MSLLHOOKSTRUCT,
    RegisterClassW, SW_HIDE, SW_SHOW, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetCursor,
    SetForegroundWindow, SetWindowPos, SetWindowsHookExW, ShowWindow, UnhookWindowsHookEx,
    WA_INACTIVE, WH_MOUSE_LL, WM_ACTIVATE, WM_APP, WM_CHAR, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCHITTEST, WM_RBUTTONDOWN, WM_SETCURSOR, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use super::anim::{DrawerAnimator, slide_offset_px};
use super::compose::{self, ComposedPanel};
use super::input::InputQueue;
use super::preview::LivePreview;
use super::ui::{self, icon};

const OVERVIEW_CLASS: PCWSTR = w!("TermielleCaelestiaOverview");
const SLIDE_DP: f32 = 16.0;
const MAX_PREVIEWS: usize = 12;
const PAD_DP: i32 = 22;
const HEADER_H_DP: i32 = 40;
const CARD_GAP_DP: i32 = 12;
const WS_HEADER_H_DP: i32 = 24;
const WS_GAP_DP: i32 = 16;

pub(crate) const MSG_OVERVIEW_INPUT: u32 = WM_APP + 67;

#[derive(Clone, Debug)]
pub(crate) enum OverviewEvent {
    Char(char),
    Backspace,
    Move(i32),
    Activate,
    SwitchWs(u8),
    MoveToWs(u8),
    Dismiss,
    Hover(i32, i32),
    Click(i32, i32),
}

thread_local! {
    static OVERVIEW_HWND: RefCell<HWND> = RefCell::new(HWND::default());
    static INPUT: InputQueue<OverviewEvent> = const { InputQueue::new(MSG_OVERVIEW_INPUT) };
}

pub(crate) fn drain_overview_events() -> Vec<OverviewEvent> {
    INPUT.with(InputQueue::drain)
}

fn push_event(ev: OverviewEvent) {
    INPUT.with(|q| q.push(ev));
}

unsafe extern "system" fn outside_click_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && matches!(wparam.0 as u32, WM_LBUTTONDOWN | WM_RBUTTONDOWN) {
        let pt = unsafe { (*(lparam.0 as *const MSLLHOOKSTRUCT)).pt };
        let hwnd = OVERVIEW_HWND.with(|c| *c.borrow());
        let mut rect = RECT::default();
        let pad = compose::shadow_inset(hwnd);
        let inside = unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok()
            && (rect.left + pad..rect.right - pad).contains(&pt.x)
            && (rect.top + pad..rect.bottom - pad).contains(&pt.y);
        if !inside {
            push_event(OverviewEvent::Dismiss);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn overview_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => {
            if let Some(hit) = compose::hit_test_shadow(hwnd, lparam) {
                return hit;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_SETCURSOR => {
            if let Ok(cursor) = unsafe { LoadCursorW(None, IDC_HAND) } {
                unsafe {
                    SetCursor(Some(cursor));
                }
            }
            LRESULT(1)
        }
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE {
                push_event(OverviewEvent::Dismiss);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            let shift = (unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) } as u16 & 0x8000) != 0;
            if vk == VK_ESCAPE.0 {
                push_event(OverviewEvent::Dismiss);
                return LRESULT(0);
            }
            if vk == VK_RETURN.0 {
                push_event(OverviewEvent::Activate);
                return LRESULT(0);
            }
            if vk == VK_BACK.0 {
                push_event(OverviewEvent::Backspace);
                return LRESULT(0);
            }
            if vk == VK_LEFT.0 || vk == VK_UP.0 {
                push_event(OverviewEvent::Move(-1));
                return LRESULT(0);
            }
            if vk == VK_RIGHT.0 || vk == VK_DOWN.0 || vk == VK_TAB.0 {
                push_event(OverviewEvent::Move(1));
                return LRESULT(0);
            }
            if (u16::from(b'1')..=u16::from(b'9')).contains(&vk) {
                let ws = (vk - u16::from(b'0')) as u8;
                if shift {
                    push_event(OverviewEvent::MoveToWs(ws));
                    return LRESULT(0);
                }
                push_event(OverviewEvent::SwitchWs(ws));
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CHAR => {
            let unit = wparam.0 as u16;
            if let Some(ch) = char::from_u32(u32::from(unit))
                && ch >= ' '
                && !ch.is_ascii_digit()
            {
                push_event(OverviewEvent::Char(ch));
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = compose::content_xy(hwnd, lparam);
            push_event(OverviewEvent::Hover(x, y));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = compose::content_xy(hwnd, lparam);
            push_event(OverviewEvent::Click(x, y));
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[derive(Clone, Debug)]
struct CardHit {
    window: WindowId,
    workspace: u8,
    rect_dp: (i32, i32, u32, u32),
}

#[derive(Clone, Copy, Debug)]
struct WsHeaderHit {
    workspace: u8,
    rect_dp: (i32, i32, u32, u32),
}

pub(crate) struct WorkspaceOverview {
    hwnd: HWND,
    visible: bool,
    anim: DrawerAnimator,
    composed: Option<ComposedPanel>,
    frame: FrameBuffer,
    last_scale: f32,
    target_origin: (i32, i32),
    previous_fg: Option<HWND>,
    outside_hook: Option<HHOOK>,
    clicked_away_at: Option<Instant>,
    focus_tries: u8,
    filter: String,
    selected: usize,
    cards: Vec<CardHit>,
    ws_headers: Vec<WsHeaderHit>,
    previews: Vec<(LivePreview, Option<(isize, RECT)>)>,
}

impl WorkspaceOverview {
    pub(crate) fn new() -> windows::core::Result<Self> {
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None)?.into() };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(overview_wndproc),
            hInstance: instance,
            lpszClassName: OVERVIEW_CLASS,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }
        let base_style = WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        let create = |ex_style| unsafe {
            CreateWindowExW(
                ex_style,
                OVERVIEW_CLASS,
                w!("Workspace Overview"),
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
            let h = create(base_style | WS_EX_NOREDIRECTIONBITMAP)?;
            compose::configure_composed_window(h);
            match ComposedPanel::new(h) {
                Ok(mut panel) => {
                    panel.set_shadow(true);
                    (h, Some(panel))
                }
                Err(_) => {
                    let _ = unsafe { DestroyWindow(h) };
                    (create(base_style | WS_EX_LAYERED)?, None)
                }
            }
        } else {
            (create(base_style | WS_EX_LAYERED)?, None)
        };
        Ok(Self {
            hwnd,
            visible: false,
            anim: DrawerAnimator::default(),
            composed,
            frame: FrameBuffer::default(),
            last_scale: 1.0,
            target_origin: (0, 0),
            previous_fg: None,
            outside_hook: None,
            clicked_away_at: None,
            focus_tries: 0,
            filter: String::new(),
            selected: 0,
            cards: Vec::new(),
            ws_headers: Vec::new(),
            previews: Vec::new(),
        })
    }

    pub(crate) fn is_visible(&self) -> bool {
        self.visible
    }

    pub(crate) fn is_animating(&self) -> bool {
        self.focus_tries > 0
            || match self.composed.as_ref() {
                Some(p) => p.needs_tick(&self.anim),
                None => self.anim.is_animating(),
            }
    }

    pub(crate) fn toggle(&mut self) -> bool {
        let just_away = self
            .clicked_away_at
            .is_some_and(|at| at.elapsed() < Duration::from_millis(300));
        if !self.visible && just_away {
            return false;
        }
        if self.visible {
            self.hide(true);
        } else {
            self.open();
        }
        self.visible
    }

    fn open(&mut self) {
        let fg = unsafe { GetForegroundWindow() };
        self.previous_fg = if !fg.0.is_null() && fg != self.hwnd {
            Some(fg)
        } else {
            None
        };
        self.filter.clear();
        self.selected = 0;
        self.visible = true;
        self.anim.open();
        if self.outside_hook.is_none() {
            OVERVIEW_HWND.with(|c| *c.borrow_mut() = self.hwnd);
            self.outside_hook =
                unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(outside_click_proc), None, 0) }.ok();
        }
    }

    pub(crate) fn hide(&mut self, restore_focus: bool) {
        if !self.visible {
            return;
        }
        self.visible = false;
        self.focus_tries = 0;
        self.release_previews();
        self.remove_hook();
        self.anim.close();
        unsafe {
            if restore_focus && let Some(prev) = self.previous_fg.take() {
                let _ = SetForegroundWindow(prev);
            } else {
                self.previous_fg = None;
            }
        }
    }

    pub(crate) fn hide_immediate(&mut self) {
        self.visible = false;
        self.focus_tries = 0;
        self.release_previews();
        self.remove_hook();
        self.anim.snap_closed();
        self.frame = FrameBuffer::default();
        if let Some(p) = self.composed.as_mut() {
            p.hide(&self.anim);
        }
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }

    fn release_previews(&mut self) {
        for (p, state) in &mut self.previews {
            p.release();
            *state = None;
        }
    }

    fn remove_hook(&mut self) {
        if let Some(hook) = self.outside_hook.take() {
            let _ = unsafe { UnhookWindowsHookEx(hook) };
        }
    }

    fn keep_focus(&mut self) {
        const MAX_TRIES: u8 = 8;
        if self.focus_tries == 0 || !self.visible {
            return;
        }
        if unsafe { GetForegroundWindow() } == self.hwnd {
            if unsafe { GetFocus() } != self.hwnd {
                let _ = unsafe { SetFocus(Some(self.hwnd)) };
            }
            self.focus_tries = 0;
        } else if self.focus_tries >= MAX_TRIES {
            self.focus_tries = 0;
        } else {
            self.focus_tries += 1;
            let _ = crate::runtime::layered::force_foreground(self.hwnd);
        }
    }

    pub(crate) fn step_anim(&mut self) -> bool {
        self.keep_focus();
        if let Some(panel) = self.composed.as_mut() {
            if panel.check_close_done(&self.anim, (0.0, SLIDE_DP), self.last_scale) {
                self.anim.snap_closed();
                self.frame = FrameBuffer::default();
                panel.hide(&self.anim);
                self.release_previews();
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
                return false;
            }
            return self.focus_tries > 0 || panel.needs_tick(&self.anim);
        }
        if !self.anim.is_active() || self.frame.pixels_pbgra.is_empty() {
            return false;
        }
        let s = self.anim.sample();
        if s.just_closed || !s.active {
            self.frame = FrameBuffer::default();
            self.release_previews();
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            return false;
        }
        let dy = slide_offset_px(s.progress, SLIDE_DP, self.last_scale);
        let _ = present_layered(
            self.hwnd,
            &self.frame,
            (self.target_origin.0, self.target_origin.1 + dy),
            s.alpha,
        );
        self.focus_tries > 0 || s.animating
    }

    pub(crate) fn handle_event(&mut self, ev: OverviewEvent) -> bool {
        if !self.visible {
            return false;
        }
        let inv = 1.0 / self.last_scale.max(0.5);
        match ev {
            OverviewEvent::Dismiss => {
                self.clicked_away_at = Some(Instant::now());
                self.hide(false);
                false
            }
            OverviewEvent::Char(c) => {
                if self.filter.chars().count() < 48 {
                    self.filter.push(c);
                    self.selected = 0;
                    return true;
                }
                false
            }
            OverviewEvent::Backspace => {
                if self.filter.pop().is_some() {
                    self.selected = 0;
                    return true;
                }
                false
            }
            OverviewEvent::Move(delta) => {
                let len = self.cards.len();
                if len == 0 {
                    return false;
                }
                let next = (self.selected as i32 + delta).rem_euclid(len as i32) as usize;
                if next != self.selected {
                    self.selected = next;
                    return true;
                }
                false
            }
            OverviewEvent::Activate => {
                if let Some(card) = self.cards.get(self.selected).cloned() {
                    self.hide(false);
                    let _ = wm::dispatch(WmCommand::SwitchWorkspace(card.workspace));
                    let _ = wm::dispatch(WmCommand::FocusWindow(card.window));
                } else {
                    self.hide(true);
                }
                false
            }
            OverviewEvent::SwitchWs(ws) => {
                if self.filter.is_empty() {
                    self.hide(false);
                    let _ = wm::dispatch(WmCommand::SwitchWorkspace(ws));
                    false
                } else {
                    self.filter.push(char::from(b'0' + ws));
                    self.selected = 0;
                    true
                }
            }
            OverviewEvent::MoveToWs(ws) => {
                if let Some(card) = self.cards.get(self.selected).cloned() {
                    let _ = wm::dispatch(WmCommand::FocusWindow(card.window));
                    let _ = wm::dispatch(WmCommand::MoveToWorkspace {
                        target: ws,
                        follow: false,
                    });
                    return true;
                }
                false
            }
            OverviewEvent::Hover(x, y) => {
                let lx = (x as f32 * inv).round() as i32;
                let ly = (y as f32 * inv).round() as i32;
                if let Some(idx) = self.cards.iter().position(|c| hit(c.rect_dp, lx, ly))
                    && idx != self.selected
                {
                    self.selected = idx;
                    return true;
                }
                false
            }
            OverviewEvent::Click(x, y) => {
                let lx = (x as f32 * inv).round() as i32;
                let ly = (y as f32 * inv).round() as i32;
                if let Some(card) = self.cards.iter().find(|c| hit(c.rect_dp, lx, ly)).cloned() {
                    self.hide(false);
                    let _ = wm::dispatch(WmCommand::SwitchWorkspace(card.workspace));
                    let _ = wm::dispatch(WmCommand::FocusWindow(card.window));
                    return false;
                }
                if let Some(hdr) = self
                    .ws_headers
                    .iter()
                    .find(|h| hit(h.rect_dp, lx, ly))
                    .copied()
                {
                    self.hide(false);
                    let _ = wm::dispatch(WmCommand::SwitchWorkspace(hdr.workspace));
                }
                false
            }
        }
    }

    pub(crate) fn present(
        &mut self,
        monitor: RECT,
        scale: f32,
        left_inset_dp: u32,
        scheme: CaelestiaScheme,
        activate_focus: bool,
    ) {
        if !self.visible {
            return;
        }
        self.last_scale = scale;
        let mon_w_dp = ((monitor.right - monitor.left) as f32 / scale).round() as u32;
        let mon_h_dp = ((monitor.bottom - monitor.top) as f32 / scale).round() as u32;
        let w_dp = ((mon_w_dp as f32 * 0.78).round() as u32).clamp(520, 1280);
        let h_dp = ((mon_h_dp as f32 * 0.72).round() as u32).clamp(360, 820);
        let w_px = (w_dp as f32 * scale).round() as u32;
        let h_px = (h_dp as f32 * scale).round() as u32;
        let left_px = (left_inset_dp as f32 * scale).round() as i32;
        let avail_w = (monitor.right - monitor.left - left_px).max(w_px as i32);
        let origin_x = monitor.left + left_px + (avail_w - w_px as i32) / 2;
        let origin_y = monitor.top + ((monitor.bottom - monitor.top - h_px as i32) / 2).max(12);
        self.target_origin = (origin_x, origin_y);

        let snap = wm::latest_snapshot();
        let clients = wm::latest_clients();
        let filter_lower = self.filter.to_lowercase();
        let live_ids: std::collections::HashSet<isize> =
            clients.iter().map(|c| c.window.0).collect();

        let mut grouped: BTreeMap<u8, Vec<ClientInfo>> = BTreeMap::new();
        if filter_lower.is_empty() {
            grouped.entry(snap.active_workspace.max(1)).or_default();
        }
        for c in clients {
            if c.special_workspace.is_some() {
                continue;
            }
            if !filter_lower.is_empty()
                && !c.title.to_lowercase().contains(&filter_lower)
                && !c.class.to_lowercase().contains(&filter_lower)
            {
                continue;
            }
            grouped.entry(c.workspace_id.max(1)).or_default().push(c);
        }

        self.frame.resize_cleared(w_px, h_px, scale);
        ui::panel(&mut self.frame, w_dp, h_dp, scheme);
        self.cards.clear();
        self.ws_headers.clear();

        // Header bar with title and live filter indicator.
        let inner_w = w_dp.saturating_sub(PAD_DP as u32 * 2);
        ui::text(
            &mut self.frame,
            "Workspace Overview",
            (PAD_DP, PAD_DP - 4, 240, HEADER_H_DP as u32),
            ui::LARGE,
            true,
            scheme.primary,
        );
        let hint = if self.filter.is_empty() {
            "Type to filter · 1-9 switch · Shift+1-9 move · Esc close".to_owned()
        } else {
            format!("Filter: {}", self.filter)
        };
        ui::right(
            &mut self.frame,
            &hint,
            (
                PAD_DP + 240,
                PAD_DP - 4,
                inner_w.saturating_sub(240),
                HEADER_H_DP as u32,
            ),
            ui::CAPTION,
            false,
            if self.filter.is_empty() {
                scheme.secondary
            } else {
                scheme.accent
            },
        );

        let mut y = PAD_DP + HEADER_H_DP + 6;
        let max_y = h_dp as i32 - PAD_DP;
        let mut flat_idx = 0usize;
        let cols = 3usize;
        let card_w = (inner_w.saturating_sub(CARD_GAP_DP as u32 * (cols as u32 - 1))) / cols as u32;
        let card_h = ((card_w as f32 * 0.56).round() as u32).clamp(112, 176);

        let mut preview_slots: Vec<(isize, (i32, i32, u32, u32))> = Vec::new();
        for (ws_id, wins) in grouped {
            if y + WS_HEADER_H_DP + 24 > max_y {
                break;
            }
            let is_active = ws_id == snap.active_workspace;
            let badge_w = 116u32;
            draw_rounded_rect(
                &mut self.frame,
                PAD_DP,
                y,
                badge_w,
                WS_HEADER_H_DP as u32,
                12,
                if is_active {
                    scheme.accent
                } else {
                    scheme.surface
                },
                ui::CLEAR,
            );
            ui::centred(
                &mut self.frame,
                &format!("Workspace {ws_id}"),
                (PAD_DP, y, badge_w, WS_HEADER_H_DP as u32),
                ui::CAPTION,
                true,
                if is_active {
                    scheme.on_accent
                } else {
                    scheme.primary
                },
            );
            self.ws_headers.push(WsHeaderHit {
                workspace: ws_id,
                rect_dp: (PAD_DP, y, badge_w, WS_HEADER_H_DP as u32),
            });
            y += WS_HEADER_H_DP + 8;

            if wins.is_empty() {
                ui::fill(&mut self.frame, (PAD_DP, y, card_w, 54), 14, scheme.surface);
                ui::centred(
                    &mut self.frame,
                    "Empty workspace",
                    (PAD_DP, y, card_w, 54),
                    ui::CAPTION,
                    false,
                    scheme.secondary,
                );
                y += 54 + WS_GAP_DP;
                continue;
            }

            let rows = wins.len().div_ceil(cols);
            for r in 0..rows {
                if y + card_h as i32 > max_y {
                    break;
                }
                for c_idx in 0..cols {
                    let Some(client) = wins.get(r * cols + c_idx) else {
                        break;
                    };
                    let cx = PAD_DP + c_idx as i32 * (card_w as i32 + CARD_GAP_DP);
                    let selected = flat_idx == self.selected;
                    let fill = if selected {
                        scheme.selection
                    } else {
                        scheme.surface
                    };
                    draw_rounded_rect(
                        &mut self.frame,
                        cx,
                        y,
                        card_w,
                        card_h,
                        14,
                        fill,
                        if selected { scheme.accent } else { ui::CLEAR },
                    );
                    let preview_dp = (
                        cx + 6,
                        y + 6,
                        card_w.saturating_sub(12),
                        card_h.saturating_sub(34),
                    );
                    draw_rounded_rect(
                        &mut self.frame,
                        preview_dp.0,
                        preview_dp.1,
                        preview_dp.2,
                        preview_dp.3,
                        10,
                        scheme.raised,
                        ui::CLEAR,
                    );
                    let icons = super::window_icons::icons_for(&[client.window.0], &live_ids);
                    if let Some(ic) = icons.first() {
                        crate::animation::notch::blit_scaled(
                            &mut self.frame,
                            ic,
                            preview_dp.0 + (preview_dp.2 as i32 - 32) / 2,
                            preview_dp.1 + (preview_dp.3 as i32 - 32) / 2,
                            32,
                            32,
                        );
                    } else {
                        ui::centred(
                            &mut self.frame,
                            icon::WINDOW,
                            preview_dp,
                            ui::ICON_LARGE,
                            false,
                            scheme.secondary,
                        );
                    }
                    let label = if client.title.is_empty() {
                        &client.class
                    } else {
                        &client.title
                    };
                    ui::text(
                        &mut self.frame,
                        label,
                        (
                            cx + 10,
                            y + card_h as i32 - 24,
                            card_w.saturating_sub(20),
                            18,
                        ),
                        ui::CAPTION,
                        selected,
                        scheme.primary,
                    );
                    if is_active && preview_slots.len() < MAX_PREVIEWS {
                        preview_slots.push((client.window.0, preview_dp));
                    }
                    self.cards.push(CardHit {
                        window: client.window,
                        workspace: ws_id,
                        rect_dp: (cx, y, card_w, card_h),
                    });
                    flat_idx += 1;
                }
                y += card_h as i32 + CARD_GAP_DP;
            }
            y += WS_GAP_DP - CARD_GAP_DP;
        }
        self.selected = self.selected.min(self.cards.len().saturating_sub(1));

        if let Some(panel) = self.composed.as_mut() {
            let _ = panel.upload(
                self.hwnd,
                &self.frame,
                (origin_x, origin_y),
                ui::PANEL_RADIUS as f32 * scale,
                activate_focus,
            );
            panel.sync_animation(&self.anim, (0.0, SLIDE_DP), scale);
        } else {
            let s = self.anim.sample();
            let dy = slide_offset_px(s.progress, SLIDE_DP, scale);
            let _ = present_layered(self.hwnd, &self.frame, (origin_x, origin_y + dy), s.alpha);
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE,
                );
            }
        }
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            if activate_focus {
                let _ = crate::runtime::layered::force_foreground(self.hwnd);
                self.focus_tries = 1;
            }
        }

        // Reconcile live DWM thumbnails in place so arrow/hover navigation never flickers.
        while self.previews.len() < preview_slots.len() {
            match LivePreview::new() {
                Ok(p) => self.previews.push((p, None)),
                Err(_) => break,
            }
        }
        let used = preview_slots.len().min(self.previews.len());
        for ((preview, cached), (src_hwnd, slot_dp)) in
            self.previews[..used].iter_mut().zip(preview_slots)
        {
            let left = origin_x + (slot_dp.0 as f32 * scale).round() as i32;
            let top = origin_y + (slot_dp.1 as f32 * scale).round() as i32;
            let dest = RECT {
                left,
                top,
                right: left + (slot_dp.2 as f32 * scale).round() as i32,
                bottom: top + (slot_dp.3 as f32 * scale).round() as i32,
            };
            let key = (src_hwnd, dest);
            if *cached == Some(key) {
                continue;
            }
            if let Some(src_size) = preview.attach(src_hwnd) {
                preview.show(dest, src_size);
                *cached = Some(key);
            } else {
                preview.release();
                *cached = None;
            }
        }
        for (preview, cached) in &mut self.previews[used..] {
            if cached.is_some() {
                preview.release();
                *cached = None;
            }
        }
    }
}

fn hit((x, y, w, h): (i32, i32, u32, u32), px: i32, py: i32) -> bool {
    px >= x && py >= y && px < x + w as i32 && py < y + h as i32
}

impl Drop for WorkspaceOverview {
    fn drop(&mut self) {
        self.release_previews();
        self.remove_hook();
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}
