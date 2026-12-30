//! Hyprland-style Dwindle (BSP), Master-Stack, and Monocle layout solver.

use crate::geometry::{Rect, SplitAxis};
use crate::snapshot::{LayoutMode, WindowId, WindowPlacement};

/// The corner of a window that a resize grabs: right and bottom unless set.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Corner {
    pub left: bool,
    pub top: bool,
}

/// How far an edge or corner was dragged to resize a window from `before` to
/// `after`, and which one. `None` if it was moved, snapped or left as it was.
pub fn dragged_edge(before: Rect, after: Rect) -> Option<((i32, i32), Corner)> {
    // Windows may round a rect by a pixel or two.
    let moved = |by: i32| by.abs() > 2;
    let along = |start: i32, end: i32| match (moved(start), moved(end)) {
        (true, true) => None,
        (true, false) => Some((start, true)),
        (false, true) => Some((end, false)),
        (false, false) => Some((0, false)),
    };
    let (dx, left) = along(after.left - before.left, after.right - before.right)?;
    let (dy, top) = along(after.top - before.top, after.bottom - before.bottom)?;
    ((dx, dy) != (0, 0)).then_some(((dx, dy), Corner { left, top }))
}

/// A node in a binary space partition (BSP) tiling tree.
#[derive(Clone, Debug, PartialEq)]
pub enum BspNode {
    Leaf(WindowId),
    Split {
        axis: SplitAxis,
        /// Fraction `[0.15, 0.85]` allocated to `first`.
        ratio: f32,
        first: Box<BspNode>,
        second: Box<BspNode>,
    },
}

impl BspNode {
    pub fn contains(&self, target: WindowId) -> bool {
        match self {
            Self::Leaf(id) => *id == target,
            Self::Split { first, second, .. } => first.contains(target) || second.contains(target),
        }
    }

    pub fn leaf_count(&self) -> usize {
        match self {
            Self::Leaf(_) => 1,
            Self::Split { first, second, .. } => first.leaf_count() + second.leaf_count(),
        }
    }

    pub fn collect_leaves(&self, out: &mut Vec<WindowId>) {
        match self {
            Self::Leaf(id) => out.push(*id),
            Self::Split { first, second, .. } => {
                first.collect_leaves(out);
                second.collect_leaves(out);
            }
        }
    }

    /// Replaces `old` with `new` in place (preserving split axes and ratios for tabbed groups).
    pub fn replace_leaf(&mut self, old: WindowId, new: WindowId) -> bool {
        match self {
            Self::Leaf(id) if *id == old => {
                *id = new;
                true
            }
            Self::Leaf(_) => false,
            Self::Split { first, second, .. } => {
                first.replace_leaf(old, new) || second.replace_leaf(old, new)
            }
        }
    }

    /// Inserts `new_win` by splitting the leaf `anchor` (or the deepest right-most leaf if `anchor`
    /// is missing) along its longer side inside `bounds` (Hyprland Dwindle behavior).
    pub fn insert_dwindle(
        &mut self,
        anchor: Option<WindowId>,
        new_win: WindowId,
        bounds: Rect,
        default_ratio: f32,
        gap: i32,
    ) -> bool {
        let ratio = default_ratio.clamp(0.15, 0.85);
        match self {
            Self::Leaf(existing) => {
                if anchor.is_none_or(|a| a == *existing) {
                    let axis = bounds.auto_split_axis();
                    let old = *existing;
                    *self = Self::Split {
                        axis,
                        ratio,
                        first: Box::new(Self::Leaf(old)),
                        second: Box::new(Self::Leaf(new_win)),
                    };
                    true
                } else {
                    false
                }
            }
            Self::Split {
                axis,
                ratio: node_ratio,
                first,
                second,
            } => {
                let (r1, r2) = bounds.split(*axis, *node_ratio, gap);
                if let Some(a) = anchor {
                    if first.contains(a) {
                        return first.insert_dwindle(Some(a), new_win, r1, ratio, gap);
                    }
                    if second.contains(a) {
                        return second.insert_dwindle(Some(a), new_win, r2, ratio, gap);
                    }
                }
                // Fallback: split the smaller/second branch so the tree stays spiral-like.
                second.insert_dwindle(None, new_win, r2, ratio, gap)
            }
        }
    }

