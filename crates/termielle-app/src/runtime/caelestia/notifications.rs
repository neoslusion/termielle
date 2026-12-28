//! Caelestia top-right Notification Toast stack (`TermielleCaelestiaNotifs`).
//!
//! Displays transient notification cards anchored below the top-right concave
//! corner of the outer frame with smooth slide+fade animation (`DrawerAnimator`),
//! click-to-dismiss, "Clear All" pill, Do Not Disturb support, and auto-expiry.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::animation::FrameBuffer;
use crate::animation::notch::{blit_rounded_pixels, draw_rounded_rect};
use crate::runtime::layered::present_layered;
use crate::theme::wallpaper::CaelestiaScheme;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_TOPMOST, IDC_HAND, LoadCursorW,
    MA_NOACTIVATE, RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_SHOWWINDOW, SetCursor, SetWindowPos, ShowWindow, WM_APP, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_SETCURSOR, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use super::anim::{DrawerAnimator, slide_offset_px};
use super::compose::{self, ComposedPanel};
use super::input::InputQueue;
use super::truncate_chars;
use super::ui::{self, icon};

const NOTIF_CLASS: PCWSTR = w!("TermielleCaelestiaNotifs");
const WM_MOUSELEAVE: u32 = 0x02A3;
pub(crate) const MSG_NOTIF_INPUT: u32 = WM_APP + 46;

const TOAST_W_DP: u32 = 312;
const CARD_H_DP: u32 = 66;
const CARD_GAP_DP: u32 = 8;
const CLEAR_ROW_H_DP: u32 = 26;
const MAX_VISIBLE_TOASTS: usize = 4;
const TOAST_SLIDE_DP: f32 = 22.0;
const DEFAULT_TTL: Duration = Duration::from_millis(4500);
/// Notifications the sidebar keeps after their toast is gone.
const HISTORY_LEN: usize = 50;

#[derive(Clone, Debug)]
pub(crate) struct ToastItem {
    pub(crate) id: u64,
    pub(crate) system_id: Option<u32>,
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) link: Option<String>,
    pub(crate) avatar: Option<Arc<FrameBuffer>>,
    pub(crate) expires_at: Instant,
}

/// One notification in the sidebar's history.
#[derive(Clone, Debug)]
pub(crate) struct HistoryItem {
    pub(crate) id: u64,
    pub(crate) system_id: Option<u32>,
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) link: Option<String>,
    pub(crate) avatar: Option<Arc<FrameBuffer>>,
    /// Local arrival time, hour and minute.
    pub(crate) time: (u16, u16),
}

impl PartialEq for HistoryItem {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.system_id == other.system_id
            && self.title == other.title
            && self.body == other.body
            && self.link == other.link
            && self.time == other.time
            && self.avatar.is_some() == other.avatar.is_some()
    }
}

impl Eq for HistoryItem {}

#[derive(Clone, Copy, Debug)]
pub(crate) enum NotifEvent {
    Hover(i32, i32),
    Leave,
    Click(i32, i32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NotifTarget {
    Dismiss(u64),
    ClearAll,
}

#[derive(Clone, Copy, Debug)]
struct NotifHit {
    target: NotifTarget,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}

impl NotifHit {
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && py >= self.y && px < self.x + self.w as i32 && py < self.y + self.h as i32
    }
}

struct ToastQueue {
    next_id: u64,
    items: Vec<ToastItem>,
    dirty: bool,
    /// Newest first; toasts that expire stay here until dismissed.
    history: Vec<HistoryItem>,
    /// Bumped on every history change, so the sidebar knows to redraw.
    history_rev: u64,
}

impl ToastQueue {
    fn new() -> Self {
        Self {
            next_id: 1,
            items: Vec::new(),
            dirty: false,
            history: Vec::new(),
            history_rev: 0,
        }
    }

    /// Records a notification; `toast` also shows it in the popup stack.
    fn push(&mut self, title: String, body: String, now: Instant, toast: bool) {
        self.push_rich(None, title, body, None, None, now, toast);
    }

