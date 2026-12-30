//! The tab bars above window groups: one small layered window per group on
//! screen, in the strip the layout keeps free, right under the group's window
//! in the stack. A bar redraws only when what it shows changes.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;

use termielle_wm::groupbar::{GroupBar, TabBar};
use termielle_wm::snapshot::WindowId;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromRect};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, EVENT_OBJECT_NAMECHANGE, GW_HWNDNEXT,
    GetClientRect, GetWindow, IsIconic, IsZoomed, MA_NOACTIVATE, RegisterClassW, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
    WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEWHEEL, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use super::{WmCommand, dispatch, morph, win_event_proc, window_title};
use crate::animation::notch::{draw_label_in, draw_rounded_rect};
use crate::animation::{FrameBuffer, dwrite};
use crate::runtime::layered::{dpi_scale_for_monitor, present_layered};

const TABS_CLASS: PCWSTR = w!("TermielleWmTabs");
const CLEAR: [u8; 4] = [0; 4];

/// What the mouse finds on a bar.
struct Target {
    windows: Vec<WindowId>,
    shown: WindowId,
    gap: i32,
    scrolling: bool,
    middle_click_close: bool,
    /// The tab a middle press went down on.
    pressed: Option<WindowId>,
}

thread_local! {
    /// By bar window. Both the bars and their mouse messages live on the WM thread.
    static TARGETS: RefCell<HashMap<isize, Target>> = RefCell::new(HashMap::new());
}

/// Everything a drawing depends on; equal means nothing to redraw.
#[derive(PartialEq)]
struct Key {
    bar: TabBar,
    titles: Vec<String>,
    focused: Option<WindowId>,
    style: GroupBar,
    scale: f32,
    fonts: u32,
}

struct Strip {
    hwnd: HWND,
    shown: Option<Key>,
}

