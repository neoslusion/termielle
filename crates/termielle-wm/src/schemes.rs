//! Built-in Material You 3 color schemes matching official `caelestia-dots/cli`
//! palettes (`caelestia`, `catppuccin-mocha`, `tokyonight`, `gruvbox`, `nord`,
//! `rosepine`, `dracula`, `everforest`).

use crate::dotfiles::ImportedScheme;

/// Metadata and palette for a built-in Caelestia color scheme preset.
#[derive(Clone, Copy, Debug)]
pub struct SchemePreset {
    pub id: &'static str,
    pub label: &'static str,
    pub scheme: ImportedScheme,
}

const fn bgra(r: u8, g: u8, b: u8, a: u8) -> [u8; 4] {
    [b, g, r, a]
}

/// Material's standard error colours, for a theme that names none.
pub const DANGER_DARK: [u8; 4] = bgra(0xff, 0xb4, 0xab, 255);
pub const ON_DANGER_DARK: [u8; 4] = bgra(0x69, 0x00, 0x05, 255);
pub const DANGER_LIGHT: [u8; 4] = bgra(0xba, 0x1a, 0x1a, 255);
pub const ON_DANGER_LIGHT: [u8; 4] = bgra(0xff, 0xff, 0xff, 255);

/// Official `caelestia-dots/cli` default dark palette (deep teal-slate + soft mint/sky accents).
pub const CAELESTIA_DARK: ImportedScheme = ImportedScheme {
    light: false,
    bar_tint: bgra(0x0a, 0x0f, 0x0f, 242),
    surface: bgra(0x13, 0x1b, 0x1a, 244),
    raised: bgra(0x19, 0x21, 0x20, 248),
    border: bgra(0x6d, 0x78, 0x76, 68),
    hover_border: bgra(0x9b, 0xd0, 0xcc, 140),
    primary: bgra(0xdc, 0xe8, 0xe6, 255),
    secondary: bgra(0xa2, 0xad, 0xac, 255),
    accent: bgra(0x9b, 0xd0, 0xcc, 255),
    accent_secondary: bgra(0xd5, 0xef, 0xff, 255),
    selection: bgra(0x25, 0x5b, 0x58, 244),
    on_accent: bgra(0x0d, 0x48, 0x45, 255),
    danger: bgra(0xfa, 0x74, 0x6f, 255),
    on_danger: bgra(0x49, 0x00, 0x06, 255),
};

/// Official `caelestia-dots/caelestia` lavender/rose default Hyprland palette.
pub const CAELESTIA_LAVENDER: ImportedScheme = ImportedScheme {
    light: false,
    bar_tint: bgra(0x13, 0x13, 0x17, 242),
    surface: bgra(0x20, 0x1f, 0x23, 244),
    raised: bgra(0x2a, 0x29, 0x2e, 248),
    border: bgra(0x91, 0x8f, 0x9a, 68),
    hover_border: bgra(0xc2, 0xc1, 0xff, 148),
    primary: bgra(0xe5, 0xe1, 0xe7, 255),
    secondary: bgra(0xc8, 0xc5, 0xd1, 255),
    accent: bgra(0xc2, 0xc1, 0xff, 255),
    accent_secondary: bgra(0xf5, 0xb2, 0xe0, 255),
    selection: bgra(0x41, 0x41, 0x78, 244),
    on_accent: bgra(0x2a, 0x2a, 0x60, 255),
    danger: DANGER_DARK,
    on_danger: ON_DANGER_DARK,
};

/// Light Material You 3 Caelestia palette.
pub const CAELESTIA_LIGHT: ImportedScheme = ImportedScheme {
    light: true,
    bar_tint: bgra(0xf4, 0xf7, 0xf6, 240),
    surface: bgra(0xea, 0xef, 0xee, 244),
    raised: bgra(0xdf, 0xe7, 0xe5, 248),
    border: bgra(0x6d, 0x78, 0x76, 72),
    hover_border: bgra(0x25, 0x5b, 0x58, 136),
    primary: bgra(0x17, 0x1d, 0x1c, 255),
    secondary: bgra(0x43, 0x4b, 0x4a, 255),
    accent: bgra(0x25, 0x68, 0x64, 255),
    accent_secondary: bgra(0x3a, 0x64, 0x80, 255),
    selection: bgra(0xb8, 0xed, 0xe9, 244),
    on_accent: bgra(0xff, 0xff, 0xff, 255),
    danger: DANGER_LIGHT,
    on_danger: ON_DANGER_LIGHT,
};

