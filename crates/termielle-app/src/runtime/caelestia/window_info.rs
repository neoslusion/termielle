//! Window info popout beside the bar (`TermielleCaelestiaWindowInfo`), after
//! Caelestia's window info module: the focused window's details, and actions
//! to move it to a workspace, float or tile it, or close it. Unlike
//! Caelestia it has no live preview.

use std::cell::RefCell;

use crate::animation::notch::draw_rounded_rect;
use crate::runtime::wm::{self, WmCommand};
use crate::theme::wallpaper::CaelestiaScheme;
use termielle_wm::snapshot::{WindowId, WmSnapshot};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GetWindowRect, GetWindowThreadProcessId, IDC_HAND, LoadCursorW, MA_NOACTIVATE,
    PostMessageW, PostThreadMessageW, SetCursor, WM_APP, WM_CLOSE, WM_KEYDOWN, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_SETCURSOR,
};
use windows::core::{PCWSTR, PWSTR, w};

use super::drawer::Drawer;
use super::preview::LivePreview;
use super::services::ActiveWindow;
use super::ui;

const WININFO_CLASS: PCWSTR = w!("TermielleCaelestiaWindowInfo");
const WM_MOUSELEAVE: u32 = 0x02A3;
pub(crate) const MSG_WININFO_INPUT: u32 = WM_APP + 53;

const W_DP: u32 = 280;
const PAD: i32 = 16;
const ROW_H: i32 = 20;
const CHIP: i32 = 26;
const CHIP_GAP: i32 = 6;
const BUTTON_H: u32 = 32;
const SLIDE_DP: f32 = 16.0;
/// Tallest the live preview gets, in dp.
const PREVIEW_MAX_H: i32 = 170;

#[derive(Clone, Copy, Debug)]
pub(crate) enum WindowInfoEvent {
    Hover(i32, i32),
    Leave,
    Click(i32, i32),
    Dismiss,
}

thread_local! {
    static WI_TID: RefCell<u32> = const { RefCell::new(0) };
    static WI_EVENTS: RefCell<Vec<WindowInfoEvent>> = const { RefCell::new(Vec::new()) };
    static WI_TRACKING: RefCell<bool> = const { RefCell::new(false) };
}

pub(crate) fn set_window_info_thread_id(tid: u32) {
    WI_TID.with(|c| *c.borrow_mut() = tid);
}

pub(crate) fn drain_window_info_events() -> Vec<WindowInfoEvent> {
    WI_EVENTS.with(|c| std::mem::take(&mut *c.borrow_mut()))
}

fn push_event(ev: WindowInfoEvent) {
    WI_EVENTS.with(|c| c.borrow_mut().push(ev));
    WI_TID.with(|c| {
        let tid = *c.borrow();
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, MSG_WININFO_INPUT, WPARAM(0), LPARAM(0));
            }
        }
    });
}

fn point(lparam: LPARAM) -> (i32, i32) {
    let v = lparam.0 as usize;
    (
        i32::from(v as u16 as i16),
        i32::from((v >> 16) as u16 as i16),
    )
}

