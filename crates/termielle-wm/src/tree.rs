//! Hyprland-style Dwindle (BSP), Master-Stack, and Monocle layout solver.

use crate::geometry::{Rect, SplitAxis};
use crate::snapshot::{LayoutMode, WindowId, WindowPlacement};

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

/// Solves positions for `windows` under `mode`, `gaps_in`, `gaps_out`, and `no_gaps_when_only`.
pub fn solve_workspace_layout(
    mode: LayoutMode,
    tree: Option<&BspNode>,
    master_ratio: f32,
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
                out.push(WindowPlacement {
                    window: leaves[0],
                    rect: master_rect,
                });
                let stack = &leaves[1..];
                let n = stack.len() as i32;
                let total_gaps = gap * (n - 1);
                let usable_h = (stack_rect.height() - total_gaps).max(n);
                let base_h = usable_h / n;
                let rem = usable_h % n;
                let mut y = stack_rect.top;
                for (idx, &window) in stack.iter().enumerate() {
                    let h = base_h + i32::from((idx as i32) < rem);
                    let bottom = if idx + 1 == stack.len() {
                        stack_rect.bottom
                    } else {
                        (y + h).min(stack_rect.bottom)
                    };
                    out.push(WindowPlacement {
                        window,
                        rect: Rect::new(stack_rect.left, y, stack_rect.right, bottom),
                    });
                    y = bottom + gap;
                }
            }
        }
    }
    out
}