    #[allow(clippy::too_many_arguments)]
    fn push_rich(
        &mut self,
        system_id: Option<u32>,
        title: String,
        body: String,
        link: Option<String>,
        avatar: Option<Arc<FrameBuffer>>,
        now: Instant,
        toast: bool,
    ) {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.record(id, system_id, &title, &body, link.clone(), avatar.clone());
        if toast {
            self.show(id, system_id, title, body, link, avatar, now);
        }
    }

    /// Shows a toast that stays out of the history, as Caelestia's status
    /// toasts do.
    fn push_toast_only(&mut self, title: String, body: String, now: Instant) {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.show(id, None, title, body, None, None, now);
    }

    fn record(
        &mut self,
        id: u64,
        system_id: Option<u32>,
        title: &str,
        body: &str,
        link: Option<String>,
        avatar: Option<Arc<FrameBuffer>>,
    ) {
        let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        self.history.insert(
            0,
            HistoryItem {
                id,
                system_id,
                title: title.to_owned(),
                body: body.to_owned(),
                link,
                avatar,
                time: (st.wHour, st.wMinute),
            },
        );
        self.history.truncate(HISTORY_LEN);
        self.history_rev += 1;
    }

    #[allow(clippy::too_many_arguments)]
    fn show(
        &mut self,
        id: u64,
        system_id: Option<u32>,
        title: String,
        body: String,
        link: Option<String>,
        avatar: Option<Arc<FrameBuffer>>,
        now: Instant,
    ) {
        self.items.insert(
            0,
            ToastItem {
                id,
                system_id,
                title,
                body,
                link,
                avatar,
                expires_at: now + DEFAULT_TTL,
            },
        );
        self.items.truncate(MAX_VISIBLE_TOASTS);
        self.dirty = true;
    }

    fn link_for(&self, id: u64) -> Option<String> {
        self.items
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.link.clone())
            .or_else(|| {
                self.history
                    .iter()
                    .find(|h| h.id == id)
                    .and_then(|h| h.link.clone())
            })
    }

    /// Closes one notification: its toast and its history entry. Returns the
    /// associated Windows system notification ID (if any) for two-way dismissal.
    fn dismiss(&mut self, id: u64) -> (bool, Option<u32>) {
        let sys_id = self
            .items
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.system_id)
            .or_else(|| {
                self.history
                    .iter()
                    .find(|h| h.id == id)
                    .and_then(|h| h.system_id)
            });
        let before_history = self.history.len();
        self.history.retain(|h| h.id != id);
        let in_history = self.history.len() != before_history;
        if in_history {
            self.history_rev += 1;
        }
        let before = self.items.len();
        self.items.retain(|t| t.id != id);
        let toast = self.items.len() != before;
        if toast {
            self.dirty = true;
        }
        (in_history || toast, sys_id)
    }

    /// Closes every notification, toasts and history alike.
    fn clear(&mut self) -> bool {
        let had_history = !self.history.is_empty();
        if had_history {
            self.history.clear();
            self.history_rev += 1;
        }
        self.clear_toasts() || had_history
    }

    /// Hides the toasts; the history keeps them.
    fn clear_toasts(&mut self) -> bool {
        if self.items.is_empty() {
            return false;
        }
        self.items.clear();
        self.dirty = true;
        true
    }

    fn expire(&mut self, now: Instant) -> bool {
        let before = self.items.len();
        self.items.retain(|t| t.expires_at > now);
        if self.items.len() != before {
            self.dirty = true;
            true
        } else {
            false
        }
    }
}

static DND_ENABLED: AtomicBool = AtomicBool::new(false);
static QUEUE: OnceLock<Mutex<ToastQueue>> = OnceLock::new();

fn queue() -> &'static Mutex<ToastQueue> {
    QUEUE.get_or_init(|| Mutex::new(ToastQueue::new()))
}

pub(crate) fn is_dnd() -> bool {
    DND_ENABLED.load(Ordering::Relaxed)
}

/// Whether turning Do Not Disturb on or off shows a status toast.
static DND_TOAST: AtomicBool = AtomicBool::new(true);

