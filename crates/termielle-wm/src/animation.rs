//! Hyprland's `bezier` and `animation` settings.
//!
//! Animations form a tree: a leaf that is not set (`workspacesIn`) follows
//! its parent (`workspaces`, then `global`).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// How a value travels from its start to its end.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Curve {
    /// Control points `x1, y1, x2, y2`; `y` may leave 0..1 to overshoot.
    Bezier([f32; 4]),
    /// Only Lua configs can define these. The animation's speed has no effect.
    Spring {
        mass: f32,
        stiffness: f32,
        damping: f32,
    },
}

/// Hyprland's built-in `default` curve.
const DEFAULT_CURVE: Curve = Curve::Bezier([0.0, 0.75, 0.15, 1.0]);
const LINEAR_CURVE: Curve = Curve::Bezier([0.0, 0.0, 1.0, 1.0]);

/// One `animation = ...` line.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Animation {
    pub enabled: bool,
    /// Length in tenths of a second.
    pub speed: f32,
    pub curve: String,
    pub style: String,
}

impl Animation {
    pub fn duration(&self) -> Duration {
        Duration::from_secs_f32(self.speed.clamp(0.0, 100.0) / 10.0)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Animations {
    curves: BTreeMap<String, Curve>,
    leaves: BTreeMap<String, Animation>,
}

impl Animations {
    pub fn is_empty(&self) -> bool {
        self.curves.is_empty() && self.leaves.is_empty()
    }

    /// The setting `leaf` follows: its own or its nearest parent's. `None`
    /// when the dotfiles set none of them.
    pub fn get(&self, leaf: &str) -> Option<(&Animation, Curve)> {
        let mut name = leaf;
        loop {
            if let Some(animation) = self.leaves.get(name) {
                let curve = self.curve(&animation.curve).unwrap_or(DEFAULT_CURVE);
                return Some((animation, curve));
            }
            name = parent(name)?;
        }
    }

    fn curve(&self, name: &str) -> Option<Curve> {
        self.curves.get(name).copied().or(match name {
            "default" => Some(DEFAULT_CURVE),
            "linear" => Some(LINEAR_CURVE),
            _ => None,
        })
    }

    /// Reads the value of `bezier = name, x1, y1, x2, y2`.
    pub(crate) fn add_bezier(&mut self, value: &str) -> Result<(), String> {
        let (name, points) =
            named_numbers(value).ok_or_else(|| format!("skipped invalid bezier: {value}"))?;
        self.curves.insert(name, Curve::Bezier(points));
        Ok(())
    }

    /// Reads `name, mass, stiffness, damping`, which the Lua reader writes.
    pub(crate) fn add_spring(&mut self, value: &str) -> Result<(), String> {
        let (name, [mass, stiffness, damping]) = named_numbers(value)
            .filter(|(_, [mass, stiffness, _])| *mass > 0.0 && *stiffness > 0.0)
            .ok_or_else(|| format!("skipped invalid spring: {value}"))?;
        self.curves.insert(
            name,
            Curve::Spring {
                mass,
                stiffness,
                damping,
            },
        );
        Ok(())
    }

    /// Reads the value of `animation = leaf, onoff, speed, curve[, style]`.
    pub(crate) fn add_animation(&mut self, value: &str) -> Result<(), String> {
        let mut parts = value.splitn(5, ',').map(str::trim);
        let mut next = || parts.next().unwrap_or_default();
        let (leaf, on, speed, curve, style) = (next(), next(), next(), next(), next());
        let enabled = match on {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => return Err(format!("skipped invalid animation: {value}")),
        };
        let speed = speed.parse::<f32>().ok().filter(|s| *s > 0.0);
        if leaf.is_empty() || (enabled && speed.is_none()) {
            return Err(format!("skipped invalid animation: {value}"));
        }
        let mut problem = Ok(());
        let mut curve = curve;
        if enabled && self.curve(curve).is_none() {
            problem = Err(format!(
                "animation {leaf}: no curve \"{curve}\", using default"
            ));
            curve = "default";
        }
        if leaf.starts_with("workspaces") && WorkspaceStyle::parse(style).is_none() {
            problem = Err(format!(
                "animation {leaf}: unknown style \"{style}\", using slide"
            ));
        }
        self.leaves.insert(
            leaf.to_owned(),
            Animation {
                enabled,
                speed: speed.unwrap_or(1.0),
                curve: curve.to_owned(),
                style: style.to_owned(),
            },
        );
        problem
    }

    /// The lines for an `animations { }` block. `hyprland.conf` has no spring
    /// curves, so animations using one are written as comments.
    pub(crate) fn to_conf(&self) -> String {
        let mut out = String::new();
        for (name, curve) in &self.curves {
            if let Curve::Bezier([x1, y1, x2, y2]) = curve {
                let _ = writeln!(out, "    bezier = {name}, {x1}, {y1}, {x2}, {y2}");
            }
        }
        for (leaf, a) in &self.leaves {
            let spring = matches!(self.curve(&a.curve), Some(Curve::Spring { .. }));
            let comment = if spring { "# needs Lua: " } else { "" };
            let _ = write!(
                out,
                "    {comment}animation = {leaf}, {}, {}, {}",
                u8::from(a.enabled),
                a.speed,
                a.curve
            );
            if !a.style.is_empty() {
                let _ = write!(out, ", {}", a.style);
            }
            out.push('\n');
        }
        out
    }
}

fn named_numbers<const N: usize>(value: &str) -> Option<(String, [f32; N])> {
    let (name, numbers) = value.split_once(',')?;
    let numbers: Vec<f32> = numbers
        .split(',')
        .map(|n| n.trim().parse().ok().filter(|n: &f32| n.is_finite()))
        .collect::<Option<_>>()?;
    let name = name.trim();
    (!name.is_empty()).then_some((name.to_owned(), numbers.try_into().ok()?))
}

fn parent(leaf: &str) -> Option<&'static str> {
    Some(match leaf {
        "global" => return None,
        "windowsIn" | "windowsOut" | "windowsMove" => "windows",
        "layersIn" | "layersOut" => "layers",
        "fadeLayersIn" | "fadeLayersOut" => "fadeLayers",
        "fadePopupsIn" | "fadePopupsOut" => "fadePopups",
        "fadeIn" | "fadeOut" | "fadeSwitch" | "fadeShadow" | "fadeGlow" | "fadeDim"
        | "fadeLayers" | "fadePopups" | "fadeDpms" => "fade",
        "specialWorkspaceIn" | "specialWorkspaceOut" => "specialWorkspace",
        "workspacesIn" | "workspacesOut" | "specialWorkspace" => "workspaces",
        _ => "global",
    })
}

/// The style of a `workspaces` animation: `slide`, `slidevert`, `fade`,
/// `slidefade 20%`, `slide top`, ...
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorkspaceStyle {
    pub vertical: bool,
    pub fade: bool,
    /// How far a workspace travels, as a part of the monitor.
    pub distance: f32,
    /// The side the new workspace always comes from: 1 right or bottom, -1
    /// left or top. `None` follows the workspace numbers.
    pub side: Option<i32>,
}

impl Default for WorkspaceStyle {
    fn default() -> Self {
        Self {
            vertical: false,
            fade: false,
            distance: 1.0,
            side: None,
        }
    }
}

impl WorkspaceStyle {
    pub fn parse(style: &str) -> Option<Self> {
        let mut words = style.split_whitespace();
        let mut out = Self::default();
        match words.next() {
            None | Some("slide") => {}
            Some("slidevert") => out.vertical = true,
            Some("slidefade") => out.fade = true,
            Some("slidefadevert") => (out.fade, out.vertical) = (true, true),
            Some("fade") => (out.fade, out.distance) = (true, 0.0),
            Some(_) => return None,
        }
        for word in words {
            match word {
                "top" => (out.vertical, out.side) = (true, Some(-1)),
                "bottom" => (out.vertical, out.side) = (true, Some(1)),
                "left" => (out.vertical, out.side) = (false, Some(-1)),
                "right" => (out.vertical, out.side) = (false, Some(1)),
                _ => {
                    let percent: f32 = word.strip_suffix('%')?.parse().ok()?;
                    out.distance = percent.clamp(0.0, 200.0) / 100.0;
                }
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_follow_their_parents_and_bad_lines_are_reported() {
        let mut a = Animations::default();
        assert!(a.get("workspacesIn").is_none(), "nothing set");
        a.add_bezier("snap, 0.05, 0.9, 0.1, 1.05").unwrap();
        a.add_animation("global, 1, 8, default").unwrap();
        a.add_animation("workspaces, 1, 5, snap, slidevert")
            .unwrap();
        a.add_animation("workspacesOut, 0").unwrap();

        let (own, curve) = a.get("workspacesIn").unwrap();
        assert_eq!(own.duration(), Duration::from_millis(500));
        assert_eq!(curve, Curve::Bezier([0.05, 0.9, 0.1, 1.05]));
        assert!(!a.get("workspacesOut").unwrap().0.enabled);
        assert_eq!(a.get("windowsIn").unwrap().0.speed, 8.0);

        assert!(a.add_bezier("broken, 1, 2").is_err());
        assert!(a.add_animation("windows, 1, 0, snap").is_err());
        assert!(a.add_animation("workspaces, 1, 3, missing").is_err());
        assert_eq!(a.get("workspaces").unwrap().1, DEFAULT_CURVE);
    }

    #[test]
    fn workspace_styles() {
        let style = |s| WorkspaceStyle::parse(s).unwrap();
        assert_eq!(style(""), style("slide"));
        assert_eq!(style("fade").distance, 0.0);
        let s = style("slidefadevert 15%");
        assert!(s.vertical && s.fade && s.distance == 0.15 && s.side.is_none());
        let s = style("slide top 50%");
        assert!(s.vertical && s.side == Some(-1) && s.distance == 0.5);
        assert!(WorkspaceStyle::parse("popin 80%").is_none());
    }
}
