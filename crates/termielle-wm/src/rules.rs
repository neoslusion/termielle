//! Window classification rules (tile, float, ignore, workspace pin).

use serde::{Deserialize, Serialize};

/// Metadata extracted from an OS window to decide how the WM handles it.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct WindowDescriptor {
    pub process_name: String,
    pub class_name: String,
    pub title: String,
    pub resizable: bool,
    pub is_dialog: bool,
    /// Has no title bar and can't be minimized, or stays on top: a flyout
    /// or a splash screen, not an app's main window.
    #[serde(default)]
    pub popup: bool,
    #[serde(default)]
    pub topmost: bool,
}

/// How the WM should treat a matching window.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    Tile,
    Float,
    Ignore,
}

/// A length in a window rule: a share of the work area (`60%`) or pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleLen {
    Percent(u16),
    Px(i32),
}

impl RuleLen {
    /// Reads `60%`, `800` or `(monitor_w*0.6)`.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        let s = s
            .strip_prefix('(')
            .and_then(|r| r.strip_suffix(')'))
            .unwrap_or(s)
            .trim();
        if let Some(f) = s
            .strip_prefix("monitor_w*")
            .or_else(|| s.strip_prefix("monitor_h*"))
        {
            let f = f
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|f| (0.0..=1.0).contains(f))?;
            return Some(Self::Percent((f * 100.0).round() as u16));
        }
        match s.strip_suffix('%') {
            Some(p) => p
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|v| (0.0..=100.0).contains(v))
                .map(|v| Self::Percent(v.round() as u16)),
            None => s.parse::<i32>().ok().filter(|v| *v >= 0).map(Self::Px),
        }
    }

    /// Resolves against `span` (the work area's width or height).
    pub fn resolve(self, span: i32) -> i32 {
        match self {
            Self::Percent(p) => span * i32::from(p) / 100,
            Self::Px(px) => px,
        }
    }

    /// As written in a Hyprland rule.
    pub fn to_hypr(self) -> String {
        match self {
            Self::Percent(p) => format!("{p}%"),
            Self::Px(px) => px.to_string(),
        }
    }
}

/// One value of an `opacity` rule.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Alpha {
    /// 255 is opaque.
    pub value: u8,
    /// `override`: replaces the `decoration` opacity instead of scaling it.
    pub replace: bool,
}

/// How opaque a window is `[focused, not focused, fullscreen]`; 255 is opaque.
pub type WindowAlphas = [u8; 3];

/// `decoration:blur`: the blur behind see-through windows. The defaults are
/// Hyprland's.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowBlur {
    pub enabled: bool,
    pub size: u8,
    pub passes: u8,
}

impl Default for WindowBlur {
    fn default() -> Self {
        Self {
            enabled: true,
            size: 8,
            passes: 1,
        }
    }
}

impl WindowBlur {
    /// About how far, in pixels, a colour spreads; `None` without blur. Each
    /// of Hyprland's passes doubles the reach of the one before.
    pub fn reach(self) -> Option<u32> {
        (self.enabled && self.size > 0 && self.passes > 0)
            .then(|| u32::from(self.size.min(100)) << self.passes.min(10))
    }
}

/// Works out a window's opacity as Hyprland does; later rules win.
pub fn window_alphas(
    desc: &WindowDescriptor,
    rules: &[WindowRule],
    decoration: WindowAlphas,
) -> WindowAlphas {
    let hits: Vec<_> = rules
        .iter()
        .filter(|r| (r.opacity.is_some() || r.opaque.is_some()) && r.matches(desc))
        .collect();
    std::array::from_fn(|state| {
        let live = || {
            hits.iter()
                .rev()
                .filter(|r| r.fullscreen.is_none_or(|on| on == (state == 2)))
        };
        if live().find_map(|r| r.opaque) == Some(true) {
            return 255;
        }
        match live().find_map(|r| r.opacity).map(|o| o[state]) {
            Some(a) if a.replace => a.value,
            Some(a) => ((u32::from(a.value) * u32::from(decoration[state]) + 127) / 255) as u8,
            None => decoration[state],
        }
    })
}

/// `idle_inhibit`: when a window keeps the screen on.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IdleInhibit {
    #[default]
    None,
    Always,
    Focus,
    Fullscreen,
}

impl IdleInhibit {
    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "none" => Self::None,
            "always" => Self::Always,
            "focus" => Self::Focus,
            "fullscreen" => Self::Fullscreen,
            _ => return None,
        })
    }

    /// As written in a Hyprland rule.
    pub fn to_hypr(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Always => "always",
            Self::Focus => "focus",
            Self::Fullscreen => "fullscreen",
        }
    }
}