/// Catppuccin Mocha (mauve + pink accents).
pub const CATPPUCCIN_MOCHA: ImportedScheme = ImportedScheme {
    light: false,
    bar_tint: bgra(0x11, 0x11, 0x1b, 242),
    surface: bgra(0x1e, 0x1e, 0x2e, 244),
    raised: bgra(0x31, 0x32, 0x44, 248),
    border: bgra(0x6c, 0x70, 0x86, 74),
    hover_border: bgra(0xcb, 0xa6, 0xf7, 152),
    primary: bgra(0xcd, 0xd6, 0xf4, 255),
    secondary: bgra(0xa6, 0xad, 0xc8, 255),
    accent: bgra(0xcb, 0xa6, 0xf7, 255),
    accent_secondary: bgra(0xf5, 0xc2, 0xe7, 255),
    selection: bgra(0x45, 0x47, 0x5a, 244),
    on_accent: bgra(0x1e, 0x1e, 0x2e, 255),
    danger: bgra(0xf3, 0x8b, 0xa8, 255),
    on_danger: bgra(0x1e, 0x1e, 0x2e, 255),
};

/// Tokyo Night (storm indigo + electric blue/magenta).
pub const TOKYONIGHT: ImportedScheme = ImportedScheme {
    light: false,
    bar_tint: bgra(0x16, 0x16, 0x1e, 242),
    surface: bgra(0x1a, 0x1b, 0x26, 244),
    raised: bgra(0x24, 0x28, 0x3b, 248),
    border: bgra(0x56, 0x5f, 0x89, 76),
    hover_border: bgra(0x7a, 0xa2, 0xf7, 152),
    primary: bgra(0xc0, 0xca, 0xf5, 255),
    secondary: bgra(0x9a, 0xa5, 0xce, 255),
    accent: bgra(0x7a, 0xa2, 0xf7, 255),
    accent_secondary: bgra(0xbb, 0x9a, 0xf7, 255),
    selection: bgra(0x2e, 0x3c, 0x64, 244),
    on_accent: bgra(0x15, 0x16, 0x1e, 255),
    danger: bgra(0xf7, 0x76, 0x8e, 255),
    on_danger: bgra(0x15, 0x16, 0x1e, 255),
};

/// Gruvbox Dark (warm charcoal + amber/aqua).
pub const GRUVBOX_DARK: ImportedScheme = ImportedScheme {
    light: false,
    bar_tint: bgra(0x1d, 0x20, 0x21, 242),
    surface: bgra(0x28, 0x28, 0x28, 244),
    raised: bgra(0x3c, 0x38, 0x36, 248),
    border: bgra(0x7c, 0x6f, 0x64, 76),
    hover_border: bgra(0xfa, 0xbd, 0x2f, 148),
    primary: bgra(0xeb, 0xdb, 0xb2, 255),
    secondary: bgra(0xbd, 0xae, 0x93, 255),
    accent: bgra(0xfa, 0xbd, 0x2f, 255),
    accent_secondary: bgra(0x8e, 0xc0, 0x7c, 255),
    selection: bgra(0x50, 0x49, 0x45, 244),
    on_accent: bgra(0x28, 0x28, 0x28, 255),
    danger: bgra(0xfb, 0x49, 0x34, 255),
    on_danger: bgra(0x28, 0x28, 0x28, 255),
};

/// Nord (polar night + frost cyan/blue).
pub const NORD: ImportedScheme = ImportedScheme {
    light: false,
    bar_tint: bgra(0x24, 0x29, 0x33, 242),
    surface: bgra(0x2e, 0x34, 0x40, 244),
    raised: bgra(0x3b, 0x42, 0x52, 248),
    border: bgra(0x4c, 0x56, 0x6a, 88),
    hover_border: bgra(0x88, 0xc0, 0xd0, 150),
    primary: bgra(0xec, 0xef, 0xf4, 255),
    secondary: bgra(0xd8, 0xde, 0xe9, 255),
    accent: bgra(0x88, 0xc0, 0xd0, 255),
    accent_secondary: bgra(0x81, 0xa1, 0xc1, 255),
    selection: bgra(0x43, 0x4c, 0x5e, 244),
    on_accent: bgra(0x2e, 0x34, 0x40, 255),
    // Lighter than Nord's own red, which is too dim for text here.
    danger: bgra(0xdd, 0x8f, 0x97, 255),
    on_danger: bgra(0x2e, 0x34, 0x40, 255),
};