    /// Removes `target` from the tree, collapsing its parent split if found.
    /// Returns `(removed, replacement_node_if_root_became_empty)`.
    pub fn remove(self, target: WindowId) -> (Option<Self>, bool) {
        match self {
            Self::Leaf(id) => {
                if id == target {
                    (None, true)
                } else {
                    (Some(Self::Leaf(id)), false)
                }
            }
            Self::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                if first.contains(target) {
                    let (new_first, removed) = first.remove(target);
                    match new_first {
                        Some(f) => (
                            Some(Self::Split {
                                axis,
                                ratio,
                                first: Box::new(f),
                                second,
                            }),
                            removed,
                        ),
                        None => (Some(*second), removed),
                    }
                } else if second.contains(target) {
                    let (new_second, removed) = second.remove(target);
                    match new_second {
                        Some(s) => (
                            Some(Self::Split {
                                axis,
                                ratio,
                                first,
                                second: Box::new(s),
                            }),
                            removed,
                        ),
                        None => (Some(*first), removed),
                    }
                } else {
                    (
                        Some(Self::Split {
                            axis,
                            ratio,
                            first,
                            second,
                        }),
                        false,
                    )
                }
            }
        }
    }

    /// Swaps two window leaves in place, preserving all split geometry.
    pub fn swap(&mut self, a: WindowId, b: WindowId) {
        if a == b {
            return;
        }
        match self {
            Self::Leaf(id) => {
                if *id == a {
                    *id = b;
                } else if *id == b {
                    *id = a;
                }
            }
            Self::Split { first, second, .. } => {
                first.swap(a, b);
                second.swap(a, b);
            }
        }
    }

    /// Toggles the split axis of the immediate parent split containing `target`.
    pub fn toggle_parent_split(&mut self, target: WindowId) -> bool {
        match self {
            Self::Leaf(_) => false,
            Self::Split {
                axis,
                first,
                second,
                ..
            } => {
                let direct_child = matches!(first.as_ref(), Self::Leaf(id) if *id == target)
                    || matches!(second.as_ref(), Self::Leaf(id) if *id == target);
                if direct_child {
                    *axis = axis.toggle();
                    true
                } else if first.contains(target) {
                    first.toggle_parent_split(target)
                } else if second.contains(target) {
                    second.toggle_parent_split(target)
                } else {
                    false
                }
            }
        }
    }

    /// Adjusts the split ratio of the immediate parent split containing `target`.
    /// Positive `delta` grows the branch containing `target`.
    pub fn resize_parent(&mut self, target: WindowId, delta: f32) -> bool {
        match self {
            Self::Leaf(_) => false,
            Self::Split {
                ratio,
                first,
                second,
                ..
            } => {
                if matches!(first.as_ref(), Self::Leaf(id) if *id == target) {
                    *ratio = (*ratio + delta).clamp(0.15, 0.85);
                    true
                } else if matches!(second.as_ref(), Self::Leaf(id) if *id == target) {
                    *ratio = (*ratio - delta).clamp(0.15, 0.85);
                    true
                } else if first.contains(target) {
                    first.resize_parent(target, delta)
                } else if second.contains(target) {
                    second.resize_parent(target, delta)
                } else {
                    false
                }
            }
        }
    }

    /// Moves the edges at the grabbed corner of `target` by `(dx, dy)`, as
    /// Hyprland's `smart_resizing` does: every other edge of the window stays
    /// where it is. An edge on the border of `bounds` can't move, so there the
    /// nearest edge on the other side does.
    pub fn drag_corner(
        &mut self,
        target: WindowId,
        bounds: Rect,
        gap: i32,
        (dx, dy): (i32, i32),
        corner: Corner,
    ) -> bool {
        let mut path = Vec::new();
        if !self.path_to(target, &mut path) {
            return false;
        }
        let x = self.drag_edge(&path, bounds, gap, SplitAxis::Horizontal, dx, corner.left);
        let y = self.drag_edge(&path, bounds, gap, SplitAxis::Vertical, dy, corner.top);
        x || y
    }

    /// The turns from this node down to `target`: true for the second child.
    fn path_to(&self, target: WindowId, path: &mut Vec<bool>) -> bool {
        match self {
            Self::Leaf(id) => *id == target,
            Self::Split { first, second, .. } => {
                for (child, is_second) in [(first, false), (second, true)] {
                    path.push(is_second);
                    if child.path_to(target, path) {
                        return true;
                    }
                    path.pop();
                }
                false
            }
        }
    }

    fn drag_edge(
        &mut self,
        path: &[bool],
        bounds: Rect,
        gap: i32,
        along: SplitAxis,
        by: i32,
        start: bool,
    ) -> bool {
        // The splits along this axis: depth and where the first half ends.
        let mut splits = Vec::new();
        let (mut node, mut rect) = (&*self, bounds);
        for (depth, &is_second) in path.iter().enumerate() {
            let Self::Split {
                axis,
                ratio,
                first,
                second,
            } = node
            else {
                break;
            };
            let (r1, r2) = rect.split(*axis, *ratio, gap);
            if *axis == along {
                splits.push((
                    depth,
                    if along == SplitAxis::Horizontal {
                        r1.right
                    } else {
                        r1.bottom
                    },
                ));
            }
            (node, rect) = if is_second { (second, r2) } else { (first, r1) };
        }
        if by == 0 || splits.is_empty() {
            return false;
        }
        let grabbed = splits
            .iter()
            .rposition(|&(depth, _)| path[depth] == start)
            .unwrap_or(splits.len() - 1);
        for (i, &(depth, edge)) in splits.iter().enumerate().skip(grabbed) {
            let to = if i == grabbed { edge + by } else { edge };
            self.set_edge(&path[..depth], bounds, gap, to);
        }
        true
    }

    /// Puts the end of the first half of the split at `path` at `edge`.
    fn set_edge(&mut self, path: &[bool], bounds: Rect, gap: i32, edge: i32) {
        let Self::Split {
            axis,
            ratio,
            first,
            second,
        } = self
        else {
            return;
        };
        if let Some((&is_second, rest)) = path.split_first() {
            let (r1, r2) = bounds.split(*axis, *ratio, gap);
            let (child, rect) = if is_second { (second, r2) } else { (first, r1) };
            return child.set_edge(rest, rect, gap, edge);
        }
        let (start, length) = match axis {
            SplitAxis::Horizontal => (bounds.left, bounds.width()),
            SplitAxis::Vertical => (bounds.top, bounds.height()),
        };
        let usable = (length - gap.max(0)).max(2);
        *ratio = ((edge - start) as f32 / usable as f32).clamp(0.1, 0.9);
    }

    /// Computes final tiled rects for every leaf in the BSP tree.
    pub fn solve(&self, bounds: Rect, gap: i32, out: &mut Vec<WindowPlacement>) {
        match self {
            Self::Leaf(window) => out.push(WindowPlacement {
                window: *window,
                rect: bounds,
            }),
            Self::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let (r1, r2) = bounds.split(*axis, *ratio, gap);
                first.solve(r1, gap, out);
                second.solve(r2, gap, out);
            }
        }
    }
}

