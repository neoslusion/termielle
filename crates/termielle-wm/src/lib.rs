//! Pure Rust Hyprland-style tiling window manager core.
//!
//! Platform-independent: owns workspaces, Dwindle BSP / Master-Stack / Monocle
//! layouts, floating windows, focus history, directional navigation, window
//! rules, and emits deterministic [`LayoutPlan`] diffs for the Win32 runtime.

pub mod animation;
pub mod coverage;
pub mod dotfiles;
pub mod fonts;
pub mod geometry;
pub mod groupbar;
#[cfg(feature = "lua")]
pub mod hypr_lua;
pub mod rules;
pub mod schemes;
pub mod snapshot;
pub mod tree;

use crate::dotfiles::WorkspacePlace;
use std::collections::{BTreeMap, HashMap, HashSet};

use geometry::{Direction, Rect, directional_score};
use groupbar::{GroupBar, TabBar};
use rules::{FloatEffects, RuleAction, WindowDescriptor, WindowRule, evaluate_rules};
use serde::{Deserialize, Serialize};
use snapshot::{
    ClientInfo, LayoutMode, LayoutPlan, MonitorId, MonitorSnapshot, WindowId, WindowPlacement,
    WmSnapshot, WorkspaceInfo,
};
use tree::{BspNode, Corner, solve_workspace_layout};

/// Numbered workspaces: ten of Caelestia's groups of ten.
pub const MAX_WORKSPACES: u8 = 100;
/// Workspaces in one group, reached with `Super+1..0`. The bar shows one group.
pub const WORKSPACE_GROUP: u8 = 10;

/// The workspace before the first one in `id`'s group: 0 for 1..=10, 10 for 11..=20.
pub const fn group_offset(id: u8) -> u8 {
    id.saturating_sub(1) / WORKSPACE_GROUP * WORKSPACE_GROUP
}

/// Layout and behavior parameters for the tiling engine.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TilingSettings {
    pub enabled: bool,
    pub gaps_in: i32,
    pub gaps_out: i32,
    pub default_layout: LayoutMode,
    pub default_split_ratio: f32,
    pub no_gaps_when_only: bool,
    /// Outer gap of a workspace showing one tiled window (`workspace = w[tv1]`).
    pub single_gaps_out: Option<i32>,
    /// Outer gap of a workspace with a maximized window (`workspace = f[1]`).
    pub maximized_gaps_out: Option<i32>,
    /// A new window joins the focused group (`group:auto_group`).
    pub auto_group: bool,
    /// Asking for the workspace already shown goes back to the previous one
    /// (`binds:workspace_back_and_forth`).
    pub workspace_back_and_forth: bool,
    /// Another tile getting the focus ends the maximized state
    /// (`misc:on_focus_under_fullscreen = 2`); otherwise it takes it over.
    pub focus_ends_maximized: bool,
    /// A new tile takes the master side (`master:new_status = master`).
    pub new_is_master: bool,
    /// A new tile goes on top of the stack (`master:new_on_top`).
    pub new_on_top: bool,
    pub groupbar: GroupBar,
    pub workspace_count: u8,
    pub rules: Vec<WindowRule>,
}

impl Default for TilingSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            gaps_in: 6,
            gaps_out: 10,
            default_layout: LayoutMode::Dwindle,
            default_split_ratio: 0.5,
            no_gaps_when_only: false,
            single_gaps_out: None,
            maximized_gaps_out: None,
            auto_group: true,
            workspace_back_and_forth: false,
            focus_ends_maximized: true,
            new_is_master: false,
            new_on_top: false,
            groupbar: GroupBar::default(),
            workspace_count: 5,
            rules: Vec::new(),
        }
    }
}

impl TilingSettings {
    pub fn clamp(&mut self) {
        self.gaps_in = self.gaps_in.clamp(0, 64);
        self.gaps_out = self.gaps_out.clamp(0, 96);
        self.default_split_ratio = if self.default_split_ratio.is_finite() {
            self.default_split_ratio.clamp(0.2, 0.8)
        } else {
            0.5
        };
        self.workspace_count = self.workspace_count.clamp(1, WORKSPACE_GROUP);
    }
}

/// Hyprland's `layoutmsg` commands for the master layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MasterCommand {
    /// `swapwithmaster`: on the master itself, swaps with the top of the stack.
    Swap {
        ignore_master: bool,
    },
    /// `focusmaster`: on the master itself, focuses the top of the stack.
    Focus,
    /// `swapnext` and `swapprev`.
    SwapNext(i8),
    Add,
    Remove,
}

#[derive(Clone, Debug)]
struct WorkspaceState {
    id: u8,
    layout: LayoutMode,
    /// The layout is Monocle because a window was maximized.
    maximized: bool,
    master_ratio: f32,
    /// How many windows share the master side.
    masters: usize,
    tree: Option<BspNode>,
    /// Tabbed window groups keyed by the currently active visible leader in `tree`,
    /// holding hidden sibling tabs stacked in the exact same tile rect.
    groups: HashMap<WindowId, Vec<WindowId>>,
    floating: Vec<WindowId>,
    focused: Option<WindowId>,
}

impl WorkspaceState {
    fn new(id: u8, layout: LayoutMode, ratio: f32) -> Self {
        Self {
            id,
            layout,
            maximized: false,
            master_ratio: ratio.clamp(0.2, 0.8),
            masters: 1,
            tree: None,
            groups: HashMap::new(),
            floating: Vec::new(),
            focused: None,
        }
    }

    fn hidden_group_count(&self) -> usize {
        self.groups.values().map(Vec::len).sum()
    }

    fn window_count(&self) -> usize {
        self.tree.as_ref().map_or(0, BspNode::leaf_count)
            + self.hidden_group_count()
            + self.floating.len()
    }

    fn contains(&self, window: WindowId) -> bool {
        self.tree.as_ref().is_some_and(|t| t.contains(window))
            || self.floating.contains(&window)
            || self.groups.values().any(|tabs| tabs.contains(&window))
    }

    fn is_floating(&self, window: WindowId) -> bool {
        self.floating.contains(&window)
    }

    fn visible_windows(&self, out: &mut Vec<WindowId>) {
        if let Some(tree) = &self.tree {
            tree.collect_leaves(out);
        }
        out.extend_from_slice(&self.floating);
    }

    fn hidden_group_windows(&self, out: &mut Vec<WindowId>) {
        for tabs in self.groups.values() {
            out.extend_from_slice(tabs);
        }
    }

    fn all_windows(&self, out: &mut Vec<WindowId>) {
        self.visible_windows(out);
        self.hidden_group_windows(out);
    }

    /// Takes `window` out. In a group, the next tab takes over its tile.
    fn detach(&mut self, window: WindowId) {
        if let Some(mut tabs) = self.groups.remove(&window).filter(|t| !t.is_empty()) {
            let next = tabs.remove(0);
            if let Some(tree) = self.tree.as_mut() {
                let _ = tree.replace_leaf(window, next);
            }
            if !tabs.is_empty() {
                self.groups.insert(next, tabs);
            }
            if self.focused == Some(window) {
                self.focused = Some(next);
            }
            return;
        }
        for tabs in self.groups.values_mut() {
            tabs.retain(|&id| id != window);
        }
        self.groups.retain(|_, tabs| !tabs.is_empty());
        if let Some(tree) = self.tree.take() {
            self.tree = tree.remove(window).0;
        }
        self.floating.retain(|&id| id != window);
        if self.focused == Some(window) {
            self.focused = self.first_window();
        }
    }

    /// Shows `window` if it is a hidden tab, keeping the order of the tabs.
    fn raise_tab(&mut self, window: WindowId) {
        let Some((&leader, _)) = self.groups.iter().find(|(_, t)| t.contains(&window)) else {
            return;
        };
        let mut ring = vec![leader];
        ring.extend(self.groups.remove(&leader).unwrap_or_default());
        let at = ring.iter().position(|&w| w == window).unwrap_or(0);
        ring.rotate_left(at);
        ring.remove(0);
        if let Some(tree) = self.tree.as_mut() {
            let _ = tree.replace_leaf(leader, window);
        }
        self.groups.insert(window, ring);
    }

    fn first_window(&self) -> Option<WindowId> {
        let mut leaves = Vec::new();
        if let Some(tree) = &self.tree {
            tree.collect_leaves(&mut leaves);
            if let Some(&first) = leaves.first() {
                return Some(first);
            }
        }
        self.floating.first().copied()
    }
}

/// Information about a physical monitor's usable work area (excluding reserved bar).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MonitorWorkArea {
    pub id: MonitorId,
    pub work_area: Rect,
    pub primary: bool,
    /// Device pixels per logical pixel; gaps are set in logical pixels.
    pub scale: f32,
}

/// The pure tiling window manager state machine.
#[derive(Clone, Debug)]
pub struct WindowManager {
    settings: TilingSettings,
    monitors: Vec<MonitorWorkArea>,
    workspaces: Vec<WorkspaceState>,
    active_workspace: u8,
    /// The workspaces shown before this one, latest first.
    workspace_history: Vec<u8>,
    /// Active workspace per physical monitor (multi-monitor independent workspace sets).
    monitor_active_ws: HashMap<MonitorId, u8>,
    /// Currently focused physical monitor.
    focused_monitor: MonitorId,
    /// Owning monitor per numbered workspace (1..=MAX_WORKSPACES).
    workspace_monitor: HashMap<u8, MonitorId>,
    /// Maps every tracked window to its owning workspace ID (1..=MAX_WORKSPACES).
    window_workspace: HashMap<WindowId, u8>,
    /// Special scratchpad workspaces (e.g. `"special"`, `"sysmon"`, `"music"`).
    special_workspaces: BTreeMap<String, Vec<WindowId>>,
    /// Reverse lookup for windows living in a special workspace.
    window_special: HashMap<WindowId, String>,
    /// Currently revealed special workspace overlay, if any.
    active_special: Option<String>,
    /// Cached descriptors for `hyprctl clients` / `activewindow` queries.
    descriptors: HashMap<WindowId, WindowDescriptor>,
    /// Remembered floating geometry per window (`tile -> float` restores size/pos).
    saved_float_rects: HashMap<WindowId, Rect>,
    /// Last computed tiled rectangles for directional focus/swap & drag-to-swap queries.
    last_rects: HashMap<WindowId, Rect>,
    /// Set of ignored windows so repeated events are fast O(1) skips.
    ignored: HashSet<WindowId>,
    /// Floating windows shown on every workspace (Hyprland `pin`).
    pinned: HashSet<WindowId>,
    /// Every window of the groups that take no new ones.
    locked_groups: HashSet<WindowId>,
}

impl WindowManager {
    pub fn new(mut settings: TilingSettings, monitors: Vec<MonitorWorkArea>) -> Self {
        settings.clamp();
        let workspaces = (1..=MAX_WORKSPACES)
            .map(|id| {
                WorkspaceState::new(id, settings.default_layout, settings.default_split_ratio)
            })
            .collect();
        let mut mgr = Self {
            settings,
            monitors: Vec::new(),
            workspaces,
            active_workspace: 1,
            workspace_history: Vec::new(),
            monitor_active_ws: HashMap::new(),
            focused_monitor: MonitorId(0),
            workspace_monitor: HashMap::new(),
            window_workspace: HashMap::new(),
            special_workspaces: BTreeMap::new(),
            window_special: HashMap::new(),
            active_special: None,
            descriptors: HashMap::new(),
            saved_float_rects: HashMap::new(),
            last_rects: HashMap::new(),
            ignored: HashSet::new(),
            pinned: HashSet::new(),
            locked_groups: HashSet::new(),
        };
        mgr.update_monitors(monitors);
        mgr
    }

    pub fn settings(&self) -> &TilingSettings {
        &self.settings
    }

    pub fn update_settings(&mut self, mut settings: TilingSettings) {
        settings.clamp();
        self.settings = settings;
        // Re-evaluate ignored cache when rules change.
        self.ignored.clear();
    }

    pub fn update_monitors(&mut self, monitors: Vec<MonitorWorkArea>) {
        if monitors.is_empty() {
            return;
        }
        self.monitors = monitors;
        let primary_id = self.primary_monitor_id();
        if !self.monitors.iter().any(|m| m.id == self.focused_monitor) {
            self.focused_monitor = primary_id;
        }
        let valid_ids: HashSet<MonitorId> = self.monitors.iter().map(|m| m.id).collect();
        self.monitor_active_ws
            .retain(|id, _| valid_ids.contains(id));
        self.workspace_monitor
            .retain(|_, id| valid_ids.contains(id));

        // Assign each monitor a distinct initial active workspace (primary=1, secondary=2, ...).
        let mut used: HashSet<u8> = self.monitor_active_ws.values().copied().collect();
        let mut ordered = self.monitors.clone();
        ordered.sort_by_key(|m| !m.primary);
        for mon in ordered {
            if let std::collections::hash_map::Entry::Vacant(slot) =
                self.monitor_active_ws.entry(mon.id)
            {
                let pick = (1..=MAX_WORKSPACES)
                    .find(|ws| !used.contains(ws))
                    .unwrap_or(1);
                slot.insert(pick);
                used.insert(pick);
                self.workspace_monitor.entry(pick).or_insert(mon.id);
            }
        }
        self.active_workspace = self
            .monitor_active_ws
            .get(&self.focused_monitor)
            .copied()
            .unwrap_or(self.active_workspace);
    }

