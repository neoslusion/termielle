//! Finds the installed font a dotfile means. Font names differ in spacing
//! between systems ("JetBrains Mono NF" is "JetBrainsMono NF" on Windows), and
//! GDI quietly picks some other font for a name it does not know.

use windows::Win32::Foundation::LPARAM;
use windows::Win32::Graphics::Gdi::{
    DEFAULT_CHARSET, EnumFontFamiliesExW, GetDC, LOGFONTW, ReleaseDC, TEXTMETRICW,
};

/// The shell's text sizes, in dp. Each names a text style; the fonts of the
/// dotfiles bring their own sizes for them.
pub(crate) const CAPTION: i32 = 11;
pub(crate) const BODY: i32 = 12;
pub(crate) const TITLE: i32 = 14;
pub(crate) const LARGE: i32 = 20;
pub(crate) const HERO: i32 = 32;

/// The installed family `wanted` stands for.
pub(crate) fn installed_family(wanted: &str) -> Option<String> {
    let mut families: Vec<String> = Vec::new();
    let every = LOGFONTW {
        lfCharSet: DEFAULT_CHARSET,
        ..Default::default()
    };
    unsafe {
        let dc = GetDC(None);
        if dc.is_invalid() {
            return None;
        }
        EnumFontFamiliesExW(
            dc,
            &raw const every,
            Some(collect),
            LPARAM(&raw mut families as isize),
            0,
        );
        ReleaseDC(None, dc);
    }
    best_match(wanted, families)
}

unsafe extern "system" fn collect(
    font: *const LOGFONTW,
    _: *const TEXTMETRICW,
    _: u32,
    families: LPARAM,
) -> i32 {
    // Safety: `families` is the vector `installed_family` lends for the call.
    let (font, families) = unsafe { (&*font, &mut *(families.0 as *mut Vec<String>)) };
    let name = &font.lfFaceName;
    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    families.push(String::from_utf16_lossy(&name[..len]));
    1
}

pub(super) fn best_match(wanted: &str, families: Vec<String>) -> Option<String> {
    let plain = |name: &str| {
        let name: String = name
            .chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect();
        // Nerd Fonts use the long and the short form for the same font.
        name.replace("nerdfont", "nf")
    };
    let wanted_plain = plain(wanted);
    let mut close = None;
    for family in families {
        if family.eq_ignore_ascii_case(wanted) {
            return Some(family);
        }
        // `@` marks the sideways form for vertical text.
        if close.is_none() && !family.starts_with('@') && plain(&family) == wanted_plain {
            close = Some(family);
        }
    }
    close
}

#[cfg(test)]
mod tests {
    use super::best_match;

    #[test]
    fn a_font_is_found_despite_its_spacing() {
        let find = |wanted| {
            let families = [
                "@JetBrainsMono NF",
                "JetBrainsMono NFP",
                "JetBrainsMono NF",
                "Arial",
            ];
            best_match(wanted, families.map(str::to_owned).to_vec())
        };
        assert_eq!(find("JetBrains Mono NF").unwrap(), "JetBrainsMono NF");
        assert_eq!(find("JetBrainsMono Nerd Font").unwrap(), "JetBrainsMono NF");
        assert_eq!(find("arial").unwrap(), "Arial");
        assert_eq!(find("Comic Mono"), None);
    }
}