/// Shares the height of `column` between `windows`, from the top down.
fn stack_column(windows: &[WindowId], column: Rect, gap: i32, out: &mut Vec<WindowPlacement>) {
    let n = windows.len() as i32;
    let usable_h = (column.height() - gap * (n - 1)).max(n);
    let base_h = usable_h / n;
    let rem = usable_h % n;
    let mut y = column.top;
    for (idx, &window) in windows.iter().enumerate() {
        let h = base_h + i32::from((idx as i32) < rem);
        let bottom = if idx + 1 == windows.len() {
            column.bottom
        } else {
            (y + h).min(column.bottom)
        };
        out.push(WindowPlacement {
            window,
            rect: Rect::new(column.left, y, column.right, bottom),
        });
        y = bottom + gap;
    }
}

/// Solves positions for `windows` under `mode`, `gaps_in`, `gaps_out`, and `no_gaps_when_only`.
/// The master side has the given share of the width and number of windows.
pub fn solve_workspace_layout(
    mode: LayoutMode,
    tree: Option<&BspNode>,
    (master_ratio, masters): (f32, usize),
    work_area: Rect,
    gaps_in: i32,
    gaps_out: i32,
    no_gaps_when_only: bool,
) -> Vec<WindowPlacement> {
    let Some(tree) = tree else {
        return Vec::new();
    };
    let count = tree.leaf_count();
    if count == 0 {
        return Vec::new();
    }
    let effective_outer = if count == 1 && no_gaps_when_only {
        0
    } else {
        gaps_out.max(0)
    };
    let area = work_area.inset(effective_outer);
    if area.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(count);
    match mode {
        LayoutMode::Dwindle => {
            tree.solve(area, gaps_in.max(0), &mut out);
        }
        LayoutMode::Monocle => {
            let mut leaves = Vec::with_capacity(count);
            tree.collect_leaves(&mut leaves);
            for window in leaves {
                out.push(WindowPlacement { window, rect: area });
            }
        }
        LayoutMode::Master => {
            let mut leaves = Vec::with_capacity(count);
            tree.collect_leaves(&mut leaves);
            if leaves.len() == 1 {
                out.push(WindowPlacement {
                    window: leaves[0],
                    rect: area,
                });
            } else {
                let gap = gaps_in.max(0);
                let (master_rect, stack_rect) =
                    area.split(SplitAxis::Horizontal, master_ratio, gap);
                let (masters, stack) = leaves.split_at(masters.clamp(1, count - 1));
                stack_column(masters, master_rect, gap, &mut out);
                stack_column(stack, stack_rect, gap, &mut out);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dragged_edge_is_told_from_a_move() {
        let before = Rect::new(100, 100, 500, 400);
        let edge = |l, t, r, b| dragged_edge(before, Rect::new(l, t, r, b));
        let corner = |left, top| Corner { left, top };
        assert_eq!(
            edge(100, 100, 560, 401),
            Some(((60, 0), corner(false, false)))
        );
        assert_eq!(
            edge(70, 80, 500, 400),
            Some(((-30, -20), corner(true, true)))
        );
        // Moved by its title bar, snapped to half a screen, not moved at all.
        assert_eq!(edge(150, 130, 550, 430), None);
        assert_eq!(edge(0, 0, 960, 1040), None);
        assert_eq!(edge(101, 100, 501, 400), None);
    }

    #[test]
    fn dragging_a_corner_leaves_the_other_edges_in_place() {
        let split = |axis, first, second| BspNode::Split {
            axis,
            ratio: 0.5,
            first: Box::new(first),
            second: Box::new(second),
        };
        let leaf = |id| BspNode::Leaf(WindowId(id));
        // 1 | 2 | 3, with 4 below 3.
        let right = split(SplitAxis::Vertical, leaf(3), leaf(4));
        let columns = split(SplitAxis::Horizontal, leaf(2), right);
        let start = split(SplitAxis::Horizontal, leaf(1), columns);
        let bounds = Rect::new(0, 0, 1010, 810);
        // Where columns 1 and 2 end, and where 3 ends.
        let drag = |window, by, left, top| {
            let mut tree = start.clone();
            tree.drag_corner(WindowId(window), bounds, 10, by, Corner { left, top });
            let mut out = Vec::new();
            tree.solve(bounds, 10, &mut out);
            [out[0].rect.right, out[1].rect.right, out[2].rect.bottom]
        };
        assert_eq!(drag(1, (0, 0), false, false), [500, 755, 400]);
        assert_eq!(drag(2, (-100, 50), true, true), [400, 755, 400], "left");
        assert_eq!(drag(2, (50, 0), false, false), [500, 805, 400], "right");
        assert_eq!(
            drag(1, (30, 0), true, false),
            [530, 770, 400],
            "screen edge"
        );
        assert_eq!(drag(4, (-20, 60), true, true), [500, 735, 460], "both ways");
        assert_eq!(drag(3, (0, 60), true, false), [500, 755, 460]);
    }
}
