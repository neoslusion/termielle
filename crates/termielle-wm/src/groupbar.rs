//! The tab bar above a window group (Hyprland's `group:groupbar:*`), and the
//! border colours a group can have of its own.

use serde::{Deserialize, Serialize};

use crate::dotfiles::{parse_first_i32, parse_hypr_bool, parse_hypr_color_bgra};
use crate::geometry::Rect;
use crate::snapshot::WindowId;

/// A colour for each state a tab or a group can be in, as BGRA.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StateColors<T> {
    pub active: T,
    pub inactive: T,
    pub locked_active: T,
    pub locked_inactive: T,
}

impl<T: Copy> StateColors<T> {
    pub fn pick(&self, active: bool, locked: bool) -> T {
        match (active, locked) {
            (true, false) => self.active,
            (false, false) => self.inactive,
            (true, true) => self.locked_active,
            (false, true) => self.locked_inactive,
        }
    }
}

/// `group:col.border_*`; a colour not set is the one of any other window.
pub type GroupBorders = StateColors<Option<[u8; 4]>>;

/// Lengths are logical pixels. The defaults are Hyprland's.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GroupBar {
    pub enabled: bool,
    pub height: i32,
    pub gaps_in: i32,
    pub gaps_out: i32,
    pub keep_upper_gap: bool,
    pub indicator_height: i32,
    pub indicator_gap: i32,
    /// Fill the tabs with their colour, not just the indicator strip.
    pub gradients: bool,
    pub render_titles: bool,
    pub rounding: i32,
    pub gradient_rounding: i32,
    /// Empty is the shell's own font.
    pub font_family: String,
    pub font_size: i32,
    pub text: [u8; 4],
    pub text_inactive: Option<[u8; 4]>,
    pub text_locked_active: Option<[u8; 4]>,
    pub text_locked_inactive: Option<[u8; 4]>,
    pub colors: StateColors<[u8; 4]>,
    /// The wheel over the tabs switches between them.
    pub scrolling: bool,
    pub middle_click_close: bool,
}

impl Default for GroupBar {
    fn default() -> Self {
        Self {
            enabled: true,
            height: 14,
            gaps_in: 2,
            gaps_out: 2,
            keep_upper_gap: true,
            indicator_height: 3,
            indicator_gap: 0,
            gradients: false,
            render_titles: true,
            rounding: 1,
            gradient_rounding: 2,
            font_family: String::new(),
            font_size: 8,
            text: [0xff; 4],
            text_inactive: None,
            text_locked_active: None,
            text_locked_inactive: None,
            colors: StateColors {
                active: [0x00, 0xff, 0xff, 0x66],
                inactive: [0x00, 0x77, 0x77, 0x66],
                locked_active: [0x00, 0x55, 0xff, 0x66],
                locked_inactive: [0x00, 0x55, 0x77, 0x66],
            },
            scrolling: true,
            middle_click_close: true,
        }
    }
}

impl GroupBar {
    /// Reads `group:groupbar:<key> = <val>`. `None`: not an option used here;
    /// `Some(false)`: the value can't be read.
    pub(crate) fn set(&mut self, key: &str, val: &str) -> Option<bool> {
        fn put<T>(slot: &mut T, value: Option<T>) -> bool {
            value.map(|v| *slot = v).is_some()
        }
        let flag = || parse_hypr_bool(val);
        let length = |min, max| parse_first_i32(val).map(|v| v.clamp(min, max));
        // Of a gradient, the first colour.
        let color = || val.split_whitespace().find_map(parse_hypr_color_bgra);
        // `-1` follows the other text colours.
        let text = || match val.trim() {
            "-1" => Some(None),
            _ => color().map(Some),
        };
        Some(match key {
            "enabled" => put(&mut self.enabled, flag()),
            "height" => put(&mut self.height, length(1, 64)),
            "gaps_in" => put(&mut self.gaps_in, length(0, 20)),
            "gaps_out" => put(&mut self.gaps_out, length(0, 20)),
            "keep_upper_gap" => put(&mut self.keep_upper_gap, flag()),
            "indicator_height" => put(&mut self.indicator_height, length(0, 64)),
            "indicator_gap" => put(&mut self.indicator_gap, length(0, 64)),
            "gradients" => put(&mut self.gradients, flag()),
            "render_titles" => put(&mut self.render_titles, flag()),
            "rounding" => put(&mut self.rounding, length(0, 40)),
            "gradient_rounding" => put(&mut self.gradient_rounding, length(0, 40)),
            "font_family" => {
                let name = val.trim().trim_matches('"');
                self.font_family = if name == "[[EMPTY]]" { "" } else { name }.to_owned();
                true
            }
            "font_size" => put(&mut self.font_size, length(2, 64)),
            "text_color" => put(&mut self.text, color()),
            "text_color_inactive" => put(&mut self.text_inactive, text()),
            "text_color_locked_active" => put(&mut self.text_locked_active, text()),
            "text_color_locked_inactive" => put(&mut self.text_locked_inactive, text()),
            "col.active" => put(&mut self.colors.active, color()),
            "col.inactive" => put(&mut self.colors.inactive, color()),
            "col.locked_active" => put(&mut self.colors.locked_active, color()),
            "col.locked_inactive" => put(&mut self.colors.locked_inactive, color()),
            "scrolling" => put(&mut self.scrolling, flag()),
            "middle_click_close" => put(&mut self.middle_click_close, flag()),
            _ => return None,
        })
    }

    /// The height of the tabs themselves, without the indicator strip.
    pub fn tab_height(&self) -> i32 {
        if self.gradients || self.render_titles {
            self.height
        } else {
            0
        }
    }

    /// What the bar takes from the top of a group's tile.
    pub fn reserved(&self) -> i32 {
        if !self.enabled {
            return 0;
        }
        self.gaps_out * (1 + i32::from(self.keep_upper_gap))
            + self.indicator_height
            + self.indicator_gap
            + self.tab_height()
    }

    pub fn text_color(&self, active: bool, locked: bool) -> [u8; 4] {
        let inactive = self.text_inactive.unwrap_or(self.text);
        match (active, locked) {
            (true, false) => self.text,
            (false, false) => inactive,
            (true, true) => self.text_locked_active.unwrap_or(self.text),
            (false, true) => self.text_locked_inactive.unwrap_or(inactive),
        }
    }
}

/// The tabs to draw for one group on screen.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TabBar {
    /// The strip above the window, gaps included, in physical pixels.
    pub rect: Rect,
    /// In an order that stays put while the tabs are cycled.
    pub windows: Vec<WindowId>,
    pub shown: WindowId,
    pub locked: bool,
}
