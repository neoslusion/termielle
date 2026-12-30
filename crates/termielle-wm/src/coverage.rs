//! Which dotfile lines Termielle uses, and why it leaves the others.

use std::collections::HashMap;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

/// Why a line is not used. Reports list the groups in this order.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum Group {
    /// Can work on Windows, but isn't built.
    Yet,
    /// Windows has its own setting for it.
    Windows,
    /// Can't work, or means nothing, on Windows.
    Cannot,
    /// Not an option Hyprland or Caelestia has, or a value that can't be read.
    Unknown,
}

/// The group a line falls in, and the reason when there is more to say.
pub type Skip = (Group, String);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SkippedLine {
    pub file: String,
    /// 0 when the file has no useful line numbers (JSON, Lua).
    pub line: usize,
    pub text: String,
    pub group: Group,
    pub reason: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Coverage {
    pub used: usize,
    pub skipped: Vec<SkippedLine>,
}

impl Coverage {
    pub(crate) fn add(&mut self, line: usize, text: String, skip: Option<Skip>) {
        match skip {
            None => self.used += 1,
            Some((group, reason)) => self.skipped.push(SkippedLine {
                file: String::new(),
                line,
                text,
                group,
                reason,
            }),
        }
    }

    /// Names the file of the lines added since the last call.
    pub(crate) fn set_file(&mut self, file: &str) {
        for s in self.skipped.iter_mut().filter(|s| s.file.is_empty()) {
            file.clone_into(&mut s.file);
        }
    }

    pub(crate) fn extend(&mut self, other: Self) {
        self.used += other.used;
        self.skipped.extend(other.skipped);
    }
}

struct OptionInfo {
    /// `None`: the importer reads it.
    group: Option<Group>,
    reason: &'static str,
    /// The value that asks for what Termielle already does.
    already: Option<&'static str>,
}

type Table = HashMap<&'static str, OptionInfo>;

static HYPRLAND: LazyLock<Table> = LazyLock::new(|| read(include_str!("hyprland_options.txt")));
static CAELESTIA: LazyLock<Table> = LazyLock::new(|| read(include_str!("caelestia_options.txt")));

fn read(text: &'static str) -> Table {
    let mut table = Table::new();
    let (mut group, mut reason) = (None, "");
    for line in text
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        if let Some(head) = line.strip_prefix('@') {
            let (name, why) = head.split_once(' ').unwrap_or((head, ""));
            group = match name {
                "yet" => Some(Group::Yet),
                "windows" => Some(Group::Windows),
                "cannot" => Some(Group::Cannot),
                _ => None,
            };
            reason = why;
            continue;
        }
        let (name, already) = match line.split_once(" =") {
            Some((name, value)) => (name, Some(value)),
            None => (line, None),
        };
        table.insert(
            name,
            OptionInfo {
                group,
                reason,
                already,
            },
        );
    }
    table
}

/// What becomes of a Hyprland option (`misc:vrr`) or keyword (`monitor`) the
/// importer has no code for.
pub(crate) fn hyprland_option(name: &str, value: &str) -> Option<Skip> {
    let section = name.split(':').next().unwrap_or(name);
    if section == "plugin" {
        return Some((Group::Cannot, "plugins are Linux libraries".to_owned()));
    }
    // Blocks such as `device { ... }` are listed by their name alone.
    let Some(info) = HYPRLAND.get(name).or_else(|| match section {
        "device" | "monitorv2" => HYPRLAND.get(section),
        _ => None,
    }) else {
        return Some((
            Group::Unknown,
            "Hyprland 0.57 has no such option".to_owned(),
        ));
    };
    let value = match value.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => "1".to_owned(),
        "false" | "no" | "off" => "0".to_owned(),
        other => other.to_owned(),
    };
    if info.already == Some(value.as_str()) {
        return None;
    }
    info.group.map(|g| (g, info.reason.to_owned()))
}

/// Sorts every setting in Caelestia's `shell.json`.
pub(crate) fn caelestia_shell(root: &serde_json::Value) -> Coverage {
    let mut out = Coverage::default();
    walk(root, "", &mut out);
    out.set_file("shell.json");
    out
}

fn walk(value: &serde_json::Value, path: &str, out: &mut Coverage) {
    if let Some(info) = CAELESTIA.get(path) {
        let text = value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned);
        let already = info.already == Some(text.as_str());
        // A listed name covers all that is under it, such as every font size.
        out.add(
            0,
            path.to_owned(),
            info.group
                .filter(|_| !already)
                .map(|g| (g, info.reason.to_owned())),
        );
    } else if let Some(object) = value.as_object() {
        for (key, value) in object {
            let path = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            walk(value, &path, out);
        }
    } else {
        let reason = "Caelestia has no such option".to_owned();
        out.add(0, path.to_owned(), Some((Group::Unknown, reason)));
    }
}