/// What the last matching rule that sets `value` gives a window.
pub fn last_match<T>(
    desc: &WindowDescriptor,
    rules: &[WindowRule],
    value: impl Fn(&WindowRule) -> Option<T>,
) -> Option<T> {
    let mut rules = rules.iter().rev().filter(|r| value(r).is_some());
    rules.find(|r| r.matches(desc)).and_then(&value)
}

/// When the rules let a window keep the screen on. A rule for fullscreen
/// windows alone adds to the others.
pub fn idle_inhibit(desc: &WindowDescriptor, rules: &[WindowRule]) -> IdleInhibit {
    let on = |full: bool| {
        last_match(desc, rules, |r| {
            r.idle_inhibit
                .filter(|_| full == (r.fullscreen == Some(true)))
        })
    };
    match on(false).unwrap_or_default() {
        IdleInhibit::None if on(true).is_some() => IdleInhibit::Fullscreen,
        mode => mode,
    }
}

/// Splits Hyprland's `negative:` off a pattern: whether it was there, and the rest.
pub(crate) fn split_negative(pat: &str) -> (bool, &str) {
    match pat.strip_prefix("negative:") {
        Some(rest) => (true, rest),
        None => (false, pat),
    }
}

/// Declarative window matching rule (case-insensitive substring / exact match).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowRule {
    pub process: Option<String>,
    pub class: Option<String>,
    pub title_contains: Option<String>,
    pub action: Option<RuleAction>,
    pub workspace: Option<u8>,
    pub special_workspace: Option<String>,
    /// `size W H`: a floating window's size.
    pub size: Option<(RuleLen, RuleLen)>,
    /// `move X Y`: a floating window's top-left, from the work area's corner.
    pub position: Option<(RuleLen, RuleLen)>,
    /// `center`: centres a floating window.
    pub center: bool,
    /// `pin`: shows a floating window on every workspace.
    pub pin: bool,
    /// `opacity`: when focused, not focused and fullscreen.
    pub opacity: Option<[Alpha; 3]>,
    /// `opaque`: ignores every opacity.
    pub opaque: Option<bool>,
    /// `no_blur`: what is behind the window shows through sharply.
    pub no_blur: Option<bool>,
    /// `rounding`: the corner radius.
    pub rounding: Option<u8>,
    pub idle_inhibit: Option<IdleInhibit>,
    /// `keep_aspect_ratio`: mouse resizing keeps a floating window's shape.
    pub keep_aspect_ratio: Option<bool>,
    /// `match:fullscreen`, checked for `opacity`, `opaque` and
    /// `idle_inhibit` alone: the importer refuses rules that do anything else on this condition.
    pub fullscreen: Option<bool>,
}

/// Where matching rules place a floating window when it appears.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FloatEffects {
    pub size: Option<(RuleLen, RuleLen)>,
    pub position: Option<(RuleLen, RuleLen)>,
    pub center: bool,
    pub pin: bool,
}

impl FloatEffects {
    /// Collects the effects of every rule `desc` matches; later rules win.
    pub fn for_window(desc: &WindowDescriptor, rules: &[WindowRule]) -> Self {
        let mut out = Self::default();
        for rule in rules.iter().filter(|r| r.matches(desc)) {
            out.size = rule.size.or(out.size);
            out.position = rule.position.or(out.position);
            out.center |= rule.center;
            out.pin |= rule.pin;
        }
        out
    }

    /// The window's rect in `area`, if a rule sets its size or place.
    /// `current` is its own rect, for whatever the rules leave unset.
    pub fn place(
        &self,
        area: crate::geometry::Rect,
        current: crate::geometry::Rect,
    ) -> Option<crate::geometry::Rect> {
        if self.size.is_none() && self.position.is_none() && !self.center {
            return None;
        }
        let (w, h) = self
            .size
            .map_or((current.width(), current.height()), |(w, h)| {
                (
                    w.resolve(area.width()).max(100),
                    h.resolve(area.height()).max(80),
                )
            });
        let (left, top) = match self.position {
            Some((x, y)) if !self.center => (
                area.left + x.resolve(area.width()),
                area.top + y.resolve(area.height()),
            ),
            _ => (
                area.left + (area.width() - w) / 2,
                area.top + (area.height() - h) / 2,
            ),
        };
        Some(crate::geometry::Rect::new(left, top, left + w, top + h))
    }
}