    pub fn primary_monitor_id(&self) -> MonitorId {
        self.monitors
            .iter()
            .find(|m| m.primary)
            .or_else(|| self.monitors.first())
            .map_or(MonitorId(0), |m| m.id)
    }

    pub fn primary_work_area(&self) -> Rect {
        self.monitors
            .iter()
            .find(|m| m.primary)
            .or_else(|| self.monitors.first())
            .map_or(Rect::new(0, 0, 1920, 1080), |m| m.work_area)
    }

    pub fn monitor_work_area(&self, id: MonitorId) -> Rect {
        self.monitors
            .iter()
            .find(|m| m.id == id)
            .map_or_else(|| self.primary_work_area(), |m| m.work_area)
    }

    fn workspace_monitor_id(&self, ws_id: u8) -> MonitorId {
        self.workspace_monitor
            .get(&ws_id)
            .copied()
            .unwrap_or(self.focused_monitor)
    }

    pub fn workspace_work_area(&self, ws_id: u8) -> Rect {
        self.monitor_work_area(self.workspace_monitor_id(ws_id))
    }

    /// Inner and outer gap on monitor `id`, in device pixels.
    fn monitor_gaps(&self, id: MonitorId) -> (i32, i32) {
        (
            self.scaled(id, self.settings.gaps_in),
            self.scaled(id, self.settings.gaps_out),
        )
    }

    /// `length` in the device pixels of monitor `id`.
    pub fn scaled(&self, id: MonitorId, length: i32) -> i32 {
        let scale = self
            .monitors
            .iter()
            .find(|m| m.id == id)
            .map_or(1.0, |m| m.scale);
        (length as f32 * scale).round() as i32
    }

    /// The gaps of a workspace; Hyprland's `w[tv1]` and `f[1]` workspace
    /// rules give one with a single tile or a maximized window its own.
    fn workspace_gaps(&self, ws_id: u8) -> (i32, i32) {
        let ws = self.workspace(ws_id);
        let own = if ws.layout == LayoutMode::Monocle {
            self.settings.maximized_gaps_out
        } else if ws.tree.as_ref().is_some_and(|t| t.leaf_count() == 1) {
            self.settings.single_gaps_out
        } else {
            None
        };
        let monitor = self.workspace_monitor_id(ws_id);
        let (gaps_in, gaps_out) = self.monitor_gaps(monitor);
        (
            gaps_in,
            own.map_or(gaps_out, |gap| self.scaled(monitor, gap)),
        )
    }

    pub fn active_workspace(&self) -> u8 {
        self.active_workspace
    }

    pub fn active_special_workspace(&self) -> Option<&str> {
        self.active_special.as_deref()
    }

    pub fn is_managed(&self, window: WindowId) -> bool {
        self.window_workspace.contains_key(&window) || self.window_special.contains_key(&window)
    }

    pub fn managed_windows(&self) -> impl Iterator<Item = WindowId> {
        self.window_workspace
            .keys()
            .chain(self.window_special.keys())
            .copied()
    }

    /// How opaque the rules and the `decoration` settings make a window.
    pub fn window_alphas(
        &self,
        window: WindowId,
        decoration: rules::WindowAlphas,
    ) -> rules::WindowAlphas {
        self.descriptors.get(&window).map_or([255; 3], |desc| {
            rules::window_alphas(desc, &self.settings.rules, decoration)
        })
    }

    /// What the rules give a window; see [`rules::last_match`].
    pub fn window_rule<T>(
        &self,
        window: WindowId,
        value: impl Fn(&WindowRule) -> Option<T>,
    ) -> Option<T> {
        rules::last_match(self.descriptors.get(&window)?, &self.settings.rules, value)
    }

    /// See [`rules::idle_inhibit`].
    pub fn idle_inhibit(&self, window: WindowId) -> rules::IdleInhibit {
        self.descriptors
            .get(&window)
            .map(|desc| rules::idle_inhibit(desc, &self.settings.rules))
            .unwrap_or_default()
    }

    pub fn is_ignored(&self, window: WindowId) -> bool {
        self.ignored.contains(&window)
    }

    pub fn is_floating(&self, window: WindowId) -> bool {
        if let Some(&ws_id) = self.window_workspace.get(&window) {
            return self.workspace(ws_id).is_floating(window);
        }
        self.window_special.contains_key(&window)
    }

    /// Records the last floating rect so toggling `float -> tile -> float` preserves geometry.
    pub fn record_float_rect(&mut self, window: WindowId, rect: Rect) {
        if rect.width() >= 100 && rect.height() >= 80 {
            self.saved_float_rects.insert(window, rect);
        }
    }

    /// Returns the preferred floating rect for `window` (saved rect, or centered 65% x 70%).
    pub fn float_rect_for(&self, window: WindowId) -> Rect {
        if let Some(&saved) = self.saved_float_rects.get(&window) {
            return saved;
        }
        let area = self.window_workspace.get(&window).map_or_else(
            || self.monitor_work_area(self.focused_monitor),
            |&ws| self.workspace_work_area(ws),
        );
        let w = ((area.width() as f32) * 0.65).round() as i32;
        let h = ((area.height() as f32) * 0.70).round() as i32;
        let left = area.left + (area.width() - w) / 2;
        let top = area.top + (area.height() - h) / 2;
        Rect::new(left, top, left + w, top + h)
    }

    /// Registers a newly discovered window according to rules.
    /// Returns `true` if the window was added and layout changed.
    pub fn manage_window(&mut self, window: WindowId, desc: &WindowDescriptor) -> bool {
        if self.is_managed(window) {
            return false;
        }
        let disposition = evaluate_rules(desc, &self.settings.rules);
        if disposition.action == RuleAction::Ignore {
            self.ignored.insert(window);
            return false;
        }
        self.descriptors.insert(window, desc.clone());

        if let Some(special_raw) = disposition.special_workspace {
            let name = normalize_special_name(&special_raw);
            self.special_workspaces
                .entry(name.clone())
                .or_default()
                .push(window);
            self.window_special.insert(window, name);
            return true;
        }

        let target_ws = disposition
            .workspace
            .filter(|&id| (1..=MAX_WORKSPACES).contains(&id))
            .unwrap_or(self.active_workspace);
        self.workspace_monitor
            .entry(target_ws)
            .or_insert(self.focused_monitor);
        let work_area = self.workspace_work_area(target_ws);
        let default_ratio = self.settings.default_split_ratio;
        let (gaps_in, _) = self.workspace_gaps(target_ws);
        self.locked_groups.remove(&window);
        let group = self
            .workspace(target_ws)
            .focused
            .filter(|_| self.settings.auto_group && target_ws == self.active_workspace)
            .filter(|&f| self.is_group(f) && !self.is_group_locked(f));
        if disposition.action == RuleAction::Tile && group.is_none() {
            self.end_maximized_for(target_ws, window);
        }
        let (new_is_master, new_on_top) = (self.settings.new_is_master, self.settings.new_on_top);
        let master_layout = self.uses_master(target_ws);
        let ws = self.workspace_mut(target_ws);
        match disposition.action {
            RuleAction::Tile => {
                if let Some(leader) = group {
                    // Beside the shown tab, and shown instead of it.
                    ws.groups.entry(leader).or_default().insert(0, window);
                    ws.raise_tab(window);
                } else if let Some(tree) = &mut ws.tree {
                    let mut leaves = Vec::new();
                    tree.collect_leaves(&mut leaves);
                    let first = leaves[0];
                    let anchor = if !master_layout {
                        ws.focused.filter(|f| tree.contains(*f))
                    } else if new_is_master {
                        Some(first)
                    } else if new_on_top {
                        leaves.get(ws.masters.clamp(1, leaves.len()) - 1).copied()
                    } else {
                        leaves.last().copied()
                    };
                    tree.insert_dwindle(anchor, window, work_area, default_ratio, gaps_in);
                    if master_layout && new_is_master {
                        tree.swap(first, window);
                    }
                } else {
                    ws.tree = Some(BspNode::Leaf(window));
                }
                ws.focused = Some(window);
            }
            RuleAction::Float => {
                ws.floating.push(window);
                ws.focused = Some(window);
            }
            RuleAction::Ignore => unreachable!(),
        }
        self.window_workspace.insert(window, target_ws);
        if disposition.action == RuleAction::Float
            && FloatEffects::for_window(desc, &self.settings.rules).pin
        {
            self.pinned.insert(window);
        }
        true
    }

    /// Where `window`'s rules (`size`, `move`, `center`) place it as a new
    /// floating window, given its own rect; `None` when no rule does.
    pub fn rule_float_rect(&mut self, window: WindowId, current: Rect) -> Option<Rect> {
        if !self.is_floating(window) {
            return None;
        }
        let &ws = self.window_workspace.get(&window)?;
        let fx = FloatEffects::for_window(self.descriptors.get(&window)?, &self.settings.rules);
        let rect = fx.place(self.workspace_work_area(ws), current)?;
        self.record_float_rect(window, rect);
        Some(rect)
    }

    /// Removes a closed/minimized/hidden window from whichever workspace owns it.
    pub fn unmanage_window(&mut self, window: WindowId) -> bool {
        self.ignored.remove(&window);
        self.last_rects.remove(&window);
        self.descriptors.remove(&window);
        self.saved_float_rects.remove(&window);
        self.pinned.remove(&window);
        if let Some(special_name) = self.window_special.remove(&window) {
            if let Some(list) = self.special_workspaces.get_mut(&special_name) {
                list.retain(|&id| id != window);
                if list.is_empty() {
                    self.special_workspaces.remove(&special_name);
                    if self.active_special.as_deref() == Some(special_name.as_str()) {
                        self.active_special = None;
                    }
                }
            }
            return true;
        }
        let Some(ws_id) = self.window_workspace.remove(&window) else {
            return false;
        };
        self.locked_groups.remove(&window);
        self.workspace_mut(ws_id).detach(window);
        true
    }

    /// Records OS focus change onto a managed window. `true` when the layout or
    /// the workspaces shown must be applied again.
    pub fn set_focused(&mut self, window: WindowId) -> bool {
        if let Some(special) = self.window_special.get(&window) {
            let changed = self.active_special.as_deref() != Some(special.as_str());
            self.active_special = Some(special.clone());
            return changed;
        }
        let Some(&ws_id) = self.window_workspace.get(&window) else {
            return false;
        };
        let mut changed = ws_id != self.active_workspace;
        self.visit(ws_id);
        if let Some(&mon) = self.workspace_monitor.get(&ws_id) {
            self.focused_monitor = mon;
            changed |= self.monitor_active_ws.insert(mon, ws_id) != Some(ws_id);
        }
        changed |= self.end_maximized_for(ws_id, window);
        let ws = self.workspace_mut(ws_id);
        changed |= ws.focused != Some(window);
        ws.raise_tab(window);
        ws.focused = Some(window);
        changed
    }

    /// The other monitor a workspace belongs to: one it is shown on, or one it
    /// still has windows on. As in Hyprland, such a workspace stays there.
    fn belongs_elsewhere(&self, ws: u8) -> Option<MonitorId> {
        let focused = self.focused_monitor;
        if let Some((&mon, _)) = self
            .monitor_active_ws
            .iter()
            .find(|&(&mon, &shown)| mon != focused && shown == ws)
        {
            return Some(mon);
        }
        self.workspace_monitor.get(&ws).copied().filter(|&mon| {
            mon != focused
                && self.monitors.iter().any(|m| m.id == mon)
                && self.workspace(ws).window_count() > 0
        })
    }

    /// Switches to workspace `target` (1..=MAX_WORKSPACES). One that belongs to
    /// another monitor (shown there, or holding windows there) is shown on that
    /// monitor, which gets focus; any other opens on the focused monitor.
    pub fn switch_workspace(&mut self, target: u8) -> bool {
        if !(1..=MAX_WORKSPACES).contains(&target) {
            return false;
        }
        // Dismiss any revealed scratchpad when switching regular workspaces.
        let closed_special = self.active_special.take().is_some();
        if target == self.active_workspace {
            return closed_special;
        }
        if let Some(owner) = self.belongs_elsewhere(target) {
            self.focused_monitor = owner;
            self.monitor_active_ws.insert(owner, target);
            self.visit(target);
        } else {
            self.workspace_monitor.insert(target, self.focused_monitor);
            self.monitor_active_ws.insert(self.focused_monitor, target);
            self.visit(target);
        }
        self.carry_pinned();
        true
    }

    fn visit(&mut self, workspace: u8) {
        let left = std::mem::replace(&mut self.active_workspace, workspace);
        if left != workspace {
            self.workspace_history
                .retain(|&ws| ws != workspace && ws != left);
            self.workspace_history.insert(0, left);
        }
    }

    /// The workspace `place` stands for now.
    pub fn workspace_at(&self, place: WorkspacePlace) -> Option<u8> {
        let after = match place {
            WorkspacePlace::Previous => return self.workspace_history.first().copied(),
            WorkspacePlace::Empty => 0,
            WorkspacePlace::NextEmpty => self.active_workspace,
        };
        (after + 1..=MAX_WORKSPACES).find(|&ws| self.workspace(ws).window_count() == 0)
    }