pub(crate) fn set_dnd_toast(enabled: bool) {
    DND_TOAST.store(enabled, Ordering::Relaxed);
}

pub(crate) fn set_dnd(enabled: bool) {
    DND_ENABLED.store(enabled, Ordering::Relaxed);
    if enabled && queue().lock().is_ok_and(|mut q| q.clear_toasts()) {
        super::notify_wm_or_theme_changed();
    }
    if DND_TOAST.load(Ordering::Relaxed) {
        push_status_toast(
            "Do Not Disturb",
            if enabled {
                "On: notifications go to the sidebar quietly"
            } else {
                "Off"
            },
        );
    }
}

/// A short status toast (caps lock, charger, ...): shown even during Do Not
/// Disturb, and kept out of the notification history.
pub(crate) fn push_status_toast(title: impl Into<String>, body: impl Into<String>) {
    if let Ok(mut q) = queue().lock() {
        q.push_toast_only(title.into(), body.into(), Instant::now());
    }
    super::notify_wm_or_theme_changed();
}

/// The newest toast still due on screen, dropping expired ones; the
/// dynamic island shows it in place of the toast stack.
pub(crate) fn newest_toast() -> Option<(u64, String, String)> {
    let mut q = queue().lock().ok()?;
    q.expire(Instant::now());
    q.items
        .first()
        .map(|t| (t.id, t.title.clone(), t.body.clone()))
}

/// Records a notification in the history and, unless Do Not Disturb is on,
/// shows its toast in the top-right Caelestia stack.
pub(crate) fn push_notification(title: impl Into<String>, body: impl Into<String>) {
    let title = title.into();
    let body = body.into();
    if title.trim().is_empty() && body.trim().is_empty() {
        return;
    }
    if let Ok(mut q) = queue().lock() {
        q.push(title, body, Instant::now(), !is_dnd());
    }
    super::notify_wm_or_theme_changed();
}

/// Records a Windows toast notification including its avatar, safe protocol
/// link, and Action Center ID for two-way dismissal.
pub(crate) fn push_system_notification(ev: crate::toast::ToastEvent) {
    let title = ev.display_title().to_owned();
    let body = ev.display_subtitle();
    if title.trim().is_empty() && body.trim().is_empty() {
        return;
    }
    if let Ok(mut q) = queue().lock() {
        q.push_rich(
            Some(ev.id),
            title,
            body,
            ev.link,
            ev.avatar,
            Instant::now(),
            !is_dnd(),
        );
    }
    super::notify_wm_or_theme_changed();
}

/// The sidebar's history, newest first, with its revision number.
pub(crate) fn history() -> (u64, Vec<HistoryItem>) {
    queue()
        .lock()
        .map(|q| (q.history_rev, q.history.clone()))
        .unwrap_or_default()
}

/// Revision of the history; it changes whenever the history does.
pub(crate) fn history_rev() -> u64 {
    queue().lock().map(|q| q.history_rev).unwrap_or_default()
}

/// Opens a notification's safe protocol link (if any) and dismisses it.
pub(crate) fn open_notification(id: u64) {
    let (link, changed, sys_id) = match queue().lock() {
        Ok(mut q) => {
            let link = q.link_for(id);
            let (changed, sys_id) = q.dismiss(id);
            (link, changed, sys_id)
        }
        Err(_) => return,
    };
    if let Some(url) = link {
        termielle_platform::shell::open_url(&url);
    }
    if let Some(sys_id) = sys_id {
        crate::toast::dismiss_system_toast(sys_id);
    }
    if changed {
        super::notify_wm_or_theme_changed();
    }
}

/// Closes one notification by id (and forwards removal to Windows Action Center).
pub(crate) fn dismiss_notification(id: u64) {
    let (changed, sys_id) = match queue().lock() {
        Ok(mut q) => q.dismiss(id),
        Err(_) => return,
    };
    if let Some(sys_id) = sys_id {
        crate::toast::dismiss_system_toast(sys_id);
    }
    if changed {
        super::notify_wm_or_theme_changed();
    }
}