impl WindowRule {
    pub fn matches(&self, desc: &WindowDescriptor) -> bool {
        if let Some(proc_pat) = &self.process {
            let name = &desc.process_name;
            let (negative, proc_pat) = split_negative(proc_pat);
            let hit = match regex_of(proc_pat, true) {
                Some(re) => re.is_match(name) || re.is_match(strip_exe(name)),
                None => eq_ci(name, proc_pat) || eq_ci(strip_exe(name), strip_exe(proc_pat)),
            };
            if hit == negative {
                return false;
            }
        }
        if let Some(class_pat) = &self.class {
            let hit = match regex_of(class_pat, true) {
                Some(re) => re.is_match(&desc.class_name),
                None => eq_ci(&desc.class_name, class_pat),
            };
            if !hit {
                return false;
            }
        }
        if let Some(title_pat) = &self.title_contains {
            let (negative, title_pat) = split_negative(title_pat);
            let hit = match regex_of(title_pat, false) {
                Some(re) => re.is_match(&desc.title),
                None => desc
                    .title
                    .to_ascii_lowercase()
                    .contains(&title_pat.to_ascii_lowercase()),
            };
            if hit == negative {
                return false;
            }
        }
        true
    }
}

/// Evaluated disposition for a window entering the WM.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowDisposition {
    pub action: RuleAction,
    pub workspace: Option<u8>,
    pub special_workspace: Option<String>,
}

/// Built-in Windows system classes that must never be tiled or cloaked.
const IGNORED_CLASSES: &[&str] = &[
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "Progman",
    "WorkerW",
    "Windows.UI.Core.CoreWindow",
    "ApplicationManager_DesktopShellWindow",
    "MultitaskingViewFrame",
    "ForegroundStaging",
    "TaskListThumbnailWnd",
    "NotifyIconOverflowWindow",
    "TopLevelWindowForOverflowXamlIsland",
    "Xaml_WindowedPopupClass",
    "tooltips_class32",
    "#32768",
    "IME",
    "MSCTFIME UI",
    "TermielleOverlay",
    "TermielleLauncher",
    "TermielleOverview",
    "TermiellePreferences",
    "TermielleWmBorder",
    "TermielleCaelestiaBar",
    "TermielleCaelestiaFrame",
];

/// Built-in process names that should always be ignored by the tiler.
const IGNORED_PROCESSES: &[&str] = &[
    "termielle-app.exe",
    "searchhost.exe",
    "startmenuexperiencehost.exe",
    "shellexperiencehost.exe",
    "textinputhost.exe",
    "lockapp.exe",
    "snippingtool.exe",
    "screenclippinghost.exe",
];

/// Built-in process names that feel much better floating by default.
const FLOATING_PROCESSES: &[&str] = &[
    "calculatorapp.exe",
    "calc.exe",
    "mspaint.exe",
    "taskmgr.exe",
    "regedit.exe",
    "mmc.exe",
    "credentialuibroker.exe",
];

/// Classifies a window using user rules first, then built-in Windows defaults.
pub fn evaluate_rules(desc: &WindowDescriptor, user_rules: &[WindowRule]) -> WindowDisposition {
    // Always protect critical shell & Termielle surfaces first so user rules
    // cannot accidentally tile or cloak the bar/desktop/Start menu.
    if IGNORED_CLASSES.iter().any(|c| eq_ci(&desc.class_name, c))
        || IGNORED_PROCESSES
            .iter()
            .any(|p| eq_ci(&desc.process_name, p))
        || desc.class_name.starts_with("Termielle")
    {
        return WindowDisposition {
            action: RuleAction::Ignore,
            workspace: None,
            special_workspace: None,
        };
    }

    let mut action = None;
    let mut workspace = None;
    let mut special_workspace = None;
    for rule in user_rules {
        if rule.matches(desc) {
            if rule.action.is_some() {
                action = rule.action;
            }
            if rule.workspace.is_some() {
                workspace = rule.workspace;
            }
            if rule.special_workspace.is_some() {
                special_workspace = rule.special_workspace.clone();
            }
        }
    }

    if let Some(action) = action {
        return WindowDisposition {
            action,
            workspace,
            special_workspace,
        };
    }

    // Built-in floating heuristics (non-resizable dialogs, PiP, utilities).
    let title_lower = desc.title.to_ascii_lowercase();
    let pip =
        title_lower.contains("picture-in-picture") || title_lower.contains("picture in picture");
    // A tray icon's flyout belongs to no workspace.
    if desc.popup && desc.topmost && !pip && workspace.is_none() && special_workspace.is_none() {
        return WindowDisposition {
            action: RuleAction::Ignore,
            workspace: None,
            special_workspace: None,
        };
    }
    if desc.is_dialog
        || !desc.resizable
        || desc.popup
        || pip
        || FLOATING_PROCESSES
            .iter()
            .any(|p| eq_ci(&desc.process_name, p))
    {
        return WindowDisposition {
            action: RuleAction::Float,
            workspace,
            special_workspace,
        };
    }

    WindowDisposition {
        action: RuleAction::Tile,
        workspace,
        special_workspace,
    }
}