/// Rosé Pine (deep plum + rose/iris).
pub const ROSEPINE: ImportedScheme = ImportedScheme {
    light: false,
    bar_tint: bgra(0x19, 0x17, 0x24, 242),
    surface: bgra(0x1f, 0x1d, 0x2e, 244),
    raised: bgra(0x26, 0x23, 0x3a, 248),
    border: bgra(0x6e, 0x6a, 0x86, 74),
    hover_border: bgra(0xeb, 0xbc, 0xba, 150),
    primary: bgra(0xe0, 0xde, 0xf4, 255),
    secondary: bgra(0x90, 0x8c, 0xaa, 255),
    accent: bgra(0xeb, 0xbc, 0xba, 255),
    accent_secondary: bgra(0xc4, 0xa7, 0xe7, 255),
    selection: bgra(0x40, 0x3d, 0x52, 244),
    on_accent: bgra(0x19, 0x17, 0x24, 255),
    danger: bgra(0xeb, 0x6f, 0x92, 255),
    on_danger: bgra(0x19, 0x17, 0x24, 255),
};

/// Dracula (dark violet-slate + purple/pink).
pub const DRACULA: ImportedScheme = ImportedScheme {
    light: false,
    bar_tint: bgra(0x21, 0x22, 0x2c, 242),
    surface: bgra(0x28, 0x2a, 0x36, 244),
    raised: bgra(0x44, 0x47, 0x5a, 248),
    border: bgra(0x62, 0x72, 0xa4, 78),
    hover_border: bgra(0xbd, 0x93, 0xf9, 152),
    primary: bgra(0xf8, 0xf8, 0xf2, 255),
    secondary: bgra(0xbf, 0xbf, 0xbf, 255),
    accent: bgra(0xbd, 0x93, 0xf9, 255),
    accent_secondary: bgra(0xff, 0x79, 0xc6, 255),
    selection: bgra(0x44, 0x47, 0x5a, 244),
    on_accent: bgra(0x21, 0x22, 0x2c, 255),
    danger: bgra(0xff, 0x55, 0x55, 255),
    on_danger: bgra(0x21, 0x22, 0x2c, 255),
};

/// Everforest Dark (moss charcoal + sage green/aqua).
pub const EVERFOREST: ImportedScheme = ImportedScheme {
    light: false,
    bar_tint: bgra(0x23, 0x2a, 0x2e, 242),
    surface: bgra(0x2d, 0x35, 0x3b, 244),
    raised: bgra(0x34, 0x3f, 0x44, 248),
    border: bgra(0x7a, 0x84, 0x78, 76),
    hover_border: bgra(0xa7, 0xc0, 0x80, 150),
    primary: bgra(0xd3, 0xc6, 0xaa, 255),
    secondary: bgra(0x9d, 0xa9, 0xa0, 255),
    accent: bgra(0xa7, 0xc0, 0x80, 255),
    accent_secondary: bgra(0x83, 0xc0, 0x92, 255),
    selection: bgra(0x42, 0x50, 0x47, 244),
    on_accent: bgra(0x23, 0x2a, 0x2e, 255),
    danger: bgra(0xe6, 0x7e, 0x80, 255),
    on_danger: bgra(0x23, 0x2a, 0x2e, 255),
};

/// macOS Dark Glass (Sequoia/Tahoe cool charcoal + Apple system blue).
pub const MACOS_DARK: ImportedScheme = ImportedScheme {
    light: false,
    bar_tint: bgra(0x1c, 0x1c, 0x1e, 232),
    surface: bgra(0x26, 0x26, 0x29, 238),
    raised: bgra(0x32, 0x32, 0x36, 244),
    border: bgra(0xff, 0xff, 0xff, 44),
    hover_border: bgra(0x0a, 0x84, 0xff, 160),
    primary: bgra(0xf5, 0xf5, 0xf7, 255),
    secondary: bgra(0xae, 0xae, 0xb2, 255),
    accent: bgra(0x0a, 0x84, 0xff, 255),
    accent_secondary: bgra(0x64, 0xd2, 0xff, 255),
    selection: bgra(0x1f, 0x3a, 0x5f, 240),
    on_accent: bgra(0xff, 0xff, 0xff, 255),
    danger: bgra(0xff, 0x45, 0x3a, 255),
    on_danger: bgra(0x1c, 0x1c, 0x1e, 255),
};