unsafe extern "system" fn window_info_wndproc(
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
        WM_KEYDOWN if wparam.0 as u16 == VK_ESCAPE.0 => {
            push_event(WindowInfoEvent::Dismiss);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            WI_TRACKING.with(|cell| {
                if !*cell.borrow() {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    if unsafe { TrackMouseEvent(&raw mut tme) }.is_ok() {
                        *cell.borrow_mut() = true;
                    }
                }
            });
            let (x, y) = point(lparam);
            push_event(WindowInfoEvent::Hover(x, y));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            WI_TRACKING.with(|cell| *cell.borrow_mut() = false);
            push_event(WindowInfoEvent::Leave);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = point(lparam);
            push_event(WindowInfoEvent::Click(x, y));
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Target {
    Workspace(u8),
    Float,
    Close,
}

#[derive(Clone, Copy, Debug)]
struct Hit {
    target: Target,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Hit {
    fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

/// The program behind a window, cached per window.
#[derive(Clone, Debug, Default)]
struct App {
    hwnd: isize,
    pid: u32,
    name: String,
}

impl App {
    fn read(hwnd: isize) -> Self {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(HWND(hwnd as _), Some(&raw mut pid)) };
        let mut name = String::new();
        if let Ok(process) = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            let mut buf = [0u16; 512];
            let mut len = buf.len() as u32;
            if unsafe {
                QueryFullProcessImageNameW(
                    process,
                    PROCESS_NAME_WIN32,
                    PWSTR(buf.as_mut_ptr()),
                    &raw mut len,
                )
            }
            .is_ok()
            {
                let path = String::from_utf16_lossy(&buf[..len as usize]);
                name = path.rsplit('\\').next().unwrap_or_default().to_owned();
            }
            let _ = unsafe { CloseHandle(process) };
        }
        Self { hwnd, pid, name }
    }
}

/// A preview's place on the card (x, y, width, height) and its window's size.
type PreviewSlot = ((i32, i32, i32, i32), (i32, i32));

pub(crate) struct WindowInfoDrawer {
    pub(super) win: Drawer,
    hits: Vec<Hit>,
    hovered: Option<Target>,
    /// The window the popout describes; `None` on the desktop.
    shown: Option<isize>,
    app: App,
    /// Live preview of the window; made on first use.
    preview: Option<LivePreview>,
    /// The preview slot on the card (dp, relative to the card) and the
    /// window's size, while there is a preview to show.
    slot: Option<PreviewSlot>,
}

impl WindowInfoDrawer {
    pub(crate) fn new() -> windows::core::Result<Self> {
        Ok(Self {
            win: Drawer::new(WININFO_CLASS, Some(window_info_wndproc), (-SLIDE_DP, 0.0))?,
            hits: Vec::new(),
            hovered: None,
            shown: None,
            app: App::default(),
            preview: None,
            slot: None,
        })
    }

    pub(crate) fn is_open(&self) -> bool {
        self.win.anim.is_open_intent()
    }

    pub(crate) fn is_animating(&self) -> bool {
        self.win.anim.is_animating()
    }

    pub(crate) fn toggle(&mut self) {
        if self.win.anim.is_open_intent() {
            self.win.anim.close();
            self.hovered = None;
        } else {
            self.win.anim.open();
        }
    }

    pub(crate) fn hide(&mut self) {
        self.win.hide();
        self.release_preview();
        self.hovered = None;
    }

    pub(crate) fn step_anim(&mut self) -> bool {
        let animating = self.win.step();
        self.settle_preview(animating);
        animating
    }

    /// Lays the live preview over its slot once the card has settled; it
    /// stays hidden while the card slides.
    fn place_preview(&mut self, animating: bool) {
        let Some(preview) = self.preview.as_mut() else {
            return;
        };
        match self.slot {
            Some(((x, y, w, h), size)) if !animating => {
                let px = |v: i32| (v as f32 * self.win.scale).round() as i32;
                let (ox, oy) = self.win.origin;
                let rect = RECT {
                    left: ox + px(x),
                    top: oy + px(y),
                    right: ox + px(x + w),
                    bottom: oy + px(y + h),
                };
                preview.show(rect, size);
            }
            _ => preview.hide(),
        }
    }

    fn settle_preview(&mut self, animating: bool) {
        if self.win.anim.is_active() {
            self.place_preview(animating);
        } else {
            self.release_preview();
        }
    }

    fn release_preview(&mut self) {
        if let Some(p) = self.preview.as_mut() {
            p.release();
        }
        self.slot = None;
    }

    /// Handles one input event; returns `true` when the popout must redraw.
    pub(crate) fn handle_event(&mut self, ev: WindowInfoEvent) -> bool {
        let scale = self.win.scale.max(0.5);
        let to_dp = |v: i32| (v as f32 / scale).round() as i32;
        match ev {
            WindowInfoEvent::Dismiss => {
                self.hide();
                false
            }
            WindowInfoEvent::Leave => self.hovered.take().is_some(),
            WindowInfoEvent::Hover(x, y) => {
                let next = self.hit_at(to_dp(x), to_dp(y));
                let changed = next != self.hovered;
                self.hovered = next;
                changed
            }
            WindowInfoEvent::Click(x, y) => {
                let Some(target) = self.hit_at(to_dp(x), to_dp(y)) else {
                    return false;
                };
                match target {
                    Target::Workspace(id) => {
                        wm::dispatch(WmCommand::MoveToWorkspace {
                            target: id,
                            follow: false,
                        });
                        self.hide();
                        false
                    }
                    // Stays open: the window manager's update redraws it.
                    Target::Float => {
                        wm::dispatch(WmCommand::ToggleFloat);
                        false
                    }
                    Target::Close => {
                        if let Some(hwnd) = self.shown {
                            unsafe {
                                let _ = PostMessageW(
                                    Some(HWND(hwnd as _)),
                                    WM_CLOSE,
                                    WPARAM(0),
                                    LPARAM(0),
                                );
                            }
                        }
                        self.hide();
                        false
                    }
                }
            }
        }
    }

    fn hit_at(&self, x: i32, y: i32) -> Option<Target> {
        self.hits
            .iter()
            .find(|h| h.contains(x, y))
            .map(|h| h.target)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render(
        &mut self,
        monitor: RECT,
        scale: f32,
        left_inset_dp: u32,
        active: &ActiveWindow,
        wm_snap: &WmSnapshot,
        fullscreen: bool,
        scheme: CaelestiaScheme,
    ) {
        if !self.win.anim.is_active() {
            return;
        }
        self.shown = active.hwnd;
        if let Some(hwnd) = active.hwnd {
            if self.app.hwnd != hwnd {
                self.app = App::read(hwnd);
            }
        }
        // Only a window the window manager tiles can be moved or floated.
        let client = active.hwnd.and_then(|hwnd| {
            wm::latest_clients()
                .into_iter()
                .find(|c| c.window == WindowId(hwnd))
        });

        let mut rows: Vec<(&str, String)> = Vec::new();
        if let Some(hwnd) = active.hwnd {
            let (x, y, w, h) = match &client {
                Some(c) => (c.at[0], c.at[1], c.size[0], c.size[1]),
                None => window_rect(hwnd),
            };
            if let Some(c) = &client {
                rows.push(("Workspace", c.workspace_id.to_string()));
            }
            rows.push(("Position", format!("{x}, {y}")));
            rows.push(("Size", format!("{w} \u{00D7} {h}")));
            rows.push(("Process id", self.app.pid.to_string()));
            if let Some(c) = &client {
                rows.push(("Floating", yes_no(c.floating).to_owned()));
            }
            rows.push(("Fullscreen", yes_no(fullscreen).to_owned()));
        }
        let workspaces: Vec<u8> = if client.is_some() {
            wm_snap.workspaces.iter().map(|w| w.id).take(9).collect()
        } else {
            Vec::new()
        };
        let per_row = ((W_DP as i32 - 2 * PAD + CHIP_GAP) / (CHIP + CHIP_GAP)).max(1) as usize;
        let chip_rows = workspaces.len().div_ceil(per_row) as i32;

        // Live preview slot, shaped like the window, under the app name.
        let inner_w_dp = (W_DP - 2 * PAD as u32) as i32;
        if self.preview.is_none() && active.hwnd.is_some() {
            self.preview = LivePreview::new().ok();
        }
        let source_size = active
            .hwnd
            .and_then(|hwnd| self.preview.as_mut().and_then(|p| p.attach(hwnd)));
        let slot_h = source_size.map_or(0, |(sw, sh)| {
            (inner_w_dp * sh / sw.max(1)).clamp(60, PREVIEW_MAX_H)
        });
        let mut h = PAD + 22 + 18 + 10 + rows.len() as i32 * ROW_H;
        if slot_h > 0 {
            h += slot_h + 10;
        }
        if chip_rows > 0 {
            h += 12 + 18 + chip_rows * (CHIP + CHIP_GAP);
        }
        if active.hwnd.is_some() {
            h += 10 + BUTTON_H as i32;
        }
        h += PAD;

        self.win.begin(W_DP, h as u32, scale);
        ui::panel(&mut self.win.frame, W_DP, h as u32, scheme);
        self.hits.clear();

        let inner_w = W_DP - 2 * PAD as u32;
        let title = if active.hwnd.is_none() {
            "Desktop"
        } else if active.title.is_empty() {
            "Untitled window"
        } else {
            &active.title
        };
        let mut y = PAD;
        ui::text(
            &mut self.win.frame,
            title,
            (PAD, y, inner_w, 22),
            ui::TITLE,
            true,
            scheme.primary,
        );
        y += 22;
        let app = if active.hwnd.is_none() {
            "No active window"
        } else {
            &self.app.name
        };
        ui::text(
            &mut self.win.frame,
            app,
            (PAD, y, inner_w, 18),
            ui::CAPTION,
            false,
            scheme.secondary,
        );
        y += 18 + 10;
        self.slot = source_size.map(|size| ((PAD, y, inner_w_dp, slot_h), size));
        if slot_h > 0 {
            draw_rounded_rect(
                &mut self.win.frame,
                PAD,
                y,
                inner_w_dp as u32,
                slot_h as u32,
                10,
                scheme.surface,
                ui::CLEAR,
            );
            y += slot_h + 10;
        }

        for (label, value) in &rows {
            ui::text(
                &mut self.win.frame,
                label,
                (PAD, y, 96, ROW_H as u32),
                ui::CAPTION,
                false,
                scheme.secondary,
            );
            ui::text(
                &mut self.win.frame,
                value,
                (PAD + 96, y, inner_w - 96, ROW_H as u32),
                ui::CAPTION,
                false,
                scheme.primary,
            );
            y += ROW_H;
        }

        if chip_rows > 0 {
            y += 12;
            ui::text(
                &mut self.win.frame,
                "Move to workspace",
                (PAD, y, inner_w, 18),
                ui::CAPTION,
                true,
                scheme.secondary,
            );
            y += 18;
            let current = client.as_ref().map(|c| c.workspace_id);
            for (i, id) in workspaces.iter().enumerate() {
                let x = PAD + (i % per_row) as i32 * (CHIP + CHIP_GAP);
                let cy = y + (i / per_row) as i32 * (CHIP + CHIP_GAP);
                let target = Target::Workspace(*id);
                let (fill, ink) = if self.hovered == Some(target) {
                    (scheme.accent, scheme.on_accent)
                } else if current == Some(*id) {
                    (scheme.selection, scheme.primary)
                } else {
                    (scheme.surface, scheme.primary)
                };
                draw_rounded_rect(
                    &mut self.win.frame,
                    x,
                    cy,
                    CHIP as u32,
                    CHIP as u32,
                    9,
                    fill,
                    ui::CLEAR,
                );
                ui::centred(
                    &mut self.win.frame,
                    &id.to_string(),
                    (x, cy, CHIP as u32, CHIP as u32),
                    ui::CAPTION,
                    true,
                    ink,
                );
                self.hits.push(Hit {
                    target,
                    x,
                    y: cy,
                    w: CHIP,
                    h: CHIP,
                });
            }
            y += chip_rows * (CHIP + CHIP_GAP);
        }

        if active.hwnd.is_some() {
            y += 10;
            let mut buttons: Vec<(Target, &str)> = Vec::new();
            if let Some(c) = &client {
                buttons.push((Target::Float, if c.floating { "Tile" } else { "Float" }));
            }
            buttons.push((Target::Close, "Close"));
            let gap = 8;
            let bw = (inner_w as i32 - gap * (buttons.len() as i32 - 1)) / buttons.len() as i32;
            for (i, (target, label)) in buttons.iter().enumerate() {
                let x = PAD + i as i32 * (bw + gap);
                let hovered = self.hovered == Some(*target);
                let destructive = *target == Target::Close;
                let (fill, ink) = match (hovered, destructive) {
                    (true, true) => (ui::DANGER_FILL, scheme.on_accent),
                    (true, false) => (scheme.accent, scheme.on_accent),
                    (false, true) => (scheme.surface, ui::danger(scheme)),
                    (false, false) => (scheme.surface, scheme.primary),
                };
                draw_rounded_rect(
                    &mut self.win.frame,
                    x,
                    y,
                    bw as u32,
                    BUTTON_H,
                    BUTTON_H / 2,
                    fill,
                    ui::CLEAR,
                );
                ui::centred(
                    &mut self.win.frame,
                    label,
                    (x, y, bw as u32, BUTTON_H),
                    ui::CAPTION,
                    true,
                    ink,
                );
                self.hits.push(Hit {
                    target: *target,
                    x,
                    y,
                    w: bw,
                    h: BUTTON_H as i32,
                });
            }
        }

        let h_px = self.win.frame.height as i32;
        let origin_x = monitor.left + ((left_inset_dp + 8) as f32 * scale).round() as i32;
        let origin_y = monitor.top + (monitor.bottom - monitor.top - h_px) / 2;
        // After the card, so the preview sits above it.
        let animating = self.win.present((origin_x, origin_y));
        self.settle_preview(animating);
    }
}

fn yes_no(v: bool) -> &'static str {
    if v { "yes" } else { "no" }
}

/// Position and size of a window the window manager does not track.
fn window_rect(hwnd: isize) -> (i32, i32, i32, i32) {
    let mut r = RECT::default();
    let _ = unsafe { GetWindowRect(HWND(hwnd as _), &raw mut r) };
    (r.left, r.top, r.right - r.left, r.bottom - r.top)
}