/// A case-insensitive regex for a Hyprland rule pattern, or `None` for a plain
/// name (or a pattern that doesn't compile), which is compared as text.
/// `full` matches the whole text, as names are; titles match anywhere.
fn regex_of(pat: &str, full: bool) -> Option<regex_lite::Regex> {
    if !pat.contains(['|', '(', ')', '[', ']', '\\', '*', '+', '?', '^', '$']) {
        return None;
    }
    let source = if full {
        format!("(?i)^(?:{pat})$")
    } else {
        format!("(?i){pat}")
    };
    regex_lite::Regex::new(&source).ok()
}

fn eq_ci(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn strip_exe(name: &str) -> &str {
    name.strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".EXE"))
        .unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::Rect;

    #[test]
    fn float_effects_size_center_and_move_resolve_in_the_work_area() {
        let desc = WindowDescriptor {
            process_name: "pavucontrol.exe".into(),
            ..Default::default()
        };
        let rule = |f: fn(&mut WindowRule)| {
            let mut r = WindowRule {
                process: Some("pavucontrol".into()),
                ..Default::default()
            };
            f(&mut r);
            r
        };
        let rules = vec![
            rule(|r| r.size = Some((RuleLen::Percent(60), RuleLen::Percent(50)))),
            rule(|r| r.center = true),
            rule(|r| r.pin = true),
        ];
        let fx = FloatEffects::for_window(&desc, &rules);
        assert!(fx.pin);
        let area = Rect::new(100, 0, 1100, 800);
        assert_eq!(
            fx.place(area, Rect::new(0, 0, 300, 200)),
            Some(Rect::new(300, 200, 900, 600))
        );

        let moved = FloatEffects {
            position: Some((RuleLen::Px(10), RuleLen::Percent(50))),
            ..Default::default()
        };
        assert_eq!(
            moved.place(area, Rect::new(0, 0, 300, 200)),
            Some(Rect::new(110, 400, 410, 600))
        );
        assert_eq!(
            FloatEffects::default().place(area, Rect::new(0, 0, 300, 200)),
            None
        );
        assert_eq!(RuleLen::parse("70%"), Some(RuleLen::Percent(70)));
        assert_eq!(RuleLen::parse("100%-w-2%"), None);
    }

    #[test]
    fn popups_are_never_tiled_unless_a_rule_says_so() {
        let popup = |topmost| WindowDescriptor {
            process_name: "tray.exe".into(),
            resizable: true,
            popup: true,
            topmost,
            ..Default::default()
        };
        let action =
            |desc: &WindowDescriptor, rules: &[WindowRule]| evaluate_rules(desc, rules).action;
        assert_eq!(action(&popup(true), &[]), RuleAction::Ignore);
        assert_eq!(action(&popup(false), &[]), RuleAction::Float);
        let pip = WindowDescriptor {
            title: "Picture-in-Picture".into(),
            ..popup(true)
        };
        assert_eq!(action(&pip, &[]), RuleAction::Float);
        let tile = WindowRule {
            process: Some("tray".into()),
            action: Some(RuleAction::Tile),
            ..Default::default()
        };
        assert_eq!(action(&popup(true), &[tile]), RuleAction::Tile);
    }

    #[test]
    fn hyprland_regex_patterns_match_names_and_titles() {
        let desc = |process: &str, title: &str| WindowDescriptor {
            process_name: process.into(),
            title: title.into(),
            ..Default::default()
        };
        let by_process = |p: &str| WindowRule {
            process: Some(p.into()),
            ..Default::default()
        };
        let by_title = |t: &str| WindowRule {
            title_contains: Some(t.into()),
            ..Default::default()
        };
        let steam = by_process("(steam_app_(default|[0-9]+))|gamescope");
        assert!(steam.matches(&desc("steam_app_570.exe", "")));
        assert!(steam.matches(&desc("Gamescope.exe", "")));
        assert!(
            !steam.matches(&desc("steam.exe", "")),
            "names match in full"
        );
        assert!(
            by_title("Picture(-| )in(-| )[Pp]icture")
                .matches(&desc("firefox.exe", "Firefox - Picture-in-Picture"))
        );
        assert!(
            by_process("code").matches(&desc("Code.exe", "")),
            "plain names keep matching"
        );
        assert!(
            by_title("notes").matches(&desc("x.exe", "My Notes")),
            "plain titles match anywhere"
        );
        assert!(
            by_process("bad(regex").matches(&desc("bad(regex.exe", "")),
            "a broken pattern is plain text"
        );
    }
}
