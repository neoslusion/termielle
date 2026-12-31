//! Core geometry primitives for window layout and spatial navigation.

use serde::{Deserialize, Serialize};

/// An integer screen rectangle in physical desktop coordinates (`left < right`, `top < bottom`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn width(self) -> i32 {
        let d = self.right - self.left;
        if d > 0 { d } else { 0 }
    }

    pub const fn height(self) -> i32 {
        let d = self.bottom - self.top;
        if d > 0 { d } else { 0 }
    }

    pub const fn is_empty(self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }

    /// Shrinks the rectangle symmetrically on all four edges.
    pub fn inset(self, amount: i32) -> Self {
        let max_x = self.width() / 2;
        let max_y = self.height() / 2;
        let dx = amount.clamp(0, max_x);
        let dy = amount.clamp(0, max_y);
        Self {
            left: self.left + dx,
            top: self.top + dy,
            right: self.right - dx,
            bottom: self.bottom - dy,
        }
    }

    /// This rectangle moved, not resized, to lie inside `area`. `None` if it
    /// already does or doesn't fit.
    pub fn moved_into(self, area: Self) -> Option<Self> {
        if self.width() > area.width() || self.height() > area.height() {
            return None;
        }
        let left = self.left.clamp(area.left, area.right - self.width());
        let top = self.top.clamp(area.top, area.bottom - self.height());
        let moved = Self::new(left, top, left + self.width(), top + self.height());
        (moved != self).then_some(moved)
    }

    pub fn center(self) -> (f32, f32) {
        (
            (self.left + self.right) as f32 * 0.5,
            (self.top + self.bottom) as f32 * 0.5,
        )
    }

    /// Splits the rectangle along `axis` with `ratio` in `(0.1, 0.9)` and `gap` pixels between halves.
    pub fn split(self, axis: SplitAxis, ratio: f32, gap: i32) -> (Self, Self) {
        let ratio = ratio.clamp(0.1, 0.9);
        let gap = gap.max(0);
        match axis {
            SplitAxis::Horizontal => {
                let usable = (self.width() - gap).max(2);
                let first_w = ((usable as f32) * ratio).round() as i32;
                let first_w = first_w.clamp(1, usable - 1);
                let first_right = self.left + first_w;
                let second_left = (first_right + gap).min(self.right);
                (
                    Self {
                        left: self.left,
                        top: self.top,
                        right: first_right,
                        bottom: self.bottom,
                    },
                    Self {
                        left: second_left,
                        top: self.top,
                        right: self.right,
                        bottom: self.bottom,
                    },
                )
            }
            SplitAxis::Vertical => {
                let usable = (self.height() - gap).max(2);
                let first_h = ((usable as f32) * ratio).round() as i32;
                let first_h = first_h.clamp(1, usable - 1);
                let first_bottom = self.top + first_h;
                let second_top = (first_bottom + gap).min(self.bottom);
                (
                    Self {
                        left: self.left,
                        top: self.top,
                        right: self.right,
                        bottom: first_bottom,
                    },
                    Self {
                        left: self.left,
                        top: second_top,
                        right: self.right,
                        bottom: self.bottom,
                    },
                )
            }
        }
    }

    /// Preferred split axis for Hyprland-style dwindle: splits along the longer side.
    pub const fn auto_split_axis(self) -> SplitAxis {
        if self.width() >= self.height() {
            SplitAxis::Horizontal
        } else {
            SplitAxis::Vertical
        }
    }
}

/// Cardinal direction for Hyprland-style focus and window swap commands.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "l" | "left" => Some(Self::Left),
            "r" | "right" => Some(Self::Right),
            "u" | "up" => Some(Self::Up),
            "d" | "down" => Some(Self::Down),
            _ => None,
        }
    }
}

/// Binary split direction inside a BSP container.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitAxis {
    /// Side-by-side (left | right).
    Horizontal,
    /// Stacked (top / bottom).
    Vertical,
}

impl SplitAxis {
    pub const fn toggle(self) -> Self {
        match self {
            Self::Horizontal => Self::Vertical,
            Self::Vertical => Self::Horizontal,
        }
    }
}

/// Scores a candidate rectangle as a neighbor of `origin` in `dir`.
/// Lower scores are closer/more aligned; `None` means `candidate` is not in `dir`.
pub fn directional_score(origin: Rect, candidate: Rect, dir: Direction) -> Option<f32> {
    let (ox, oy) = origin.center();
    let (cx, cy) = candidate.center();
    let (primary, secondary, overlap) = match dir {
        Direction::Left => {
            if cx >= ox - 1.0 {
                return None;
            }
            let overlap =
                (origin.bottom.min(candidate.bottom) - origin.top.max(candidate.top)).max(0);
            (ox - cx, (oy - cy).abs(), overlap)
        }
        Direction::Right => {
            if cx <= ox + 1.0 {
                return None;
            }
            let overlap =
                (origin.bottom.min(candidate.bottom) - origin.top.max(candidate.top)).max(0);
            (cx - ox, (oy - cy).abs(), overlap)
        }
        Direction::Up => {
            if cy >= oy - 1.0 {
                return None;
            }
            let overlap =
                (origin.right.min(candidate.right) - origin.left.max(candidate.left)).max(0);
            (oy - cy, (ox - cx).abs(), overlap)
        }
        Direction::Down => {
            if cy <= oy + 1.0 {
                return None;
            }
            let overlap =
                (origin.right.min(candidate.right) - origin.left.max(candidate.left)).max(0);
            (cy - oy, (ox - cx).abs(), overlap)
        }
    };
    // Strongly prefer candidates that overlap along the orthogonal edge (true shared border).
    let overlap_bonus = if overlap > 0 { 0.0 } else { 10_000.0 };
    Some(overlap_bonus + primary + secondary * 2.5)
}

#[cfg(test)]
mod tests {
    use super::Rect;

    #[test]
    fn a_flyout_under_the_bar_moves_beside_it() {
        let area = Rect::new(66, 14, 2546, 1426);
        // OneDrive's, 16 px from the edge where the bar is 60 px wide.
        let flyout = Rect::new(16, 567, 466, 1367);
        assert_eq!(flyout.moved_into(area), Some(Rect::new(66, 567, 516, 1367)));
        assert_eq!(Rect::new(100, 100, 550, 900).moved_into(area), None);
        assert_eq!(Rect::new(0, 0, 2560, 1440).moved_into(area), None);
    }
}