/// macOS Light Glass (frosted silver-white + Apple system blue).
pub const MACOS_LIGHT: ImportedScheme = ImportedScheme {
    light: true,
    bar_tint: bgra(0xf2, 0xf2, 0xf7, 236),
    surface: bgra(0xff, 0xff, 0xff, 240),
    raised: bgra(0xe5, 0xe5, 0xea, 246),
    border: bgra(0x00, 0x00, 0x00, 32),
    hover_border: bgra(0x00, 0x7a, 0xff, 148),
    primary: bgra(0x1c, 0x1c, 0x1e, 255),
    secondary: bgra(0x63, 0x63, 0x66, 255),
    accent: bgra(0x00, 0x7a, 0xff, 255),
    accent_secondary: bgra(0x5a, 0xc8, 0xfa, 255),
    selection: bgra(0xd6, 0xe9, 0xff, 244),
    on_accent: bgra(0xff, 0xff, 0xff, 255),
    danger: bgra(0xd7, 0x00, 0x15, 255),
    on_danger: bgra(0xff, 0xff, 0xff, 255),
};

pub const PRESETS: &[SchemePreset] = &[
    SchemePreset {
        id: "caelestia",
        label: "Caelestia Dark",
        scheme: CAELESTIA_DARK,
    },
    SchemePreset {
        id: "caelestia-lavender",
        label: "Caelestia Lavender",
        scheme: CAELESTIA_LAVENDER,
    },
    SchemePreset {
        id: "caelestia-light",
        label: "Caelestia Light",
        scheme: CAELESTIA_LIGHT,
    },
    SchemePreset {
        id: "catppuccin-mocha",
        label: "Catppuccin Mocha",
        scheme: CATPPUCCIN_MOCHA,
    },
    SchemePreset {
        id: "tokyonight",
        label: "Tokyo Night",
        scheme: TOKYONIGHT,
    },
    SchemePreset {
        id: "gruvbox",
        label: "Gruvbox Dark",
        scheme: GRUVBOX_DARK,
    },
    SchemePreset {
        id: "nord",
        label: "Nord",
        scheme: NORD,
    },
    SchemePreset {
        id: "rosepine",
        label: "Rosé Pine",
        scheme: ROSEPINE,
    },
    SchemePreset {
        id: "dracula",
        label: "Dracula",
        scheme: DRACULA,
    },
    SchemePreset {
        id: "everforest",
        label: "Everforest Dark",
        scheme: EVERFOREST,
    },
    SchemePreset {
        id: "macos-dark",
        label: "macOS Dark",
        scheme: MACOS_DARK,
    },
    SchemePreset {
        id: "macos-light",
        label: "macOS Light",
        scheme: MACOS_LIGHT,
    },
];

/// Looks up a built-in Caelestia scheme preset by name (case-insensitive, supports common aliases).
pub fn find_preset(name: &str) -> Option<&'static SchemePreset> {
    let norm = name.trim().to_ascii_lowercase().replace(['_', ' '], "-");
    let canonical = match norm.as_str() {
        "default" | "caelestia-dark" | "caelestia" => "caelestia",
        "lavender" | "caelestia-lavender" => "caelestia-lavender",
        "light" | "caelestia-light" => "caelestia-light",
        "catppuccin" | "mocha" | "catppuccin-mocha" => "catppuccin-mocha",
        "tokyo" | "tokyo-night" | "tokyonight" => "tokyonight",
        "gruvbox" | "gruvbox-dark" => "gruvbox",
        "nord" => "nord",
        "rose-pine" | "rosepine" => "rosepine",
        "dracula" => "dracula",
        "everforest" | "everforest-dark" => "everforest",
        "macos" | "macos-dark" | "sequoia" | "liquid-glass" => "macos-dark",
        "macos-light" | "tahoe-light" => "macos-light",
        other => other,
    };
    PRESETS.iter().find(|p| p.id == canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_builtin_caelestia_schemes_and_aliases() {
        assert_eq!(find_preset("caelestia").unwrap().id, "caelestia");
        assert_eq!(find_preset("catppuccin").unwrap().id, "catppuccin-mocha");
        assert_eq!(find_preset("Tokyo Night").unwrap().id, "tokyonight");
        assert_eq!(find_preset("rose_pine").unwrap().id, "rosepine");
        assert!(find_preset("nonexistent").is_none());
    }
}
