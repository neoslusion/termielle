//! Immutable snapshots and action plans emitted by the tiling state machine.

use crate::geometry::Rect;
use crate::groupbar::TabBar;
use serde::{Deserialize, Serialize};

/// Opaque platform window identifier (wraps Win32 `HWND` as `isize`).
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize,
)]
pub struct WindowId(pub isize);

/// Opaque monitor identifier (wraps Win32 `HMONITOR` as `isize`).
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize,
)]
pub struct MonitorId(pub isize);

/// Workspace layout strategy (Hyprland Dwindle BSP, Master-Stack, or Monocle).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutMode {
    #[default]
    Dwindle,
    Master,
    Monocle,
}

impl LayoutMode {
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Dwindle => "BSP",
            Self::Master => "MST",
            Self::Monocle => "MON",
        }
    }

    pub const fn cycle(self) -> Self {
        match self {
            Self::Dwindle => Self::Master,
            Self::Master => Self::Monocle,
            Self::Monocle => Self::Dwindle,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "dwindle" | "bsp" => Some(Self::Dwindle),
            "master" | "stack" | "mst" => Some(Self::Master),
            "monocle" | "full" | "mon" => Some(Self::Monocle),
            _ => None,
        }
    }
}

/// Target geometry for one tiled window.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WindowPlacement {
    pub window: WindowId,
    pub rect: Rect,
}

/// Complete frame plan the platform runtime applies atomically.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct LayoutPlan {
    /// Windows that should be visible (uncloaked).
    pub visible: Vec<WindowId>,
    /// Windows that belong to inactive workspaces and should be cloaked.
    pub cloaked: Vec<WindowId>,
    /// Exact tiled rectangles to apply via `DeferWindowPos`.
    pub placements: Vec<WindowPlacement>,
    /// Currently focused window (used for active border highlight & focus restoration).
    pub focused: Option<WindowId>,
    /// The tab bars of the groups on screen.
    pub tabs: Vec<TabBar>,
}

/// Summary of one workspace for the Caelestia bar and `ctl status`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub id: u8,
    pub active: bool,
    pub occupied: bool,
    pub window_count: usize,
    pub layout: LayoutMode,
}

/// Read-only status snapshot shared with the Caelestia status bar and IPC CLI.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WmSnapshot {
    pub enabled: bool,
    pub active_workspace: u8,
    pub active_layout: LayoutMode,
    pub focused_window: Option<WindowId>,
    pub focused_floating: bool,
    pub workspaces: Vec<WorkspaceInfo>,
    pub active_special_workspace: Option<String>,
    pub special_workspaces: Vec<String>,
    pub monitor_count: usize,
}

/// Hyprland-compatible client metadata emitted by `--ctl clients` / `--ctl activewindow`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClientInfo {
    pub address: String,
    pub window: WindowId,
    pub workspace_id: u8,
    pub special_workspace: Option<String>,
    pub monitor: MonitorId,
    pub floating: bool,
    pub focused: bool,
    pub at: [i32; 2],
    pub size: [i32; 2],
    pub class: String,
    pub title: String,
}

/// Monitor summary emitted by `--ctl monitors`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MonitorSnapshot {
    pub id: MonitorId,
    pub primary: bool,
    pub focused: bool,
    pub active_workspace: u8,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}