    /// Where asking for workspace `target` leads: back, if it is already shown
    /// and the settings ask for that. With a scratchpad open, it closes that.
    pub fn back_and_forth(&self, target: u8) -> u8 {
        if self.settings.workspace_back_and_forth
            && target == self.active_workspace
            && self.active_special.is_none()
        {
            self.workspace_at(WorkspacePlace::Previous)
                .unwrap_or(target)
        } else {
            target
        }
    }

    /// Pinned windows follow the shown workspace, as in Hyprland, so they stay
    /// on screen and can be focused, moved and unpinned there.
    fn carry_pinned(&mut self) {
        let target = self.active_workspace;
        let pinned: Vec<WindowId> = self.pinned.iter().copied().collect();
        for win in pinned {
            let Some(&from) = self.window_workspace.get(&win) else {
                continue;
            };
            if from == target || !self.workspace(from).is_floating(win) {
                continue;
            }
            let src = self.workspace_mut(from);
            src.floating.retain(|&id| id != win);
            if src.focused == Some(win) {
                src.focused = src.first_window();
            }
            self.workspace_mut(target).floating.push(win);
            self.window_workspace.insert(win, target);
        }
    }

    /// Toggles a Hyprland special scratchpad workspace (`special:<name>`).
    pub fn toggle_special_workspace(&mut self, raw_name: &str) -> bool {
        let name = normalize_special_name(raw_name);
        if self.active_special.as_deref() == Some(name.as_str()) {
            self.active_special = None;
            return true;
        }
        self.active_special = Some(name);
        true
    }

    /// Moves `window` (or currently focused window) into special workspace `raw_name`,
    /// or returns it to the active regular workspace if it is already in that scratchpad.
    pub fn move_to_special_workspace(&mut self, window: Option<WindowId>, raw_name: &str) -> bool {
        let Some(win) = window.or_else(|| self.focused_window()) else {
            return false;
        };
        let name = normalize_special_name(raw_name);
        if self.window_special.get(&win).map(String::as_str) == Some(name.as_str()) {
            // Pull back from scratchpad into the active regular workspace.
            self.window_special.remove(&win);
            if let Some(list) = self.special_workspaces.get_mut(&name) {
                list.retain(|&id| id != win);
                if list.is_empty() {
                    self.special_workspaces.remove(&name);
                }
            }
            let target_ws = self.active_workspace;
            let work_area = self.workspace_work_area(target_ws);
            let default_ratio = self.settings.default_split_ratio;
            let (gaps_in, _) = self.workspace_gaps(target_ws);
            let ws = self.workspace_mut(target_ws);
            match &mut ws.tree {
                Some(tree) => {
                    let anchor = ws.focused.filter(|f| tree.contains(*f));
                    tree.insert_dwindle(anchor, win, work_area, default_ratio, gaps_in);
                }
                None => ws.tree = Some(BspNode::Leaf(win)),
            }
            ws.focused = Some(win);
            self.window_workspace.insert(win, target_ws);
            return true;
        }

        // Remove from any previous regular or special workspace.
        if let Some(prev_ws) = self.window_workspace.remove(&win) {
            self.workspace_mut(prev_ws).detach(win);
        } else if let Some(prev_sp) = self.window_special.remove(&win) {
            if let Some(list) = self.special_workspaces.get_mut(&prev_sp) {
                list.retain(|&id| id != win);
                if list.is_empty() {
                    self.special_workspaces.remove(&prev_sp);
                }
            }
        } else {
            return false;
        }

        self.special_workspaces
            .entry(name.clone())
            .or_default()
            .push(win);
        self.window_special.insert(win, name);
        true
    }

