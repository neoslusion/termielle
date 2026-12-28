//! Lightweight parser for Windows toast XML payloads (adapted from Smooth).

/// Sender avatar extracted from `<image placement="appLogoOverride" .../>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToastFace {
    pub path: String,
    pub round: bool,
}

/// Extracts visible `<text>` lines from the `<visual>` section of a toast payload.
pub fn parse_lines(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = &xml[..xml.find("</visual").unwrap_or(xml.len())];
    while let Some(i) = rest.find("<text") {
        rest = &rest[i + 5..];
        let Some(end) = end_of_tag(rest) else {
            break;
        };
        let (tag, after) = (&rest[..end], &rest[end + 1..]);
        rest = after;
        if tag.ends_with('/') || (!tag.is_empty() && !tag.starts_with(char::is_whitespace)) {
            continue;
        }
        let Some(n) = after.find("</text") else {
            break;
        };
        let raw = after[..n].trim();
        let words = match raw
            .strip_prefix("<![CDATA[")
            .and_then(|t| t.strip_suffix("]]>"))
        {
            Some(inner) => inner.trim().to_string(),
            None => unescape(raw).trim().to_string(),
        };
        rest = &after[n..];
        if !words.is_empty() {
            out.push(words.replace("\r\n", "\n"));
        }
    }
    out
}

/// Extracts a local avatar file path from `appLogoOverride`, if present.
pub fn parse_face(xml: &str) -> Option<ToastFace> {
    let mut rest = xml;
    while let Some(i) = rest.find("<image") {
        rest = &rest[i + 6..];
        let end = end_of_tag(rest)?;
        let tag = &rest[..end];
        rest = &rest[end + 1..];
        if attr(tag, "placement").is_some_and(|p| p.eq_ignore_ascii_case("appLogoOverride")) {
            let path = local_file(&attr(tag, "src")?)?;
            let round = attr(tag, "hint-crop").is_some_and(|c| c.eq_ignore_ascii_case("circle"));
            return Some(ToastFace { path, round });
        }
    }
    None
}

/// Extracts a safe protocol URL from `<toast activationType="protocol" launch="...">`.
/// Rejects `file:`, `shell:`, and bare filesystem paths.
pub fn parse_link(xml: &str) -> Option<String> {
    let rest = &xml[xml.find("<toast")? + 6..];
    let tag = &rest[..end_of_tag(rest)?];
    if !tag.starts_with(char::is_whitespace)
        || !attr(tag, "activationType")?.eq_ignore_ascii_case("protocol")
    {
        return None;
    }
    attr(tag, "launch").filter(|l| is_safe_protocol(l))
}

fn is_safe_protocol(s: &str) -> bool {
    let Some((scheme, _)) = s.split_once(':') else {
        return false;
    };
    let valid_scheme = scheme.len() > 1
        && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    valid_scheme
        && !["file", "shell"]
            .iter()
            .any(|blocked| scheme.eq_ignore_ascii_case(blocked))
}

fn end_of_tag(s: &str) -> Option<usize> {
    let mut quote = None;
    s.char_indices().find_map(|(i, c)| {
        match (quote, c) {
            (None, '>') => return Some(i),
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), _) if q == c => quote = None,
            _ => {}
        }
        None
    })
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let mut at = 0;
    loop {
        let i = at + tag[at..].find(name)?;
        at = i + name.len();
        let Some(v) = tag[at..]
            .trim_start()
            .strip_prefix('=')
            .map(str::trim_start)
        else {
            continue;
        };
        if i > 0 && !tag[..i].ends_with(char::is_whitespace) {
            continue;
        }
        let q = v.chars().next().filter(|c| matches!(c, '"' | '\''))?;
        let v = &v[1..];
        return Some(unescape(&v[..v.find(q)?]));
    }
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest.find(';').unwrap_or(0);
        let ch = match rest.get(1..end).unwrap_or("") {
            "quot" => Some('"'),
            "apos" => Some('\''),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            n => n
                .strip_prefix('#')
                .and_then(|n| {
                    n.strip_prefix(['x', 'X']).map_or_else(
                        || n.parse::<u32>().ok(),
                        |h| u32::from_str_radix(h, 16).ok(),
                    )
                })
                .and_then(char::from_u32),
        };
        out.push(ch.unwrap_or('&'));
        rest = &rest[if ch.is_some() { end + 1 } else { 1 }..];
    }
    out + rest
}

fn local_file(src: &str) -> Option<String> {
    let path = match src.get(..5) {
        Some(prefix) if prefix.eq_ignore_ascii_case("file:") => {
            percent_decode(src[5..].trim_start_matches('/'))
        }
        _ => src.to_string(),
    };
    let path = path.replace('/', "\\");
    let b = path.as_bytes();
    (b.len() > 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\').then_some(path)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(hex) = s.get(i + 1..i + 3)
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_text_lines_with_cdata_and_entities() {
        let xml = r#"<toast><visual><binding template="ToastGeneric"><text>A &amp; B</text><text><![CDATA[Line 1
Line 2]]></text><text>   </text><text>&#x2764; &lt;ok&gt;</text></binding></visual><actions><text>Ignored</text></actions></toast>"#;
        assert_eq!(
            parse_lines(xml),
            vec!["A & B", "Line 1\nLine 2", "\u{2764} <ok>"]
        );
    }

    #[test]
    fn parses_round_and_square_local_avatars() {
        let round = r#"<toast><visual><binding><image placement="appLogoOverride" hint-crop="circle" src="file:///C:/Users/me/My%20Pic.png"/></binding></visual></toast>"#;
        assert_eq!(
            parse_face(round),
            Some(ToastFace {
                path: r"C:\Users\me\My Pic.png".into(),
                round: true,
            })
        );
        let square = r#"<toast><visual><binding><image placement="appLogoOverride" src="C:\img\a.jpg"/></binding></visual></toast>"#;
        assert_eq!(
            parse_face(square),
            Some(ToastFace {
                path: r"C:\img\a.jpg".into(),
                round: false,
            })
        );
        let remote = r#"<toast><visual><binding><image placement="appLogoOverride" src="https://example.com/a.png"/></binding></visual></toast>"#;
        assert_eq!(parse_face(remote), None);
    }

    #[test]
    fn allows_safe_protocol_links_and_blocks_dangerous_schemes() {
        assert_eq!(
            parse_link(
                r#"<toast activationType="protocol" launch="https://example.com/a?x=1&amp;y=2"></toast>"#
            ),
            Some("https://example.com/a?x=1&y=2".into())
        );
        assert_eq!(
            parse_link(r#"<toast activationType="protocol" launch="ms-settings:sound"></toast>"#),
            Some("ms-settings:sound".into())
        );
        assert_eq!(
            parse_link(
                r#"<toast activationType="protocol" launch="file:///C:/Windows/System32/cmd.exe"></toast>"#
            ),
            None
        );
        assert_eq!(
            parse_link(r#"<toast activationType="protocol" launch="shell:AppsFolder"></toast>"#),
            None
        );
        assert_eq!(
            parse_link(
                r#"<toast activationType="protocol" launch="C:\Windows\notepad.exe"></toast>"#
            ),
            None
        );
    }
}
