//! The fonts `shell.json` `appearance.font` asks for, as the text styles the
//! shell draws with.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One way to draw text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FontStyle {
    pub family: String,
    /// In logical pixels.
    pub size: f32,
    pub weight: u16,
    pub italic: bool,
    /// Further axes of a variable font, such as `ROND`.
    pub axes: BTreeMap<String, f32>,
}

/// Every text style of the shell. The names are the shell's own; each is one
/// of Caelestia's.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Fonts {
    /// `label.small`
    pub caption: FontStyle,
    /// `label.small` in the weight of `label.medium`
    pub caption_strong: FontStyle,
    /// `body.small`
    pub body: FontStyle,
    /// `label.medium`
    pub body_strong: FontStyle,
    /// `body.medium`
    pub title: FontStyle,
    /// `title.small`
    pub title_strong: FontStyle,
    /// `title.large`
    pub large: FontStyle,
    /// `headline.large`
    pub hero: FontStyle,
    /// The family of the clocks.
    pub clock: String,
    /// The family of the bar's workspace labels.
    pub workspaces: String,
}

impl Fonts {
    /// Reads `appearance.font`; what it leaves out has Caelestia's default.
    pub fn read(font: &Value) -> Self {
        let number = |value: Option<&Value>, default: f32, low: f32, high: f32| {
            let value = value.and_then(Value::as_f64).map_or(default, |v| v as f32);
            value.clamp(low, high)
        };
        let name = |value: Option<&Value>, default: &str| {
            let value = value.and_then(Value::as_str).map(str::trim);
            value
                .filter(|v| !v.is_empty())
                .unwrap_or(default)
                .to_owned()
        };
        let scale = number(font.get("scale"), 1.0, 0.5, 2.0);
        let style = |group: &str, step: &str, size: f32, weight: f32| {
            let group = font.get(group);
            let step = group.and_then(|g| g.get(step));
            let of = |key: &str| step.and_then(|s| s.get(key));
            let family = name(group.and_then(|g| g.get("family")), "GoogleSansFlex");
            let axes = match of("vaxes").and_then(Value::as_object) {
                Some(axes) => axes
                    .iter()
                    .filter(|(tag, _)| tag.len() == 4 && tag.is_ascii())
                    .filter_map(|(tag, v)| Some((tag.clone(), v.as_f64()? as f32)))
                    .collect(),
                None => BTreeMap::from([("ROND".to_owned(), 25.0)]),
            };
            FontStyle {
                family: name(of("family"), &family),
                size: number(of("size"), size, 6.0, 96.0) * scale,
                weight: number(of("weight"), weight, 1.0, 999.0) as u16,
                italic: of("italic").and_then(Value::as_bool).unwrap_or(false),
                axes,
            }
        };
        let caption = style("label", "small", 11.0, 400.0);
        let body_strong = style("label", "medium", 12.0, 500.0);
        Self {
            caption_strong: FontStyle {
                weight: body_strong.weight,
                ..caption.clone()
            },
            caption,
            body: style("body", "small", 12.0, 400.0),
            body_strong,
            title: style("body", "medium", 14.0, 400.0),
            title_strong: style("title", "small", 14.0, 500.0),
            large: style("title", "large", 22.0, 500.0),
            hero: style("headline", "large", 32.0, 500.0),
            clock: name(font.get("clock"), "Rubik"),
            workspaces: name(font.get("workspaces"), "Rubik"),
        }
    }
}