    /// The physical monitor next to the focused one in `dir`.
    fn neighbour_monitor(&self, dir: Direction) -> Option<MonitorId> {
        let origin = self.monitor_work_area(self.focused_monitor);
        self.monitors
            .iter()
            .filter(|m| m.id != self.focused_monitor)
            .filter_map(|m| directional_score(origin, m.work_area, dir).map(|s| (m.id, s)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(id, _)| id)
    }

    /// Focuses the neighboring physical monitor in `dir`.
    pub fn focus_monitor(&mut self, dir: Direction) -> Option<WindowId> {
        let next_mon = self.neighbour_monitor(dir)?;
        self.focus_monitor_id(next_mon);
        self.focused_window()
    }

    /// Focuses monitor `id`, so workspace commands act on it, as clicking a
    /// bar on that monitor does in Hyprland. Returns whether focus moved.
    pub fn focus_monitor_id(&mut self, id: MonitorId) -> bool {
        if self.focused_monitor == id || !self.monitors.iter().any(|m| m.id == id) {
            return false;
        }
        self.focused_monitor = id;
        if let Some(&ws) = self.monitor_active_ws.get(&id) {
            self.visit(ws);
        }
        true
    }

    /// Focuses `window`, first showing its workspace if no monitor shows it
    /// (Hyprland's `focuswindow`). False for a window it doesn't manage.
    pub fn focus_window(&mut self, window: WindowId) -> bool {
        let Some(&ws) = self.window_workspace.get(&window) else {
            return false;
        };
        if !self.monitor_active_ws.values().any(|&shown| shown == ws) {
            self.switch_workspace(ws);
        }
        self.set_focused(window);
        true
    }

    /// Moves the focused window to the workspace shown on the monitor next to
    /// it in `dir`, and follows it (Hyprland's `movewindow mon:<dir>`).
    pub fn move_window_to_monitor(&mut self, dir: Direction) -> bool {
        let Some(&target) = self
            .neighbour_monitor(dir)
            .and_then(|mon| self.monitor_active_ws.get(&mon))
        else {
            return false;
        };
        self.move_to_workspace(None, target, true)
    }

    /// Moves the focused monitor's workspace, windows and all, to the monitor
    /// next to it in `dir` (Hyprland's `movecurrentworkspacetomonitor`). The
    /// monitor left behind shows the lowest-numbered workspace not shown
    /// anywhere, preferring an empty one.
    pub fn move_workspace_to_monitor(&mut self, dir: Direction) -> bool {
        let Some(to) = self.neighbour_monitor(dir) else {
            return false;
        };
        let (from, moved) = (self.focused_monitor, self.active_workspace);
        let shown: HashSet<u8> = self.monitor_active_ws.values().copied().collect();
        let free = |empty: bool| {
            (1..=MAX_WORKSPACES).find(|&id| {
                !shown.contains(&id) && (!empty || self.workspace(id).window_count() == 0)
            })
        };
        let Some(fill) = free(true).or_else(|| free(false)) else {
            return false;
        };
        self.active_special = None;
        self.monitor_active_ws.insert(from, fill);
        self.workspace_monitor.insert(fill, from);
        self.monitor_active_ws.insert(to, moved);
        self.workspace_monitor.insert(moved, to);
        self.focused_monitor = to;
        self.visit(moved);
        true
    }

    /// Drops a dragged window at screen point (`px`, `py`), as Hyprland's
    /// drag does. Onto another monitor, it moves to the workspace shown there
    /// (split next to the tiled window under the point, or floating where it
    /// was let go) and focus follows. On its own monitor, a tiled window swaps
    /// with the one under the point. Returns whether the layout changed.
    pub fn drop_window_at(&mut self, window: WindowId, px: i32, py: i32) -> bool {
        let Some(&from) = self.window_workspace.get(&window) else {
            return false;
        };
        let contains = |r: Rect| px >= r.left && px < r.right && py >= r.top && py < r.bottom;
        let target = self
            .monitors
            .iter()
            .find(|m| contains(m.work_area))
            .and_then(|m| self.monitor_active_ws.get(&m.id).copied());
        match target {
            Some(ws) if ws != from => {
                let anchor = self.last_rects.iter().find_map(|(&other, &rect)| {
                    (other != window
                        && self.window_workspace.get(&other) == Some(&ws)
                        && !self.workspace(ws).is_floating(other)
                        && contains(rect))
                    .then_some(other)
                });
                if anchor.is_some() {
                    self.workspace_mut(ws).focused = anchor;
                }
                self.move_to_workspace(Some(window), ws, true)
            }
            _ => self.swap_window_to_point(window, px, py),
        }
    }

    /// Swaps a dragged tiled window with whichever tiled window contains `(px, py)`.
    pub fn swap_window_to_point(&mut self, window: WindowId, px: i32, py: i32) -> bool {
        let Some(&ws_id) = self.window_workspace.get(&window) else {
            return false;
        };
        if self.workspace(ws_id).is_floating(window) {
            return false;
        }
        let target = self
            .last_rects
            .iter()
            .find(|&(&other, rect)| {
                other != window
                    && self.window_workspace.get(&other) == Some(&ws_id)
                    && px >= rect.left
                    && px < rect.right
                    && py >= rect.top
                    && py < rect.bottom
            })
            .map(|(&other, _)| other);
        let Some(target) = target else {
            return false;
        };
        let ws = self.workspace_mut(ws_id);
        if let Some(tree) = ws.tree.as_mut() {
            tree.swap(window, target);
            ws.focused = Some(window);
            true
        } else {
            false
        }
    }

    /// Steps active workspace relatively by `delta` (wrapping within `1..=shown`),
    /// used by mouse-wheel workspace scrolling on the Caelestia vertical bar.
    pub fn switch_workspace_relative(&mut self, delta: i8) -> bool {
        let count = self.settings.workspace_count.clamp(1, WORKSPACE_GROUP) as i16;
        if delta == 0 {
            return false;
        }
        if delta.unsigned_abs() >= WORKSPACE_GROUP {
            return self.switch_workspace(self.jumped_workspace(delta));
        }
        if count <= 1 {
            return false;
        }
        let offset = group_offset(self.active_workspace);
        // Steps over workspaces that belong to another monitor, so the wheel
        // and previous/next keys stay on this one.
        let mut index = i16::from(self.active_workspace - offset - 1).clamp(0, count - 1);
        for _ in 0..count {
            index = (index + i16::from(delta)).rem_euclid(count);
            let next = offset + (index + 1) as u8;
            if self.belongs_elsewhere(next).is_none() {
                return self.switch_workspace(next);
            }
        }
        false
    }

    /// The workspace `delta` away, stopping at the first and the last one. For
    /// jumps between groups (`workspace, +10`), which don't wrap.
    fn jumped_workspace(&self, delta: i8) -> u8 {
        (i16::from(self.active_workspace) + i16::from(delta)).clamp(1, i16::from(MAX_WORKSPACES))
            as u8
    }

    /// Caelestia's `wsaction`: workspace `n` of the current group, or with
    /// `group` the current position within group `n`.
    pub fn grouped_workspace(&self, n: u8, group: bool) -> u8 {
        let n = n.clamp(1, WORKSPACE_GROUP);
        let offset = group_offset(self.active_workspace);
        if group {
            (n - 1) * WORKSPACE_GROUP + (self.active_workspace - offset)
        } else {
            offset + n
        }
    }

    /// Moves the focused window to workspace `(active + delta)`, wrapping within the
    /// shown workspaces of the group; ten or more jumps to another group.
    pub fn move_to_workspace_relative(&mut self, delta: i8, follow: bool) -> bool {
        if delta == 0 {
            // `e+0`, the current workspace: brings a scratchpad window back.
            let Some(win) = self.focused_window() else {
                return false;
            };
            let Some(special) = self.window_special.get(&win).cloned() else {
                return false;
            };
            return self.move_to_special_workspace(Some(win), &special);
        }
        let count = self.settings.workspace_count.clamp(1, WORKSPACE_GROUP) as i16;
        if delta.unsigned_abs() >= WORKSPACE_GROUP {
            return self.move_to_workspace(None, self.jumped_workspace(delta), follow);
        }
        if count <= 1 {
            return false;
        }
        let offset = group_offset(self.active_workspace);
        let cur = i16::from(self.active_workspace - offset - 1).clamp(0, count - 1);
        let next = offset + ((cur + i16::from(delta)).rem_euclid(count) + 1) as u8;
        self.move_to_workspace(None, next, follow)
    }

    /// Cycles focus across visible windows on the active workspace (`cyclenext` / `cyclenext prev`).
    pub fn cycle_window(&mut self, delta: i8) -> Option<WindowId> {
        let ws = self.workspace_mut(self.active_workspace);
        let mut wins = Vec::new();
        ws.visible_windows(&mut wins);
        if wins.len() <= 1 || delta == 0 {
            return ws.focused;
        }
        let cur = ws
            .focused
            .and_then(|f| wins.iter().position(|&w| w == f))
            .unwrap_or(0) as isize;
        let next = wins[(cur + isize::from(delta)).rem_euclid(wins.len() as isize) as usize];
        ws.focused = Some(next);
        Some(next)
    }

    /// Hyprland `togglegroup`: stacks the adjacent tiled window into a tabbed group with the
    /// focused window, or explodes an existing group back into separate BSP tiles.
    pub fn toggle_group(&mut self) -> bool {
        let Some(focused) = self.focused_window() else {
            return false;
        };
        let Some(&ws_id) = self.window_workspace.get(&focused) else {
            return false;
        };
        let work_area = self.workspace_work_area(ws_id);
        let ratio = self.settings.default_split_ratio;
        let (gaps_in, _) = self.workspace_gaps(ws_id);
        let locked = self.locked_groups.clone();
        self.locked_groups.remove(&focused);
        let ws = self.workspace_mut(ws_id);
        if ws.is_floating(focused) {
            return false;
        }

        // Already a group leader -> ungroup all stacked tabs back into BSP tiles.
        if let Some(tabs) = ws.groups.remove(&focused) {
            for tab in tabs {
                if let Some(tree) = ws.tree.as_mut() {
                    tree.insert_dwindle(Some(focused), tab, work_area, ratio, gaps_in);
                } else {
                    ws.tree = Some(BspNode::Leaf(tab));
                }
            }
            return true;
        }

        // Merge the next tiled window in the workspace into a tabbed group under `focused`.
        let mut leaves = Vec::new();
        if let Some(tree) = &ws.tree {
            tree.collect_leaves(&mut leaves);
        }
        if leaves.len() < 2 {
            return false;
        }
        let pos = leaves.iter().position(|&w| w == focused).unwrap_or(0);
        let partner = leaves[(pos + 1) % leaves.len()];
        if partner == focused || (ws.groups.contains_key(&partner) && locked.contains(&partner)) {
            return false;
        }
        // Absorb any tabs that were already stacked under `partner`.
        let mut partner_tabs = ws.groups.remove(&partner).unwrap_or_default();
        if let Some(tree) = ws.tree.take() {
            let (remaining, _) = tree.remove(partner);
            ws.tree = remaining;
        }
        let entry = ws.groups.entry(focused).or_default();
        entry.push(partner);
        entry.append(&mut partner_tabs);
        ws.focused = Some(focused);
        true
    }

    pub fn is_group(&self, window: WindowId) -> bool {
        self.window_workspace
            .get(&window)
            .is_some_and(|&ws| self.workspace(ws).groups.contains_key(&window))
    }

    pub fn is_group_locked(&self, window: WindowId) -> bool {
        self.is_group(window) && self.locked_groups.contains(&window)
    }

    /// The tab that takes over when `window` closes, if it is a shown tab.
    pub fn next_tab(&self, window: WindowId) -> Option<WindowId> {
        let ws = self.workspace(*self.window_workspace.get(&window)?);
        ws.groups.get(&window)?.first().copied()
    }

    /// Hyprland `lockactivegroup`: a locked group takes no new windows.
    /// `None` toggles.
    pub fn lock_group(&mut self, lock: Option<bool>) -> bool {
        let Some(focused) = self.focused_window().filter(|&f| self.is_group(f)) else {
            return false;
        };
        let lock = lock.unwrap_or(!self.is_group_locked(focused));
        let ws = self.workspace(self.window_workspace[&focused]);
        let members: Vec<WindowId> = ws.groups[&focused]
            .iter()
            .copied()
            .chain([focused])
            .collect();
        for window in members {
            // Every tab is marked, since any of them can become the shown one.
            if lock {
                self.locked_groups.insert(window);
            } else {
                self.locked_groups.remove(&window);
            }
        }
        true
    }

    /// Hyprland `moveintogroup`: the focused tile becomes the shown tab of the
    /// group in `dir`, unless either group is locked.
    pub fn move_into_group(&mut self, dir: Direction) -> bool {
        let (Some(focused), Some(leader)) = (self.focused_window(), self.find_neighbor(dir)) else {
            return false;
        };
        if !self.is_group(leader) || self.is_group_locked(leader) || self.is_group_locked(focused) {
            return false;
        }
        let ws = self.workspace_mut(self.active_workspace);
        if ws.is_floating(focused) {
            return false;
        }
        ws.detach(focused);
        ws.groups.entry(leader).or_default().insert(0, focused);
        ws.raise_tab(focused);
        ws.focused = Some(focused);
        true
    }

    /// Hyprland `moveoutofgroup`: pops the focused tab out of its group into its own BSP tile.
    pub fn ungroup_focused(&mut self) -> bool {
        let Some(focused) = self.focused_window() else {
            return false;
        };
        let Some(&ws_id) = self.window_workspace.get(&focused) else {
            return false;
        };
        let work_area = self.workspace_work_area(ws_id);
        let ratio = self.settings.default_split_ratio;
        let (gaps_in, _) = self.workspace_gaps(ws_id);
        let ws = self.workspace_mut(ws_id);
        let Some(mut hidden) = ws.groups.remove(&focused) else {
            return false;
        };
        if hidden.is_empty() {
            return false;
        }
        let promoted = hidden.remove(0);
        if let Some(tree) = ws.tree.as_mut() {
            let _ = tree.replace_leaf(focused, promoted);
            if !hidden.is_empty() {
                ws.groups.insert(promoted, hidden);
            }
            tree.insert_dwindle(Some(promoted), focused, work_area, ratio, gaps_in);
            ws.focused = Some(focused);
            true
        } else {
            false
        }
    }

    /// Hyprland `changegroupactive` (`+1` forward, `-1` backward): switches active tab in place.
    pub fn cycle_group(&mut self, delta: i8) -> Option<WindowId> {
        if delta == 0 {
            return None;
        }
        let focused = self.focused_window()?;
        let &ws_id = self.window_workspace.get(&focused)?;
        let ws = self.workspace_mut(ws_id);
        let hidden = ws.groups.remove(&focused)?;
        if hidden.is_empty() {
            return None;
        }
        let mut ring = Vec::with_capacity(1 + hidden.len());
        ring.push(focused);
        ring.extend(hidden);
        let len = ring.len();
        let shift = (isize::from(delta)).rem_euclid(len as isize) as usize;
        ring.rotate_left(shift);
        let new_leader = ring.remove(0);
        if let Some(tree) = ws.tree.as_mut() {
            let _ = tree.replace_leaf(focused, new_leader);
        }
        ws.groups.insert(new_leader, ring);
        ws.focused = Some(new_leader);
        Some(new_leader)
    }

    /// Moves the currently focused window (or `explicit`) to `target` workspace.
    pub fn move_to_workspace(
        &mut self,
        window: Option<WindowId>,
        target: u8,
        follow: bool,
    ) -> bool {
        if !(1..=MAX_WORKSPACES).contains(&target) {
            return false;
        }
        let Some(win) = window.or_else(|| self.focused_window()) else {
            return false;
        };
        let Some(&from_ws) = self.window_workspace.get(&win) else {
            return false;
        };
        if from_ws == target {
            return false;
        }
        let was_floating = self.workspace(from_ws).is_floating(win);
        // A group moves as one, as in Hyprland.
        let src = self.workspace_mut(from_ws);
        let tabs = src.groups.remove(&win).unwrap_or_default();
        src.detach(win);
        // Insert into destination workspace, split to suit its monitor.
        let work_area = self.workspace_work_area(target);
        let default_ratio = self.settings.default_split_ratio;
        let (gaps_in, _) = self.workspace_gaps(target);
        {
            let dst = self.workspace_mut(target);
            if was_floating {
                dst.floating.push(win);
            } else {
                match &mut dst.tree {
                    Some(tree) => {
                        let anchor = dst.focused.filter(|f| tree.contains(*f));
                        tree.insert_dwindle(anchor, win, work_area, default_ratio, gaps_in);
                    }
                    None => dst.tree = Some(BspNode::Leaf(win)),
                }
            }
            dst.focused = Some(win);
            if !tabs.is_empty() {
                dst.groups.insert(win, tabs.clone());
            }
        }
        for moved in tabs.into_iter().chain([win]) {
            self.window_workspace.insert(moved, target);
        }
        if follow {
            self.switch_workspace(target);
        }
        true
    }

    /// Pins or unpins the focused floating window, which then shows on every
    /// workspace. Tiled windows can't be pinned, as in Hyprland.
    pub fn toggle_pin(&mut self, window: Option<WindowId>) -> bool {
        let Some(win) = window.or_else(|| self.focused_window()) else {
            return false;
        };
        if !self.window_workspace.contains_key(&win) || !self.is_floating(win) {
            return false;
        }
        if !self.pinned.remove(&win) {
            self.pinned.insert(win);
        }
        true
    }

    /// Centres the focused floating window on its workspace, keeping its size
    /// (`current`, else its remembered floating rect). Returns the new rect.
    pub fn center_floating(
        &mut self,
        window: Option<WindowId>,
        current: Option<Rect>,
    ) -> Option<(WindowId, Rect)> {
        let win = window.or_else(|| self.focused_window())?;
        let &ws_id = self.window_workspace.get(&win)?;
        if !self.is_floating(win) {
            return None;
        }
        let size = current.unwrap_or_else(|| self.float_rect_for(win));
        let area = self.workspace_work_area(ws_id);
        let left = area.left + (area.width() - size.width()) / 2;
        let top = area.top + (area.height() - size.height()) / 2;
        let rect = Rect::new(left, top, left + size.width(), top + size.height());
        self.record_float_rect(win, rect);
        Some((win, rect))
    }

    /// Hyprland's `resizeactive exact W% H%`: gives the focused floating window
    /// this share of its monitor, keeping its top-left corner.
    pub fn resize_floating(
        &mut self,
        current: Option<Rect>,
        (w_pct, h_pct): (u8, u8),
    ) -> Option<(WindowId, Rect)> {
        let win = self.focused_window()?;
        let &ws_id = self.window_workspace.get(&win)?;
        if !self.is_floating(win) {
            return None;
        }
        let at = current.unwrap_or_else(|| self.float_rect_for(win));
        let area = self.workspace_work_area(ws_id);
        let rect = Rect::new(
            at.left,
            at.top,
            at.left + area.width() * i32::from(w_pct) / 100,
            at.top + area.height() * i32::from(h_pct) / 100,
        );
        self.record_float_rect(win, rect);
        Some((win, rect))
    }

    /// Caelestia's `resizer pip`: shrinks the focused floating window to a
    /// quarter of the screen's height, keeping its shape, and puts it in the
    /// bottom right corner.
    pub fn shrink_to_corner(&mut self, current: Option<Rect>) -> Option<(WindowId, Rect)> {
        let win = self.focused_window()?;
        let &ws_id = self.window_workspace.get(&win)?;
        if !self.is_floating(win) {
            return None;
        }
        let from = current.unwrap_or_else(|| self.float_rect_for(win));
        let area = self.workspace_work_area(ws_id);
        let height = area.height() / 4;
        let width = height * from.width() / from.height().max(1);
        let gap = area.width().min(area.height()) * 3 / 100;
        let (right, bottom) = (area.right - gap, area.bottom - gap);
        let rect = Rect::new(right - width, bottom - height, right, bottom);
        self.record_float_rect(win, rect);
        Some((win, rect))
    }

    /// Toggles the focused window between tiled and floating on its workspace.
    pub fn toggle_float(&mut self, window: Option<WindowId>) -> bool {
        let Some(win) = window.or_else(|| self.focused_window()) else {
            return false;
        };
        let Some(&ws_id) = self.window_workspace.get(&win) else {
            return false;
        };
        let work_area = self.primary_work_area();
        let default_ratio = self.settings.default_split_ratio;
        let (gaps_in, _) = self.workspace_gaps(ws_id);
        let ws = self.workspace_mut(ws_id);
        if ws.is_floating(win) {
            ws.floating.retain(|&id| id != win);
            match &mut ws.tree {
                Some(tree) => {
                    let anchor = ws.focused.filter(|f| *f != win && tree.contains(*f));
                    tree.insert_dwindle(anchor, win, work_area, default_ratio, gaps_in);
                }
                None => ws.tree = Some(BspNode::Leaf(win)),
            }
        } else {
            ws.detach(win);
            ws.floating.push(win);
        }
        ws.focused = Some(win);
        true
    }

    /// Sets or toggles the active workspace's layout mode.
    pub fn set_layout(&mut self, mode: LayoutMode) -> bool {
        let ws = self.workspace_mut(self.active_workspace);
        if ws.layout != mode {
            ws.layout = mode;
            ws.maximized = false;
            true
        } else {
            false
        }
    }

    pub fn toggle_monocle(&mut self) -> bool {
        let default_layout = self.settings.default_layout;
        let ws = self.workspace_mut(self.active_workspace);
        ws.layout = if ws.layout == LayoutMode::Monocle {
            default_layout
        } else {
            LayoutMode::Monocle
        };
        ws.maximized = ws.layout == LayoutMode::Monocle;
        true
    }

    /// Ends the maximized state of workspace `ws_id` if `window`, about to get
    /// the focus there, is another tile. Tabs of one group share the state.
    fn end_maximized_for(&mut self, ws_id: u8, window: WindowId) -> bool {
        if !self.settings.focus_ends_maximized {
            return false;
        }
        let default_layout = self.settings.default_layout;
        let ws = self.workspace_mut(ws_id);
        let same = ws.focused.is_none_or(|f| {
            f == window || ws.groups.get(&f).is_some_and(|tabs| tabs.contains(&window))
        });
        if !ws.maximized || same || ws.floating.contains(&window) {
            return false;
        }
        ws.layout = default_layout;
        ws.maximized = false;
        true
    }

    pub fn cycle_layout(&mut self) -> LayoutMode {
        let ws = self.workspace_mut(self.active_workspace);
        ws.layout = ws.layout.cycle();
        ws.maximized = false;
        ws.layout
    }

    /// Whether workspace `ws_id` has the master layout, also under a maximized window.
    fn uses_master(&self, ws_id: u8) -> bool {
        let ws = self.workspace(ws_id);
        ws.layout == LayoutMode::Master
            || (ws.maximized && self.settings.default_layout == LayoutMode::Master)
    }

    /// Runs a `layoutmsg` of the master layout. Returns the window to focus,
    /// or `None` if there was nothing to do.
    pub fn master_command(&mut self, command: MasterCommand) -> Option<WindowId> {
        let ws_id = self.active_workspace;
        if self.workspace(ws_id).layout != LayoutMode::Master {
            return None;
        }
        let ws = self.workspace_mut(ws_id);
        let focused = ws.focused?;
        let tree = ws.tree.as_mut()?;
        let mut tiles = Vec::new();
        tree.collect_leaves(&mut tiles);
        let at = tiles.iter().position(|&w| w == focused)?;
        if tiles.len() < 2 {
            return None;
        }
        let masters = ws.masters.clamp(1, tiles.len() - 1);
        let mut target = focused;
        match command {
            MasterCommand::Swap { ignore_master } => match at {
                0 if ignore_master => return None,
                0 => tree.swap(focused, tiles[masters]),
                _ => tree.swap(focused, tiles[0]),
            },
            MasterCommand::Focus => target = if at == 0 { tiles[masters] } else { tiles[0] },
            MasterCommand::SwapNext(delta) => {
                let to = (at as isize + isize::from(delta)).rem_euclid(tiles.len() as isize);
                tree.swap(focused, tiles[to as usize]);
            }
            // One window always stays in the stack.
            MasterCommand::Add => {
                if masters + 2 > tiles.len() {
                    return None;
                }
                if at > masters {
                    tree.swap(focused, tiles[masters]);
                }
                ws.masters = masters + 1;
            }
            MasterCommand::Remove => {
                if masters < 2 {
                    return None;
                }
                if at < masters {
                    tree.swap(focused, tiles[masters - 1]);
                }
                ws.masters = masters - 1;
            }
        }
        ws.focused = Some(target);
        Some(target)
    }

    /// Toggles the split orientation (horizontal <-> vertical) of the focused container.
    pub fn toggle_split(&mut self) -> bool {
        let ws_id = self.active_workspace;
        let Some(focused) = self.workspace(ws_id).focused else {
            return false;
        };
        let ws = self.workspace_mut(ws_id);
        ws.tree
            .as_mut()
            .is_some_and(|tree| tree.toggle_parent_split(focused))
    }

    /// Resizes the focused split (or master ratio in Master-Stack mode).
    pub fn resize_focused(&mut self, delta: f32) -> bool {
        let ws_id = self.active_workspace;
        let ws = self.workspace_mut(ws_id);
        match ws.layout {
            LayoutMode::Master => {
                let next = (ws.master_ratio + delta).clamp(0.2, 0.8);
                if (next - ws.master_ratio).abs() > 0.001 {
                    ws.master_ratio = next;
                    true
                } else {
                    false
                }
            }
            LayoutMode::Dwindle => {
                let Some(focused) = ws.focused else {
                    return false;
                };
                ws.tree
                    .as_mut()
                    .is_some_and(|tree| tree.resize_parent(focused, delta))
            }
            LayoutMode::Monocle => false,
        }
    }

    /// Resizes a tiled window whose `corner` was dragged by `(dx, dy)`.
    pub fn resize_tile(&mut self, window: WindowId, by: (i32, i32), corner: Corner) -> bool {
        let Some(&ws_id) = self.window_workspace.get(&window) else {
            return false;
        };
        let area = self.workspace_work_area(ws_id);
        let (gaps_in, gaps_out) = self.workspace_gaps(ws_id);
        let ws = self.workspace_mut(ws_id);
        match ws.layout {
            LayoutMode::Master => {
                let next = ws.master_ratio + by.0 as f32 / area.width().max(1) as f32;
                ws.master_ratio = next.clamp(0.2, 0.8);
                by.0 != 0
            }
            LayoutMode::Dwindle => ws.tree.as_mut().is_some_and(|tree| {
                let bounds = area.inset(gaps_out.max(0));
                tree.drag_corner(window, bounds, gaps_in.max(0), by, corner)
            }),
            LayoutMode::Monocle => false,
        }
    }

    /// Moves focus to the nearest tiled neighbor in `dir`.
    pub fn focus_direction(&mut self, dir: Direction) -> Option<WindowId> {
        let neighbor = self.find_neighbor(dir)?;
        let ws = self.workspace_mut(self.active_workspace);
        ws.focused = Some(neighbor);
        Some(neighbor)
    }

    /// Swaps the focused tiled window with its nearest neighbor in `dir`.
    pub fn swap_direction(&mut self, dir: Direction) -> bool {
        let Some(focused) = self.focused_window() else {
            return false;
        };
        let Some(neighbor) = self.find_neighbor(dir) else {
            return false;
        };
        let ws = self.workspace_mut(self.active_workspace);
        if let Some(tree) = ws.tree.as_mut() {
            tree.swap(focused, neighbor);
            true
        } else {
            false
        }
    }

    /// Recomputes layout placements and visibility across all connected monitors
    /// and any active special scratchpad workspace.
    pub fn compute_plan(&mut self) -> LayoutPlan {
        let no_gaps_when_only = self.settings.no_gaps_when_only;

        let mut active_ws_ids: HashSet<u8> = self.monitor_active_ws.values().copied().collect();
        active_ws_ids.insert(self.active_workspace);

        let mut visible = Vec::new();
        let mut cloaked = Vec::new();
        for ws in &self.workspaces {
            if active_ws_ids.contains(&ws.id) {
                ws.visible_windows(&mut visible);
                ws.hidden_group_windows(&mut cloaked);
            } else {
                ws.all_windows(&mut cloaked);
            }
        }

        let mut placements = Vec::new();
        let mut tabs = Vec::new();
        for &ws_id in &active_ws_ids {
            let area = self.workspace_work_area(ws_id);
            let (gaps_in, gaps_out) = self.workspace_gaps(ws_id);
            let ws = self.workspace(ws_id);
            let mut tiles = solve_workspace_layout(
                ws.layout,
                ws.tree.as_ref(),
                (ws.master_ratio, ws.masters),
                area,
                gaps_in,
                gaps_out,
                no_gaps_when_only,
            );
            self.reserve_tab_bars(ws, &mut tiles, &mut tabs);
            placements.extend(tiles);
        }

        // Special scratchpad workspaces: reveal active one in a centered overlay rect, cloak others.
        let mut special_focused: Option<WindowId> = None;
        for (name, wins) in &self.special_workspaces {
            if self.active_special.as_deref() == Some(name.as_str()) {
                visible.extend(wins.iter().copied());
                special_focused = wins.last().copied();
                if !wins.is_empty() {
                    let area = self.monitor_work_area(self.focused_monitor);
                    let (gaps_in, _) = self.monitor_gaps(self.focused_monitor);
                    let sw = ((area.width() as f32) * 0.80).round() as i32;
                    let sh = ((area.height() as f32) * 0.78).round() as i32;
                    let sl = area.left + (area.width() - sw) / 2;
                    let st = area.top + (area.height() - sh) / 2;
                    let scratch_rect = Rect::new(sl, st, sl + sw, st + sh);
                    let count = wins.len() as i32;
                    let col_w = ((scratch_rect.width() - gaps_in * (count - 1)) / count).max(160);
                    for (idx, &win) in wins.iter().enumerate() {
                        let x = scratch_rect.left + idx as i32 * (col_w + gaps_in);
                        let right = if idx as i32 == count - 1 {
                            scratch_rect.right
                        } else {
                            x + col_w
                        };
                        placements.push(WindowPlacement {
                            window: win,
                            rect: Rect::new(x, scratch_rect.top, right, scratch_rect.bottom),
                        });
                    }
                }
            } else {
                cloaked.extend(wins.iter().copied());
            }
        }

        let active = self.workspace(self.active_workspace);
        let focused = special_focused
            .or_else(|| active.focused.filter(|id| active.contains(*id)))
            .or_else(|| active.first_window());
        self.last_rects.clear();
        for placement in &placements {
            self.last_rects.insert(placement.window, placement.rect);
        }

        LayoutPlan {
            visible,
            cloaked,
            placements,
            focused,
            tabs,
        }
    }

    /// Makes room above each group's window for its tabs.
    fn reserve_tab_bars(
        &self,
        ws: &WorkspaceState,
        tiles: &mut [WindowPlacement],
        tabs: &mut Vec<TabBar>,
    ) {
        let monitor = self.workspace_monitor_id(ws.id);
        let reserved = self.scaled(monitor, self.settings.groupbar.reserved());
        // Maximized windows lie on top of each other: only the front one's bar shows.
        let front = ws
            .focused
            .filter(|f| ws.layout == LayoutMode::Monocle && tiles.iter().any(|t| t.window == *f));
        for tile in tiles {
            let Some(hidden) = ws.groups.get(&tile.window) else {
                continue;
            };
            // A tile this low keeps its height for the window.
            if reserved == 0 || tile.rect.height() < reserved * 3 {
                continue;
            }
            let strip = Rect::new(
                tile.rect.left,
                tile.rect.top,
                tile.rect.right,
                tile.rect.top + reserved,
            );
            tile.rect.top = strip.bottom;
            if front.is_some_and(|f| f != tile.window) {
                continue;
            }
            let mut windows = vec![tile.window];
            windows.extend(hidden);
            // Cycling only turns the ring, so starting at the same window
            // every time keeps each tab in its place.
            let first = (0..windows.len()).min_by_key(|&i| windows[i]).unwrap_or(0);
            windows.rotate_left(first);
            tabs.push(TabBar {
                rect: strip,
                windows,
                shown: tile.window,
                locked: self.locked_groups.contains(&tile.window),
            });
        }
    }

    /// Produces a lightweight snapshot for the Caelestia bar and CLI `status`.
    pub fn snapshot(&self) -> WmSnapshot {
        let active = self.workspace(self.active_workspace);
        let focused = self.focused_window();
        let min_count = self.settings.workspace_count.clamp(1, WORKSPACE_GROUP);
        // Each group in use, from its first workspace to the last one in use.
        let in_use = |ws: &WorkspaceState| {
            ws.window_count() > 0
                || ws.id == self.active_workspace
                || self.monitor_active_ws.values().any(|&id| id == ws.id)
        };
        let listed: Vec<&WorkspaceState> = self
            .workspaces
            .chunks(usize::from(WORKSPACE_GROUP))
            .filter_map(|group| {
                let last = group.iter().rposition(in_use)?;
                Some(&group[..usize::from(min_count).max(last + 1)])
            })
            .flatten()
            .collect();

        let workspaces = listed
            .into_iter()
            .map(|ws| WorkspaceInfo {
                id: ws.id,
                active: ws.id == self.active_workspace,
                occupied: ws.window_count() > 0,
                window_count: ws.window_count(),
                layout: ws.layout,
            })
            .collect();

        WmSnapshot {
            enabled: self.settings.enabled,
            active_workspace: self.active_workspace,
            active_layout: active.layout,
            focused_window: focused,
            focused_floating: focused.is_some_and(|w| self.is_floating(w)),
            workspaces,
            active_special_workspace: self.active_special.clone(),
            special_workspaces: self.special_workspaces.keys().cloned().collect(),
            monitor_count: self.monitors.len().max(1),
        }
    }

    /// Returns Hyprland-compatible client metadata for all managed windows (`--ctl clients`).
    pub fn clients(&self) -> Vec<ClientInfo> {
        let focused = self.focused_window();
        let mut out = Vec::new();
        for (&win, &ws_id) in &self.window_workspace {
            let rect = self
                .last_rects
                .get(&win)
                .or_else(|| self.saved_float_rects.get(&win))
                .copied()
                .unwrap_or_default();
            let desc = self.descriptors.get(&win);
            let mon = self
                .workspace_monitor
                .get(&ws_id)
                .copied()
                .unwrap_or(self.focused_monitor);
            out.push(ClientInfo {
                address: format!("0x{:x}", win.0 as usize),
                window: win,
                workspace_id: ws_id,
                special_workspace: None,
                monitor: mon,
                floating: self.workspace(ws_id).is_floating(win),
                focused: focused == Some(win),
                at: [rect.left, rect.top],
                size: [rect.width(), rect.height()],
                class: desc.map(|d| d.process_name.clone()).unwrap_or_default(),
                title: desc.map(|d| d.title.clone()).unwrap_or_default(),
            });
        }
        for (name, wins) in &self.special_workspaces {
            for &win in wins {
                let rect = self.last_rects.get(&win).copied().unwrap_or_default();
                let desc = self.descriptors.get(&win);
                out.push(ClientInfo {
                    address: format!("0x{:x}", win.0 as usize),
                    window: win,
                    workspace_id: 0,
                    special_workspace: Some(format!("special:{name}")),
                    monitor: self.focused_monitor,
                    floating: true,
                    focused: focused == Some(win),
                    at: [rect.left, rect.top],
                    size: [rect.width(), rect.height()],
                    class: desc.map(|d| d.process_name.clone()).unwrap_or_default(),
                    title: desc.map(|d| d.title.clone()).unwrap_or_default(),
                });
            }
        }
        out.sort_by_key(|c| (c.workspace_id, c.window.0));
        out
    }

    /// Returns Hyprland-compatible monitor snapshots (`--ctl monitors`).
    pub fn monitors_snapshot(&self) -> Vec<MonitorSnapshot> {
        self.monitors
            .iter()
            .map(|m| MonitorSnapshot {
                id: m.id,
                primary: m.primary,
                focused: m.id == self.focused_monitor,
                active_workspace: self.monitor_active_ws.get(&m.id).copied().unwrap_or(1),
                x: m.work_area.left,
                y: m.work_area.top,
                width: m.work_area.width(),
                height: m.work_area.height(),
            })
            .collect()
    }

    pub fn focused_window(&self) -> Option<WindowId> {
        if let Some(sp) = &self.active_special {
            if let Some(win) = self
                .special_workspaces
                .get(sp)
                .and_then(|v| v.last().copied())
            {
                return Some(win);
            }
        }
        let active = self.workspace(self.active_workspace);
        active
            .focused
            .filter(|id| active.contains(*id))
            .or_else(|| active.first_window())
    }

    fn find_neighbor(&mut self, dir: Direction) -> Option<WindowId> {
        let active = self.workspace(self.active_workspace);
        if active.layout == LayoutMode::Monocle {
            let mut leaves = Vec::new();
            if let Some(tree) = &active.tree {
                tree.collect_leaves(&mut leaves);
            }
            if leaves.len() <= 1 {
                return None;
            }
            let current = active
                .focused
                .and_then(|f| leaves.iter().position(|&id| id == f))
                .unwrap_or(0);
            let next = match dir {
                Direction::Right | Direction::Down => (current + 1) % leaves.len(),
                Direction::Left | Direction::Up => (current + leaves.len() - 1) % leaves.len(),
            };
            return Some(leaves[next]);
        }

        // Ensure cached geometry is fresh before spatial query.
        let placements = self.current_placements();
        let focused = self.focused_window()?;
        let origin = placements.iter().find(|p| p.window == focused)?.rect;

        placements
            .iter()
            .filter(|p| p.window != focused)
            .filter_map(|p| directional_score(origin, p.rect, dir).map(|score| (p.window, score)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(window, _)| window)
    }

    fn current_placements(&self) -> Vec<WindowPlacement> {
        let active = self.workspace(self.active_workspace);
        let (gaps_in, gaps_out) = self.workspace_gaps(self.active_workspace);
        solve_workspace_layout(
            active.layout,
            active.tree.as_ref(),
            (active.master_ratio, active.masters),
            self.workspace_work_area(self.active_workspace),
            gaps_in,
            gaps_out,
            self.settings.no_gaps_when_only,
        )
    }

    fn workspace(&self, id: u8) -> &WorkspaceState {
        &self.workspaces[(id.clamp(1, MAX_WORKSPACES) - 1) as usize]
    }

    fn workspace_mut(&mut self, id: u8) -> &mut WorkspaceState {
        &mut self.workspaces[(id.clamp(1, MAX_WORKSPACES) - 1) as usize]
    }
}

fn normalize_special_name(raw: &str) -> String {
    let stripped = raw
        .trim()
        .strip_prefix("special:")
        .unwrap_or(raw.trim())
        .trim()
        .to_ascii_lowercase();
    if stripped.is_empty() || stripped == "specialws" {
        "special".to_owned()
    } else {
        stripped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_wm() -> WindowManager {
        let settings = TilingSettings {
            enabled: true,
            gaps_in: 10,
            gaps_out: 20,
            default_layout: LayoutMode::Dwindle,
            default_split_ratio: 0.5,
            workspace_count: 5,
            ..Default::default()
        };
        let monitors = vec![MonitorWorkArea {
            id: MonitorId(1),
            work_area: Rect::new(0, 40, 1920, 1080),
            primary: true,
            scale: 1.0,
        }];
        WindowManager::new(settings, monitors)
    }

    #[test]
    fn workspaces_come_in_groups_of_ten() {
        let mut wm = test_wm();
        let listed = |wm: &WindowManager| -> Vec<u8> {
            wm.snapshot().workspaces.iter().map(|w| w.id).collect()
        };
        assert_eq!(listed(&wm), [1, 2, 3, 4, 5]);
        wm.manage_window(WindowId(1), &tileable("a.exe"));
        assert!(wm.switch_workspace(3));
        assert_eq!(wm.grouped_workspace(2, true), 13);
        assert!(wm.switch_workspace(13));
        assert_eq!(wm.grouped_workspace(5, false), 15);
        assert_eq!(listed(&wm), [1, 2, 3, 4, 5, 11, 12, 13, 14, 15]);

        // Small steps wrap within the group, tens go to another one.
        assert!(wm.switch_workspace_relative(3));
        assert_eq!(wm.snapshot().active_workspace, 11);
        assert!(wm.switch_workspace_relative(10));
        assert_eq!(wm.snapshot().active_workspace, 21);
        for want in [11, 1, 1] {
            wm.switch_workspace_relative(-10);
            assert_eq!(wm.snapshot().active_workspace, want);
        }
        assert!(wm.move_to_workspace_relative(10, true));
        assert_eq!(wm.snapshot().active_workspace, 11);
        assert_eq!(wm.focused_window(), Some(WindowId(1)));
    }

    #[test]
    fn gaps_follow_the_monitor_scale() {
        let mut wm = test_wm();
        wm.monitors[0].scale = 1.25;
        wm.manage_window(WindowId(1), &tileable("a.exe"));
        wm.manage_window(WindowId(2), &tileable("b.exe"));
        let plan = wm.compute_plan();
        let rect = |id| {
            plan.placements
                .iter()
                .find(|p| p.window == WindowId(id))
                .unwrap()
                .rect
        };
        assert_eq!((rect(1).left, rect(1).top), (25, 65));
        assert_eq!(rect(2).left - rect(1).right, 13);
    }

    fn tileable(name: &str) -> WindowDescriptor {
        WindowDescriptor {
            process_name: name.into(),
            class_name: "TestWindowClass".into(),
            title: name.into(),
            resizable: true,
            is_dialog: false,
            ..Default::default()
        }
    }

    #[test]
    fn dwindle_splits_horizontally_then_vertically_with_exact_gaps() {
        let mut wm = test_wm();
        let w1 = WindowId(1);
        let w2 = WindowId(2);
        let w3 = WindowId(3);

        assert!(wm.manage_window(w1, &tileable("alacritty.exe")));
        let plan1 = wm.compute_plan();
        assert_eq!(plan1.placements.len(), 1);
        assert_eq!(plan1.placements[0].rect, Rect::new(20, 60, 1900, 1060));

        assert!(wm.manage_window(w2, &tileable("code.exe")));
        let plan2 = wm.compute_plan();
        assert_eq!(plan2.placements.len(), 2);
        let r1 = plan2
            .placements
            .iter()
            .find(|p| p.window == w1)
            .unwrap()
            .rect;
        let r2 = plan2
            .placements
            .iter()
            .find(|p| p.window == w2)
            .unwrap()
            .rect;
        // Horizontal split with 10px gap between them.
        assert_eq!(r2.left - r1.right, 10);
        assert_eq!(r1.top, 60);
        assert_eq!(r2.bottom, 1060);

        // Focused is w2 (width ~935, height 1000 -> taller than wide -> splits vertically!).
        assert!(wm.manage_window(w3, &tileable("firefox.exe")));
        let plan3 = wm.compute_plan();
        assert_eq!(plan3.placements.len(), 3);
        let r2_after = plan3
            .placements
            .iter()
            .find(|p| p.window == w2)
            .unwrap()
            .rect;
        let r3_after = plan3
            .placements
            .iter()
            .find(|p| p.window == w3)
            .unwrap()
            .rect;
        assert_eq!(r3_after.top - r2_after.bottom, 10);
        assert_eq!(r2_after.left, r3_after.left);
    }

    #[test]
    fn directional_focus_and_swap_match_hyprland_geometry() {
        let mut wm = test_wm();
        let w1 = WindowId(1);
        let w2 = WindowId(2);
        let w3 = WindowId(3);
        wm.manage_window(w1, &tileable("a.exe"));
        wm.manage_window(w2, &tileable("b.exe"));
        wm.manage_window(w3, &tileable("c.exe"));
        wm.compute_plan();

        // Focused is w3 (bottom-right). Moving up focuses w2 (top-right).
        assert_eq!(wm.focus_direction(Direction::Up), Some(w2));
        // Moving left from w2 focuses w1 (left half).
        assert_eq!(wm.focus_direction(Direction::Left), Some(w1));
        // Swapping w1 right puts w1 into w2's spot and w2 into w1's spot.
        let before_w1 = wm
            .compute_plan()
            .placements
            .into_iter()
            .find(|p| p.window == w1)
            .unwrap()
            .rect;
        assert!(wm.swap_direction(Direction::Right));
        let after = wm.compute_plan();
        let after_w2 = after
            .placements
            .iter()
            .find(|p| p.window == w2)
            .unwrap()
            .rect;
        assert_eq!(before_w1, after_w2);
    }

    #[test]
    fn workspace_switching_cloaks_inactive_windows_and_preserves_focus() {
        let mut wm = test_wm();
        let w1 = WindowId(10);
        let w2 = WindowId(20);
        wm.manage_window(w1, &tileable("wt.exe"));
        assert!(wm.switch_workspace(2));
        wm.manage_window(w2, &tileable("code.exe"));

        let plan = wm.compute_plan();
        assert_eq!(plan.visible, vec![w2]);
        assert_eq!(plan.cloaked, vec![w1]);
        assert_eq!(plan.focused, Some(w2));

        // Move w2 to workspace 1 without following.
        assert!(wm.move_to_workspace(None, 1, false));
        let plan_ws2 = wm.compute_plan();
        assert!(plan_ws2.visible.is_empty());
        assert_eq!(plan_ws2.cloaked.len(), 2);

        assert!(wm.switch_workspace(1));
        let plan_ws1 = wm.compute_plan();
        assert_eq!(plan_ws1.visible.len(), 2);
        assert!(plan_ws1.cloaked.is_empty());
    }

    #[test]
    fn rules_ignore_shell_and_float_dialogs() {
        let mut wm = test_wm();
        let tray = WindowDescriptor {
            process_name: "explorer.exe".into(),
            class_name: "Shell_TrayWnd".into(),
            title: String::new(),
            resizable: false,
            is_dialog: false,
            ..Default::default()
        };
        assert!(!wm.manage_window(WindowId(1), &tray));
        assert!(wm.is_ignored(WindowId(1)));

        let dialog = WindowDescriptor {
            process_name: "app.exe".into(),
            class_name: "#32770".into(),
            title: "Preferences".into(),
            resizable: false,
            is_dialog: true,
            ..Default::default()
        };
        assert!(wm.manage_window(WindowId(2), &dialog));
        let snap = wm.snapshot();
        assert!(snap.focused_floating);
        assert!(wm.compute_plan().placements.is_empty());
    }

    #[test]
    fn master_commands_move_windows_between_the_sides() {
        let mut wm = test_wm();
        let mut settings = wm.settings().clone();
        settings.default_layout = LayoutMode::Master;
        wm.update_settings(settings.clone());
        wm.set_layout(LayoutMode::Master);
        let order = |wm: &mut WindowManager| -> Vec<isize> {
            wm.compute_plan()
                .placements
                .iter()
                .map(|p| p.window.0)
                .collect()
        };
        let left_side = |wm: &mut WindowManager| {
            let tiles = wm.compute_plan().placements;
            let left = tiles[0].rect.left;
            tiles.iter().filter(|p| p.rect.left == left).count()
        };
        for id in 1..=4 {
            wm.manage_window(WindowId(id), &tileable("a.exe"));
        }
        assert_eq!(order(&mut wm), [1, 2, 3, 4], "new windows go last");

        let four = Some(WindowId(4));
        assert_eq!(
            wm.master_command(MasterCommand::Swap {
                ignore_master: false
            }),
            four
        );
        assert_eq!(order(&mut wm), [4, 2, 3, 1]);
        assert_eq!(
            wm.master_command(MasterCommand::Swap {
                ignore_master: true
            }),
            None
        );
        assert_eq!(
            wm.master_command(MasterCommand::Remove),
            None,
            "one master stays"
        );
        assert_eq!(wm.master_command(MasterCommand::Focus), Some(WindowId(2)));
        assert_eq!(wm.master_command(MasterCommand::Focus), four);

        assert_eq!(wm.master_command(MasterCommand::Add), four);
        assert_eq!(wm.master_command(MasterCommand::Add), four);
        assert_eq!(
            wm.master_command(MasterCommand::Add),
            None,
            "one stays in the stack"
        );
        assert_eq!(left_side(&mut wm), 3);
        assert_eq!(wm.master_command(MasterCommand::Remove), four);
        assert_eq!(left_side(&mut wm), 2);
        assert_eq!(
            order(&mut wm),
            [3, 2, 4, 1],
            "the focused master went to the stack"
        );

        settings.new_is_master = true;
        wm.update_settings(settings.clone());
        wm.manage_window(WindowId(5), &tileable("a.exe"));
        assert_eq!(order(&mut wm), [5, 3, 2, 4, 1]);
        settings.new_is_master = false;
        settings.new_on_top = true;
        wm.update_settings(settings);
        wm.manage_window(WindowId(6), &tileable("a.exe"));
        assert_eq!(order(&mut wm), [5, 3, 6, 2, 4, 1]);
    }

    #[test]
    fn master_and_monocle_layouts_and_no_gaps_when_only() {
        let mut wm = test_wm();
        let mut settings = wm.settings().clone();
        settings.no_gaps_when_only = true;
        wm.update_settings(settings);

        let w1 = WindowId(1);
        let w2 = WindowId(2);
        let w3 = WindowId(3);
        wm.manage_window(w1, &tileable("a.exe"));
        // Single window fills exact work area when no_gaps_when_only = true.
        assert_eq!(
            wm.compute_plan().placements[0].rect,
            Rect::new(0, 40, 1920, 1080)
        );

        wm.manage_window(w2, &tileable("b.exe"));
        wm.manage_window(w3, &tileable("c.exe"));
        assert!(wm.set_layout(LayoutMode::Master));
        let master_plan = wm.compute_plan();
        assert_eq!(master_plan.placements.len(), 3);
        assert_eq!(master_plan.placements[0].window, w1);
        assert_eq!(
            master_plan.placements[1].rect.left,
            master_plan.placements[2].rect.left
        );

        assert!(wm.toggle_monocle());
        let monocle_plan = wm.compute_plan();
        assert!(
            monocle_plan
                .placements
                .iter()
                .all(|p| p.rect == Rect::new(20, 60, 1900, 1060))
        );
    }

    #[test]
    fn pinned_floating_windows_show_on_every_workspace_and_center() {
        let mut wm = test_wm();
        let w1 = WindowId(1);
        let float = WindowId(2);
        wm.manage_window(w1, &tileable("code.exe"));
        wm.manage_window(float, &tileable("notes.exe"));
        assert!(!wm.toggle_pin(Some(float)), "tiled windows don't pin");
        assert!(wm.toggle_float(Some(float)));
        assert!(wm.toggle_pin(Some(float)));

        assert!(wm.switch_workspace(2));
        let plan = wm.compute_plan();
        assert!(plan.visible.contains(&float));
        assert!(plan.cloaked.contains(&w1));
        let _ = wm.set_focused(float);
        assert_eq!(
            wm.snapshot().active_workspace,
            2,
            "focusing it keeps workspace 2"
        );

        let (_, rect) = wm
            .center_floating(Some(float), Some(Rect::new(0, 0, 400, 300)))
            .unwrap();
        assert_eq!((rect.width(), rect.height()), (400, 300));
        let area = wm.monitor_work_area(wm.focused_monitor);
        assert_eq!(rect.left - area.left, area.right - rect.right);
        let (_, small) = wm.shrink_to_corner(Some(rect)).unwrap();
        assert_eq!(small.height(), area.height() / 4);
        assert!((small.width() * 3 - small.height() * 4).abs() <= 4);
        assert_eq!(area.right - small.right, area.bottom - small.bottom);
        assert!(
            wm.center_floating(Some(w1), None).is_none(),
            "tiled windows stay put"
        );

        assert!(
            wm.toggle_pin(None),
            "unpins the focused window on workspace 2"
        );
        assert!(wm.switch_workspace(1));
        assert!(
            wm.compute_plan().cloaked.contains(&float),
            "unpinned, it stays on workspace 2"
        );
    }

    #[test]
    fn another_tile_ends_the_maximized_state_unless_told_to_take_it_over() {
        for ends in [true, false] {
            let mut wm = test_wm();
            let mut settings = wm.settings().clone();
            settings.focus_ends_maximized = ends;
            wm.update_settings(settings);
            let (a, b, c) = (WindowId(1), WindowId(2), WindowId(3));
            wm.manage_window(a, &tileable("a.exe"));
            wm.manage_window(b, &tileable("b.exe"));
            let maximized = |wm: &WindowManager| wm.snapshot().active_layout == LayoutMode::Monocle;
            wm.toggle_monocle();
            wm.set_focused(b);
            assert!(maximized(&wm), "its own focus changes nothing");
            wm.set_focused(a);
            assert_eq!(maximized(&wm), !ends);
            if ends {
                wm.toggle_monocle();
            }
            wm.manage_window(c, &tileable("c.exe"));
            assert_eq!(maximized(&wm), !ends);
        }
    }

    #[test]
    fn rule_effects_size_and_pin_new_floating_windows() {
        let mut wm = test_wm();
        let mut settings = wm.settings().clone();
        let pip = |f: fn(&mut WindowRule)| {
            let mut r = WindowRule {
                title_contains: Some("Picture in picture".into()),
                ..Default::default()
            };
            f(&mut r);
            r
        };
        settings.rules.push(pip(|r| {
            r.size = Some((rules::RuleLen::Px(400), rules::RuleLen::Px(300)))
        }));
        settings.rules.push(pip(|r| r.pin = true));
        wm.update_settings(settings);
        let mut desc = tileable("firefox.exe");
        desc.title = "Picture in picture".into();
        let (pip_win, other) = (WindowId(1), WindowId(2));
        wm.manage_window(pip_win, &desc);
        wm.manage_window(other, &tileable("code.exe"));
        assert!(wm.is_floating(pip_win), "PiP floats by default");
        let rect = wm
            .rule_float_rect(pip_win, Rect::new(0, 0, 10, 10))
            .unwrap();
        assert_eq!((rect.width(), rect.height()), (400, 300));
        assert!(
            wm.rule_float_rect(other, Rect::new(0, 0, 10, 10)).is_none(),
            "tiled windows keep their place"
        );
        assert!(wm.switch_workspace(3));
        assert!(
            wm.compute_plan().visible.contains(&pip_win),
            "pinned by its rule"
        );
    }

    #[test]
    fn moving_with_follow_shows_only_the_target_workspace() {
        let mut wm = test_wm();
        let (a, b) = (WindowId(1), WindowId(2));
        wm.manage_window(a, &tileable("code.exe"));
        wm.manage_window(b, &tileable("notes.exe"));
        let _ = wm.set_focused(b);
        assert!(wm.move_to_workspace(None, 3, true));
        let plan = wm.compute_plan();
        assert_eq!(wm.snapshot().active_workspace, 3);
        assert!(plan.visible.contains(&b));
        assert!(plan.cloaked.contains(&a), "workspace 1 is no longer shown");
    }

    #[test]
    fn moving_to_the_current_workspace_takes_a_window_out_of_its_scratchpad() {
        let mut wm = test_wm();
        let w1 = WindowId(1);
        let pad = WindowId(2);
        wm.manage_window(w1, &tileable("code.exe"));
        wm.manage_window(pad, &tileable("notes.exe"));
        assert!(wm.move_to_special_workspace(Some(pad), "special"));
        assert!(wm.toggle_special_workspace("special"));
        assert_eq!(wm.focused_window(), Some(pad));

        assert!(wm.move_to_workspace_relative(0, false));
        assert!(wm.compute_plan().visible.contains(&pad));
        assert!(
            !wm.move_to_workspace_relative(0, false),
            "a regular window has nowhere to go"
        );
    }

    #[test]
    fn special_workspaces_cloak_and_reveal_centered_scratchpad() {
        let mut wm = test_wm();
        let mut settings = wm.settings().clone();
        settings.rules.push(WindowRule {
            process: Some("spotify.exe".into()),
            special_workspace: Some("special:music".into()),
            ..Default::default()
        });
        wm.update_settings(settings);

        let w1 = WindowId(1);
        let spotify = WindowId(2);
        wm.manage_window(w1, &tileable("code.exe"));
        wm.manage_window(spotify, &tileable("spotify.exe"));

        // Initially special workspace is hidden (cloaked).
        let plan = wm.compute_plan();
        assert!(plan.visible.contains(&w1));
        assert!(plan.cloaked.contains(&spotify));

        // Toggling `music` reveals Spotify centered on screen while keeping w1 visible.
        assert!(wm.toggle_special_workspace("music"));
        let revealed = wm.compute_plan();
        assert!(revealed.visible.contains(&w1));
        assert!(revealed.visible.contains(&spotify));
        let sp_rect = revealed
            .placements
            .iter()
            .find(|p| p.window == spotify)
            .expect("scratchpad placement")
            .rect;
        assert!(sp_rect.left > 0 && sp_rect.right < 1920);
        assert_eq!(
            wm.snapshot().active_special_workspace.as_deref(),
            Some("music")
        );

        // Toggling again cloaks it cleanly.
        assert!(wm.toggle_special_workspace("special:music"));
        assert!(wm.compute_plan().cloaked.contains(&spotify));
    }

    #[test]
    fn multi_monitor_tiles_independent_workspaces_simultaneously() {
        let settings = TilingSettings {
            enabled: true,
            gaps_in: 10,
            gaps_out: 10,
            ..Default::default()
        };
        let mon1 = MonitorWorkArea {
            id: MonitorId(1),
            work_area: Rect::new(0, 0, 1920, 1080),
            primary: true,
            scale: 1.0,
        };
        let mon2 = MonitorWorkArea {
            id: MonitorId(2),
            work_area: Rect::new(1920, 0, 3840, 1080),
            primary: false,
            scale: 1.0,
        };
        let mut wm = WindowManager::new(settings, vec![mon1, mon2]);
        let w1 = WindowId(1);
        let w2 = WindowId(2);
        wm.manage_window(w1, &tileable("a.exe"));

        // Focus secondary monitor (auto-assigned workspace 2) and add a window there.
        wm.focus_monitor(Direction::Right);
        assert_eq!(wm.active_workspace(), 2);
        wm.manage_window(w2, &tileable("b.exe"));

        let plan = wm.compute_plan();
        assert!(plan.visible.contains(&w1));
        assert!(plan.visible.contains(&w2));
        let r1 = plan
            .placements
            .iter()
            .find(|p| p.window == w1)
            .unwrap()
            .rect;
        let r2 = plan
            .placements
            .iter()
            .find(|p| p.window == w2)
            .unwrap()
            .rect;
        assert!(r1.right <= 1920);
        assert!(r2.left >= 1920);
    }

    fn two_monitors() -> WindowManager {
        let settings = TilingSettings {
            enabled: true,
            ..Default::default()
        };
        let mon = |id, left, primary| MonitorWorkArea {
            id: MonitorId(id),
            work_area: Rect::new(left, 0, left + 1920, 1080),
            primary,
            scale: 1.0,
        };
        WindowManager::new(settings, vec![mon(1, 0, true), mon(2, 1920, false)])
    }

    fn placed_on_right(wm: &mut WindowManager, win: WindowId) -> bool {
        let plan = wm.compute_plan();
        plan.placements
            .iter()
            .find(|p| p.window == win)
            .is_some_and(|p| p.rect.left >= 1920)
    }

    #[test]
    fn window_moves_to_the_next_monitor_and_focus_follows() {
        let mut wm = two_monitors();
        let w1 = WindowId(1);
        wm.manage_window(w1, &tileable("a.exe"));
        assert!(!placed_on_right(&mut wm, w1));

        assert!(wm.move_window_to_monitor(Direction::Right));
        assert!(placed_on_right(&mut wm, w1));
        assert_eq!(
            wm.active_workspace(),
            2,
            "focus follows to the right monitor's workspace"
        );
        assert!(
            !wm.move_window_to_monitor(Direction::Right),
            "no monitor further right"
        );
    }

    #[test]
    fn workspace_moves_to_the_next_monitor_and_an_empty_one_takes_its_place() {
        let mut wm = two_monitors();
        let w1 = WindowId(1);
        wm.manage_window(w1, &tileable("a.exe"));

        assert!(wm.move_workspace_to_monitor(Direction::Right));
        assert!(
            placed_on_right(&mut wm, w1),
            "workspace 1 and its window are on the right now"
        );
        let shown: Vec<(bool, u8)> = wm
            .monitors_snapshot()
            .iter()
            .map(|m| (m.primary, m.active_workspace))
            .collect();
        assert!(shown.contains(&(false, 1)));
        assert!(
            shown.contains(&(true, 3)),
            "left shows the first workspace not shown anywhere: {shown:?}"
        );
        assert_eq!(wm.active_workspace(), 1);
    }

    #[test]
    fn dragging_a_window_onto_the_other_monitor_moves_it_there() {
        let mut wm = two_monitors();
        let (w1, w2, w3) = (WindowId(1), WindowId(2), WindowId(3));
        wm.manage_window(w1, &tileable("a.exe"));
        wm.manage_window(w3, &tileable("c.exe"));
        wm.focus_monitor_id(MonitorId(2));
        wm.manage_window(w2, &tileable("b.exe"));
        let _ = wm.compute_plan();

        assert!(
            wm.drop_window_at(w1, 2500, 500),
            "dropped on the right monitor"
        );
        assert!(placed_on_right(&mut wm, w1));
        assert!(
            placed_on_right(&mut wm, w2),
            "the window it was dropped on stays"
        );
        assert!(
            !placed_on_right(&mut wm, w3),
            "the other left window stays left"
        );
        assert_eq!(
            wm.focused_window(),
            Some(w1),
            "focus follows the dragged window"
        );

        // On its own monitor, a drop onto empty space changes nothing.
        let own = wm
            .compute_plan()
            .placements
            .iter()
            .find(|p| p.window == w1)
            .unwrap()
            .rect;
        let (cx, cy) = own.center();
        assert!(!wm.drop_window_at(w1, cx as i32, cy as i32));
        assert!(placed_on_right(&mut wm, w1));
    }

    #[test]
    fn a_workspace_with_windows_stays_on_its_monitor() {
        let mut wm = two_monitors();
        let w1 = WindowId(1);
        wm.manage_window(w1, &tileable("a.exe"));
        wm.switch_workspace(5); // the left monitor moves on; workspace 1 is hidden
        wm.focus_monitor_id(MonitorId(2));

        assert!(wm.switch_workspace(1));
        let shown: Vec<(bool, u8)> = wm
            .monitors_snapshot()
            .iter()
            .map(|m| (m.primary, m.active_workspace))
            .collect();
        assert!(
            shown.contains(&(true, 1)),
            "back on the left monitor: {shown:?}"
        );
        assert!(
            shown.contains(&(false, 2)),
            "the right monitor keeps its workspace: {shown:?}"
        );
        assert!(!placed_on_right(&mut wm, w1));

        // An empty workspace opens where you are.
        wm.focus_monitor_id(MonitorId(2));
        assert!(wm.switch_workspace(7));
        assert!(
            wm.monitors_snapshot()
                .iter()
                .any(|m| !m.primary && m.active_workspace == 7)
        );
    }

    #[test]
    fn previous_and_next_skip_the_other_monitors_workspaces() {
        let mut wm = two_monitors();
        wm.manage_window(WindowId(1), &tileable("a.exe"));
        wm.focus_monitor_id(MonitorId(2));
        assert_eq!(wm.active_workspace(), 2);
        assert!(wm.switch_workspace_relative(-1));
        assert_ne!(
            wm.active_workspace(),
            1,
            "workspace 1 is the left monitor's"
        );
        assert!(
            wm.monitors_snapshot()
                .iter()
                .any(|m| m.primary && m.active_workspace == 1)
        );
    }

    #[test]
    fn focusing_a_window_shows_its_workspace_on_its_monitor() {
        let mut wm = two_monitors();
        let (w1, w2) = (WindowId(1), WindowId(2));
        wm.manage_window(w1, &tileable("a.exe"));
        wm.move_to_workspace(Some(w1), 4, false);
        wm.manage_window(w2, &tileable("b.exe"));
        assert!(wm.focus_window(w1));
        assert_eq!(wm.active_workspace(), 4);
        assert_eq!(wm.focused_window(), Some(w1));
        assert!(!wm.focus_window(WindowId(99)), "not managed");
    }

    #[test]
    fn a_window_that_activates_itself_brings_its_workspace_along() {
        let mut wm = test_wm();
        let w1 = WindowId(1);
        wm.manage_window(w1, &tileable("a.exe"));
        wm.switch_workspace(2);
        assert!(wm.compute_plan().cloaked.contains(&w1));
        assert!(wm.set_focused(w1), "already last focused there, yet hidden");
        assert_eq!(wm.active_workspace(), 1);
        assert!(wm.compute_plan().visible.contains(&w1));
        assert!(!wm.set_focused(w1), "nothing left to apply");
    }

    #[test]
    fn focusing_a_monitor_by_id_makes_workspace_switches_act_there() {
        let mut wm = two_monitors();
        assert!(wm.focus_monitor_id(MonitorId(2)));
        assert!(!wm.focus_monitor_id(MonitorId(2)), "already focused");
        assert!(!wm.focus_monitor_id(MonitorId(9)), "unknown monitor");
        wm.switch_workspace(5);
        let shown: Vec<(bool, u8)> = wm
            .monitors_snapshot()
            .iter()
            .map(|m| (m.primary, m.active_workspace))
            .collect();
        assert!(
            shown.contains(&(false, 5)) && shown.contains(&(true, 1)),
            "{shown:?}"
        );
    }

    #[test]
    fn drag_to_swap_and_float_rect_persistence_work() {
        let mut wm = test_wm();
        let w1 = WindowId(1);
        let w2 = WindowId(2);
        wm.manage_window(w1, &tileable("a.exe"));
        wm.manage_window(w2, &tileable("b.exe"));

        let before = wm.compute_plan();
        let r1 = before
            .placements
            .iter()
            .find(|p| p.window == w1)
            .unwrap()
            .rect;
        let r2 = before
            .placements
            .iter()
            .find(|p| p.window == w2)
            .unwrap()
            .rect;
        assert!(r1.left < r2.left);

        // Drop w1 onto center of w2 -> swaps positions in BSP tree.
        let (cx, cy) = r2.center();
        assert!(wm.swap_window_to_point(w1, cx as i32, cy as i32));
        let after = wm.compute_plan();
        let r1_after = after
            .placements
            .iter()
            .find(|p| p.window == w1)
            .unwrap()
            .rect;
        assert_eq!(r1_after, r2);

        // Remember floating geometry across tile <-> float toggles.
        let custom = Rect::new(200, 150, 1000, 750);
        wm.record_float_rect(w1, custom);
        assert_eq!(wm.float_rect_for(w1), custom);
    }

    #[test]
    fn groups_take_new_windows_unless_locked_and_move_as_one() {
        let (a, b, c, d) = (WindowId(1), WindowId(2), WindowId(3), WindowId(4));
        let mut wm = test_wm();
        for w in [a, b] {
            wm.manage_window(w, &tileable("app.exe"));
        }
        assert!(!wm.lock_group(None), "not a group");
        wm.set_focused(a);
        assert!(wm.toggle_group());

        wm.manage_window(c, &tileable("app.exe"));
        assert_eq!(wm.compute_plan().visible, [c], "it opens as the shown tab");
        assert!(wm.lock_group(None));
        assert_eq!(wm.cycle_group(1), Some(b));
        assert!(wm.is_group_locked(b), "the lock stays with the group");
        wm.manage_window(d, &tileable("app.exe"));
        assert_eq!(wm.compute_plan().visible.len(), 2);

        wm.set_focused(b);
        assert!(wm.move_to_workspace(None, 2, false));
        assert_eq!(wm.compute_plan().visible, [d]);
        assert!(wm.switch_workspace(2));
        assert_eq!(wm.compute_plan().visible, [b]);
        wm.set_focused(c);
        assert_eq!(wm.compute_plan().visible, [c], "focus shows a hidden tab");
        assert!(wm.next_tab(c).is_some());
    }

    #[test]
    fn a_tile_moves_into_the_group_beside_it_unless_that_is_locked() {
        let mut wm = test_wm();
        for id in 1..=3 {
            wm.manage_window(WindowId(id), &tileable("a.exe"));
        }
        // 1 | (2 over 3): group 2 with 3, then move 1 in from the left.
        assert!(wm.focus_window(WindowId(2)));
        assert!(wm.toggle_group());
        assert!(wm.focus_window(WindowId(1)));
        assert!(!wm.move_into_group(Direction::Left), "nothing there");
        assert!(wm.focus_window(WindowId(2)));
        assert!(wm.lock_group(Some(true)));
        assert!(wm.focus_window(WindowId(1)));
        assert!(!wm.move_into_group(Direction::Right), "locked");
        assert!(wm.focus_window(WindowId(2)));
        assert!(wm.lock_group(Some(false)));
        assert!(wm.focus_window(WindowId(1)));
        assert!(wm.move_into_group(Direction::Right));
        assert_eq!(wm.focused_window(), Some(WindowId(1)));
        let plan = wm.compute_plan();
        assert_eq!(plan.placements.len(), 1, "one tile holds all three");
        assert_eq!(plan.placements[0].window, WindowId(1));
    }

    #[test]
    fn workspaces_are_found_by_what_was_shown_and_what_is_empty() {
        let mut wm = test_wm();
        assert_eq!(wm.workspace_at(WorkspacePlace::Previous), None);
        wm.manage_window(WindowId(1), &tileable("a.exe"));
        assert_eq!(wm.workspace_at(WorkspacePlace::Empty), Some(2));
        assert!(wm.switch_workspace(3));
        assert!(wm.switch_workspace(4));
        assert_eq!(wm.workspace_at(WorkspacePlace::Previous), Some(3));
        assert_eq!(wm.workspace_at(WorkspacePlace::Empty), Some(2));
        assert_eq!(wm.workspace_at(WorkspacePlace::NextEmpty), Some(5));

        assert_eq!(wm.back_and_forth(4), 4, "off unless asked for");
        wm.settings.workspace_back_and_forth = true;
        assert_eq!(wm.back_and_forth(4), 3);
        assert_eq!(wm.back_and_forth(1), 1);
        // Going back twice returns here.
        assert!(wm.switch_workspace(3));
        assert_eq!(wm.back_and_forth(3), 4);
    }

    #[test]
    fn a_group_gets_a_strip_for_its_tabs() {
        let (a, b, c) = (WindowId(1), WindowId(2), WindowId(3));
        let mut wm = test_wm();
        for w in [a, b] {
            wm.manage_window(w, &tileable("app.exe"));
        }
        wm.set_focused(a);
        assert!(wm.compute_plan().tabs.is_empty());
        let top = wm.compute_plan().placements[0].rect.top;
        assert!(wm.toggle_group());
        wm.manage_window(c, &tileable("app.exe"));

        let plan = wm.compute_plan();
        let [bar] = &plan.tabs[..] else {
            panic!("one group, one bar: {:?}", plan.tabs)
        };
        // Hyprland's defaults: two gaps of 2, an indicator of 3, tabs of 14.
        assert_eq!((bar.rect.top, bar.rect.height()), (top, 21));
        assert_eq!(plan.placements[0].rect.top, bar.rect.bottom);
        assert_eq!((bar.shown, bar.locked), (c, false));

        let order = bar.windows.clone();
        assert_eq!(order.len(), 3);
        wm.lock_group(None);
        let next = wm.cycle_group(1).unwrap();
        let bar = wm.compute_plan().tabs.remove(0);
        assert_eq!((bar.shown, bar.locked), (next, true));
        assert_eq!(bar.windows, order, "cycling leaves every tab in its place");

        let mut settings = wm.settings().clone();
        settings.groupbar.enabled = false;
        wm.update_settings(settings);
        let plan = wm.compute_plan();
        assert!(plan.tabs.is_empty());
        assert_eq!(plan.placements[0].rect.top, top);
    }

    #[test]
    fn a_single_window_has_its_own_outer_gap() {
        let mut wm = test_wm();
        let mut settings = wm.settings().clone();
        settings.single_gaps_out = Some(50);
        settings.maximized_gaps_out = Some(5);
        wm.update_settings(settings);
        let left = |wm: &mut WindowManager| {
            let plan = wm.compute_plan();
            plan.placements.iter().map(|p| p.rect.left).min().unwrap()
        };
        wm.manage_window(WindowId(1), &tileable("a.exe"));
        assert_eq!(left(&mut wm), 50);
        wm.manage_window(WindowId(2), &tileable("b.exe"));
        assert_eq!(left(&mut wm), 20);
        wm.toggle_monocle();
        assert_eq!(left(&mut wm), 5);
    }

    #[test]
    fn window_groups_tab_cycle_promote_on_close_and_ungroup() {
        let mut wm = WindowManager::new(
            TilingSettings::default(),
            vec![MonitorWorkArea {
                id: MonitorId(1),
                work_area: Rect::new(0, 0, 1920, 1080),
                primary: true,
                scale: 1.0,
            }],
        );
        let w1 = WindowId(1);
        let w2 = WindowId(2);
        let w3 = WindowId(3);
        wm.manage_window(w1, &tileable("a.exe"));
        wm.manage_window(w2, &tileable("b.exe"));
        wm.manage_window(w3, &tileable("c.exe"));

        // Focus w1 and group w2 into w1's tile.
        wm.set_focused(w1);
        assert!(wm.toggle_group());
        let plan = wm.compute_plan();
        assert!(plan.visible.contains(&w1));
        assert!(plan.cloaked.contains(&w2));
        assert_eq!(plan.placements.len(), 2);

        // Cycle group forward -> w2 takes w1's exact tile rect, w1 is cloaked.
        let promoted = wm.cycle_group(1);
        assert_eq!(promoted, Some(w2));
        let cycled = wm.compute_plan();
        assert!(cycled.visible.contains(&w2));
        assert!(cycled.cloaked.contains(&w1));

        // Closing active tab (w2) promotes hidden tab (w1) seamlessly!
        assert!(wm.unmanage_window(w2));
        let after_close = wm.compute_plan();
        assert!(after_close.visible.contains(&w1));
        assert!(!after_close.cloaked.contains(&w1));

        // Cycle window focus across remaining visible tiles.
        let next = wm.cycle_window(1);
        assert_eq!(next, Some(w3));
    }
}