/// Closes all notifications, toasts and history (bound to `caelestia:clearNotifs` / `--ctl clear-notifs`).
pub(crate) fn clear_notifications() {
    crate::toast::clear_system_toasts();
    let changed = queue().lock().is_ok_and(|mut q| q.clear());
    if changed {
        super::notify_wm_or_theme_changed();
    }
}

thread_local! {
    static INPUT: InputQueue<NotifEvent> = const { InputQueue::new(MSG_NOTIF_INPUT) };
}

pub(crate) fn drain_notif_events() -> Vec<NotifEvent> {
    INPUT.with(InputQueue::drain)
}

fn push_notif_event(ev: NotifEvent) {
    INPUT.with(|q| q.push(ev));
}

#[inline]
fn signed_lo(v: usize) -> i32 {
    (v as u16) as i16 as i32
}

#[inline]
fn signed_hi(v: usize) -> i32 {
    ((v >> 16) as u16) as i16 as i32
}

unsafe extern "system" fn notif_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR => {
            if let Ok(cursor) = unsafe { LoadCursorW(None, IDC_HAND) } {
                unsafe {
                    SetCursor(Some(cursor));
                }
            }
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            INPUT.with(|q| q.track_leave(hwnd));
            push_notif_event(NotifEvent::Hover(
                signed_lo(lparam.0 as usize),
                signed_hi(lparam.0 as usize),
            ));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            INPUT.with(|q| q.left(NotifEvent::Leave));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            push_notif_event(NotifEvent::Click(
                signed_lo(lparam.0 as usize),
                signed_hi(lparam.0 as usize),
            ));
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

pub(crate) struct NotificationStack {
    hwnd: HWND,
    visible: bool,
    anim: DrawerAnimator,
    target_origin: (i32, i32),
    last_scale: f32,
    hits: Vec<NotifHit>,
    hovered: Option<NotifTarget>,
    frame: FrameBuffer,
    composed: Option<ComposedPanel>,
}

impl NotificationStack {
    pub(crate) fn new() -> windows::core::Result<Self> {
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None)?.into() };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(notif_wndproc),
            hInstance: instance,
            lpszClassName: NOTIF_CLASS,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }
        let create = |ex_style| unsafe {
            CreateWindowExW(
                ex_style,
                NOTIF_CLASS,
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
        let base_style = WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        let (hwnd, composed) = if compose::is_available() {
            let h = create(base_style | WS_EX_NOREDIRECTIONBITMAP)?;
            compose::configure_composed_window(h);
            match ComposedPanel::new(h) {
                Ok(panel) => (h, Some(panel)),
                Err(_) => {
                    let _ = unsafe { DestroyWindow(h) };
                    let fallback = create(base_style | WS_EX_LAYERED)?;
                    crate::win_util::mark_shell_overlay(fallback);
                    (fallback, None)
                }
            }
        } else {
            let fallback = create(base_style | WS_EX_LAYERED)?;
            crate::win_util::mark_shell_overlay(fallback);
            (fallback, None)
        };
        Ok(Self {
            hwnd,
            visible: false,
            anim: DrawerAnimator::default(),
            target_origin: (0, 0),
            last_scale: 1.0,
            hits: Vec::new(),
            hovered: None,
            frame: FrameBuffer::default(),
            composed,
        })
    }

    pub(crate) fn hide(&mut self) {
        self.anim.snap_closed();
        self.frame = FrameBuffer::default();
        self.hovered = None;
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

    pub(crate) fn step_anim(&mut self) -> bool {
        if let Some(panel) = self.composed.as_mut() {
            if panel.check_close_done(&self.anim, (TOAST_SLIDE_DP, 0.0), self.last_scale) {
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
        let dx = slide_offset_px(s.progress, TOAST_SLIDE_DP, self.last_scale);
        let _ = present_layered(
            self.hwnd,
            &self.frame,
            (self.target_origin.0 + dx, self.target_origin.1),
            s.alpha,
        );
        s.animating
    }

    pub(crate) fn handle_event(&mut self, ev: NotifEvent) -> bool {
        let scale = self.last_scale.max(0.5);
        match ev {
            NotifEvent::Leave => self.hovered.take().is_some(),
            NotifEvent::Hover(dx, dy) => {
                let lx = (dx as f32 / scale).round() as i32;
                let ly = (dy as f32 / scale).round() as i32;
                let next = self
                    .hits
                    .iter()
                    .find(|h| h.contains(lx, ly))
                    .map(|h| h.target);
                if next != self.hovered {
                    self.hovered = next;
                    return true;
                }
                false
            }
            NotifEvent::Click(dx, dy) => {
                let lx = (dx as f32 / scale).round() as i32;
                let ly = (dy as f32 / scale).round() as i32;
                let target = self
                    .hits
                    .iter()
                    .find(|h| h.contains(lx, ly))
                    .map(|h| h.target);
                match target {
                    Some(NotifTarget::Dismiss(id)) => {
                        open_notification(id);
                        true
                    }
                    Some(NotifTarget::ClearAll) => {
                        let _ = queue().lock().map(|mut q| q.clear_toasts());
                        true
                    }
                    None => false,
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn poll_and_render(
        &mut self,
        enabled: bool,
        fs_suppressed: bool,
        monitor: RECT,
        scale: f32,
        edge_offset_dp: u32,
        scheme: CaelestiaScheme,
        force_repaint: bool,
    ) {
        if !enabled || fs_suppressed {
            self.hide();
            return;
        }
        let now = Instant::now();
        let (items, dirty) = match queue().lock() {
            Ok(mut q) => {
                let expired = q.expire(now);
                let was_dirty = q.dirty || expired;
                q.dirty = false;
                (q.items.clone(), was_dirty)
            }
            Err(_) => return,
        };

        if items.is_empty() {
            if self.anim.is_open_intent() {
                self.anim.close();
            }
            return;
        }

        if !self.anim.is_open_intent() {
            self.anim.open();
        }
        if !dirty && !force_repaint && self.visible {
            return;
        }

        self.last_scale = scale;
        let show_clear = items.len() > 1;
        let h_dp = (items.len() as u32) * CARD_H_DP
            + (items.len().saturating_sub(1) as u32) * CARD_GAP_DP
            + if show_clear {
                CLEAR_ROW_H_DP + CARD_GAP_DP
            } else {
                0
            };
        let w_px = (TOAST_W_DP as f32 * scale).round() as u32;
        let h_px = (h_dp as f32 * scale).round() as u32;
        let total = (w_px as usize).saturating_mul(h_px as usize) * 4;
        self.frame.width = w_px;
        self.frame.height = h_px;
        self.frame.scale = scale;
        self.frame.pixels_pbgra.resize(total, 0);
        self.frame.pixels_pbgra.fill(0);
        self.hits.clear();

        let mut y = 0i32;
        for item in &items {
            let hovered = self.hovered == Some(NotifTarget::Dismiss(item.id));
            let mut bg = scheme.bar_tint;
            bg[3] = 248;
            draw_rounded_rect(
                &mut self.frame,
                0,
                y,
                TOAST_W_DP,
                CARD_H_DP,
                16,
                if hovered { scheme.raised } else { bg },
                ui::CLEAR,
            );
            let mut text_x = 16i32;
            if let Some(avatar) = item.avatar.as_ref() {
                blit_rounded_pixels(
                    &mut self.frame,
                    &avatar.pixels_pbgra,
                    avatar.width,
                    avatar.height,
                    12,
                    y + 15,
                    36,
                    36,
                    8,
                );
                text_x += 42;
            }
            let title_w = (TOAST_W_DP as i32 - text_x - 36).max(40) as u32;
            let body_w = (TOAST_W_DP as i32 - text_x - 16).max(40) as u32;
            ui::text(
                &mut self.frame,
                &truncate_chars(&item.title, 30),
                (text_x, y + 11, title_w, 24),
                ui::BODY,
                true,
                scheme.primary,
            );
            ui::text(
                &mut self.frame,
                &truncate_chars(&item.body, 38),
                (text_x, y + 32, body_w, 24),
                ui::CAPTION,
                false,
                scheme.secondary,
            );
            ui::centred(
                &mut self.frame,
                icon::CLOSE,
                (TOAST_W_DP as i32 - 28, y + 8, 20, 20),
                ui::ICON_TINY,
                false,
                scheme.secondary,
            );
            self.hits.push(NotifHit {
                target: NotifTarget::Dismiss(item.id),
                x: 0,
                y,
                w: TOAST_W_DP,
                h: CARD_H_DP,
            });
            y += (CARD_H_DP + CARD_GAP_DP) as i32;
        }

        if show_clear {
            let cw = 92u32;
            let cx = TOAST_W_DP as i32 - cw as i32;
            let hovered = self.hovered == Some(NotifTarget::ClearAll);
            ui::button(
                &mut self.frame,
                "Clear all",
                (cx, y, cw, CLEAR_ROW_H_DP),
                false,
                hovered,
                scheme,
            );
            self.hits.push(NotifHit {
                target: NotifTarget::ClearAll,
                x: cx,
                y,
                w: cw,
                h: CLEAR_ROW_H_DP,
            });
        }

        let edge_px = (edge_offset_dp as f32 * scale).round() as i32;
        let pad_px = (10.0 * scale).round() as i32;
        let origin_x = monitor.right - edge_px - pad_px - w_px as i32;
        let origin_y = monitor.top + edge_px + pad_px;
        self.target_origin = (origin_x, origin_y);
        if let Some(panel) = self.composed.as_mut() {
            let _ = panel.upload_with_backdrop(
                self.hwnd,
                &self.frame,
                (origin_x, origin_y),
                0.0,
                false,
                false,
            );
            panel.sync_animation(&self.anim, (TOAST_SLIDE_DP, 0.0), scale);
            self.visible = true;
            return;
        }
        let s = self.anim.sample();
        let dx = slide_offset_px(s.progress, TOAST_SLIDE_DP, scale);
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

impl Drop for NotificationStack {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toast_queue_caps_visible_items_and_expires_old_entries() {
        let t0 = Instant::now();
        let mut q = ToastQueue::new();
        for i in 0..6 {
            q.push(format!("Title {i}"), "Body".into(), t0, true);
        }
        assert_eq!(q.items.len(), MAX_VISIBLE_TOASTS);
        assert_eq!(q.items[0].title, "Title 5");

        let dismissed_id = q.items[0].id;
        assert!(q.dismiss(dismissed_id).0);
        assert_eq!(q.items.len(), MAX_VISIBLE_TOASTS - 1);

        assert!(!q.expire(t0 + Duration::from_secs(2)));
        assert!(q.expire(t0 + Duration::from_secs(6)));
        assert!(q.items.is_empty());
    }

    #[test]
    fn history_outlives_toasts_and_records_while_dnd() {
        let t0 = Instant::now();
        let mut q = ToastQueue::new();
        q.push("Shown".into(), "a".into(), t0, true);
        q.push("Silenced".into(), "b".into(), t0, false);
        assert_eq!(q.items.len(), 1, "a silenced notification shows no toast");
        assert_eq!(q.history.len(), 2);
        assert_eq!(q.history[0].title, "Silenced");

        // Expiry and hiding toasts keep the history.
        q.expire(t0 + Duration::from_secs(6));
        q.clear_toasts();
        assert_eq!(q.history.len(), 2);

        // Dismissing one closes it everywhere; clear empties the rest.
        let rev = q.history_rev;
        let id = q.history[1].id;
        assert!(q.dismiss(id).0);
        assert_eq!(q.history.len(), 1);
        assert!(q.history_rev > rev);
        q.clear();
        assert!(q.history.is_empty());

        for i in 0..HISTORY_LEN + 5 {
            q.push(format!("n{i}"), String::new(), t0, true);
        }
        assert_eq!(q.history.len(), HISTORY_LEN);
    }
}