impl Drop for Strip {
    fn drop(&mut self) {
        TARGETS.with_borrow_mut(|targets| targets.remove(&(self.hwnd.0 as isize)));
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// Reports title changes. Every program sends those, so it only runs while
/// there are tabs.
struct TitleHook(HWINEVENTHOOK);

impl Drop for TitleHook {
    fn drop(&mut self) {
        unsafe {
            let _ = UnhookWinEvent(self.0);
        }
    }
}

#[derive(Default)]
pub(super) struct Tabs {
    strips: Vec<Strip>,
    titles: Option<TitleHook>,
    /// The font asked for, and the installed one it stands for.
    font: Option<(String, String)>,
}

impl Tabs {
    /// Shows exactly `bars`.
    pub(super) fn sync(&mut self, bars: &[TabBar], focused: Option<WindowId>, style: &GroupBar) {
        let bars = bars.iter().filter(|bar| {
            let hwnd = HWND(bar.shown.0 as *mut c_void);
            !unsafe { IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool() }
        });
        let mut count = 0;
        for bar in bars {
            if self.strips.len() == count {
                let Ok(hwnd) = create_strip() else {
                    break;
                };
                self.strips.push(Strip { hwnd, shown: None });
            }
            let family = self.family(&style.font_family);
            self.strips[count].show(bar, focused, style, &family);
            count += 1;
        }
        self.strips.truncate(count);
        if count == 0 {
            self.titles = None;
        } else if self.titles.is_none() {
            self.titles = watch_titles();
        }
    }

    /// The window right under `hwnd` on top of everything else behind it: its
    /// tabs, or itself without any.
    pub(super) fn lowest_part(&self, hwnd: HWND) -> HWND {
        let shows = |s: &&Strip| {
            let key = s.shown.as_ref();
            key.is_some_and(|key| key.bar.shown.0 == hwnd.0 as isize)
        };
        self.strips.iter().find(shows).map_or(hwnd, |s| s.hwnd)
    }

    fn family(&mut self, wanted: &str) -> String {
        if wanted.is_empty() {
            return String::new();
        }
        if let Some((_, found)) = self.font.as_ref().filter(|(asked, _)| asked == wanted) {
            return found.clone();
        }
        let found = crate::animation::fonts::installed_family(wanted).unwrap_or_else(|| {
            crate::runtime::log_window_error(crate::log::LogEvent::FontMissing, 0);
            String::new()
        });
        self.font = Some((wanted.to_owned(), found.clone()));
        found
    }
}

impl Strip {
    fn show(&mut self, bar: &TabBar, focused: Option<WindowId>, style: &GroupBar, family: &str) {
        let rect = RECT {
            left: bar.rect.left,
            top: bar.rect.top,
            right: bar.rect.right,
            bottom: bar.rect.bottom,
        };
        let monitor = unsafe { MonitorFromRect(&raw const rect, MONITOR_DEFAULTTONEAREST) };
        let key = Key {
            bar: bar.clone(),
            titles: bar
                .windows
                .iter()
                .map(|w| window_title(HWND(w.0 as *mut c_void)))
                .collect(),
            // Focus elsewhere looks the same whichever window has it.
            focused: focused.filter(|f| bar.windows.contains(f)),
            style: style.clone(),
            scale: dpi_scale_for_monitor(monitor),
            fonts: dwrite::look_id(),
        };
        if self.shown.as_ref() != Some(&key) {
            let mut frame = FrameBuffer::default();
            draw(&mut frame, &key, family);
            let origin = (bar.rect.left, bar.rect.top);
            if let Err(error) = present_layered(self.hwnd, &frame, origin, 255) {
                crate::runtime::log_window_error(crate::log::LogEvent::DrawFailed, error.code().0);
                return;
            }
            TARGETS.with_borrow_mut(|targets| {
                targets.insert(
                    self.hwnd.0 as isize,
                    Target {
                        windows: bar.windows.clone(),
                        shown: bar.shown,
                        gap: (style.gaps_in as f32 * key.scale).round() as i32,
                        scrolling: style.scrolling,
                        middle_click_close: style.middle_click_close,
                        pressed: None,
                    },
                );
            });
            self.shown = Some(key);
        }
        // Right under its window, so whatever covers that covers the tabs too.
        let owner = HWND(bar.shown.0 as *mut c_void);
        unsafe {
            if GetWindow(owner, GW_HWNDNEXT).ok() != Some(self.hwnd) {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(owner),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }
}

fn draw(frame: &mut FrameBuffer, key: &Key, family: &str) {
    let (rect, style) = (key.bar.rect, &key.style);
    frame.resize_cleared(rect.width() as u32, rect.height() as u32, key.scale);
    let count = key.bar.windows.len() as f32;
    let width = rect.width() as f32 / key.scale;
    let gap = style.gaps_in as f32;
    let tab_width = ((width - gap * (count - 1.0)) / count).max(1.0);
    let top = if style.keep_upper_gap {
        style.gaps_out
    } else {
        0
    };
    let height = style.tab_height();
    let strip_top = top + height + style.indicator_gap;
    for (i, (window, title)) in key.bar.windows.iter().zip(&key.titles).enumerate() {
        let left = (i as f32 * (tab_width + gap)).round() as i32;
        let right = (i as f32 * (tab_width + gap) + tab_width).round() as i32;
        let w = (right - left).max(1) as u32;
        let active = key.focused == Some(*window);
        let color = style.colors.pick(active, key.bar.locked);
        if height > 0 {
            // Clicks fall through a fully clear pixel, so a tab without a
            // colour gets one nobody sees.
            let fill = if style.gradients && color[3] > 0 {
                color
            } else {
                [0, 0, 0, 1]
            };
            let radius = style.gradient_rounding as u32;
            draw_rounded_rect(frame, left, top, w, height as u32, radius, fill, CLEAR);
        }
        if style.indicator_height > 0 {
            draw_rounded_rect(
                frame,
                left,
                strip_top,
                w,
                style.indicator_height as u32,
                style.rounding as u32,
                color,
                CLEAR,
            );
        }
        if style.render_titles {
            let pad = 4.min(w / 4);
            draw_label_in(
                frame,
                title,
                (left + pad as i32, top, w - 2 * pad, height as u32),
                style.font_size,
                style.text_color(active, key.bar.locked),
                family,
            );
        }
    }
}

fn create_strip() -> windows::core::Result<HWND> {
    let instance: HINSTANCE = unsafe { GetModuleHandleW(None)?.into() };
    let class = WNDCLASSW {
        lpfnWndProc: Some(tabs_wndproc),
        hInstance: instance,
        lpszClassName: TABS_CLASS,
        ..Default::default()
    };
    // Never focused, and not on the taskbar or Alt+Tab.
    let hwnd = unsafe {
        let _ = RegisterClassW(&raw const class);
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            TABS_CLASS,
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
    crate::win_util::mark_shell_overlay(hwnd);
    Ok(hwnd)
}

fn watch_titles() -> Option<TitleHook> {
    let hook = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_NAMECHANGE,
            EVENT_OBJECT_NAMECHANGE,
            None,
            Some(win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    (!hook.is_invalid()).then_some(TitleHook(hook))
}

/// The tab at `x` of a bar `width` wide; `None` in a gap between tabs.
fn tab_at(x: i32, width: i32, gap: i32, count: usize) -> Option<usize> {
    let step = (width + gap) as f32 / count as f32;
    if x < 0 || x >= width || step <= 0.0 {
        return None;
    }
    let index = (x as f32 / step) as usize;
    let within = x as f32 - index as f32 * step;
    (index < count && within < step - gap as f32).then_some(index)
}

unsafe extern "system" fn tabs_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONDOWN | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_MOUSEWHEEL => {}
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    let mut client = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &raw mut client) };
    let (mut focus, mut close) = (None, None);
    TARGETS.with_borrow_mut(|targets| {
        let Some(target) = targets.get_mut(&(hwnd.0 as isize)) else {
            return;
        };
        let count = target.windows.len();
        // The wheel's position is on the screen, so only the others use it.
        let x = i32::from(lparam.0 as i16);
        let tab = tab_at(x, client.right, target.gap, count).map(|i| target.windows[i]);
        match msg {
            WM_LBUTTONDOWN => focus = Some(tab.unwrap_or(target.shown)),
            WM_MBUTTONDOWN => target.pressed = tab,
            WM_MBUTTONUP => {
                let pressed = target.pressed.take();
                close = tab.filter(|_| target.middle_click_close && pressed == tab);
            }
            _ if target.scrolling => {
                let shown = target.windows.iter().position(|w| *w == target.shown);
                let down = ((wparam.0 >> 16) as i16) < 0;
                let step = if down { 1 } else { count - 1 };
                focus = shown.map(|i| target.windows[(i + step) % count]);
            }
            _ => {}
        }
    });
    if let Some(window) = focus {
        let _ = dispatch(WmCommand::FocusWindow(window));
    }
    if let Some(window) = close {
        morph::ask_to_close(HWND(window.0 as *mut c_void));
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::tab_at;

    #[test]
    fn a_click_finds_its_tab_and_misses_the_gaps() {
        // Two tabs of 100 with a gap of 10.
        let at = |x| tab_at(x, 210, 10, 2);
        assert_eq!(
            [at(0), at(99), at(110), at(209)],
            [Some(0), Some(0), Some(1), Some(1)]
        );
        assert_eq!([at(-1), at(105), at(210)], [None; 3]);
    }
}
