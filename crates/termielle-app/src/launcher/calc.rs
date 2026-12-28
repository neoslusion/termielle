//! Arithmetic for the launcher: typing `12*3+4` shows `= 40` as the first
//! result. Pure: a recursive-descent parser over `+ - * / % ^`, parentheses
//! and unary signs, with `x`, `×` and `÷` accepted as operators.

/// Evaluates `text` when it looks like a calculation, otherwise `None`.
/// A plain number (`42`, `-5`) is not a calculation, so app names and
/// numeric searches keep their normal results. Division by zero and other
/// non-finite results are `None` too.
pub(crate) fn evaluate(text: &str) -> Option<f64> {
    let text = text.trim();
    if !looks_like_calculation(text) {
        return None;
    }
    let mut parser = Parser {
        chars: text.chars().filter(|c| !c.is_whitespace()).collect(),
        at: 0,
        depth: 0,
    };
    let value = parser.expression()?;
    (parser.at == parser.chars.len() && value.is_finite()).then_some(value)
}

/// The result as shown and copied: integers without a fraction, other values
/// rounded to at most ten decimals with trailing zeros trimmed.
pub(crate) fn format(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        return format!("{}", value as i64);
    }
    if value.abs() >= 1e15 || value.abs() < 1e-10 {
        return format!("{value:e}");
    }
    let text = format!("{value:.10}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn is_operator(c: char) -> bool {
    matches!(c, '+' | '-' | '*' | '/' | '%' | '^' | 'x' | 'X' | '×' | '÷')
}

fn looks_like_calculation(text: &str) -> bool {
    let allowed = text.chars().all(|c| {
        c.is_ascii_digit()
            || c.is_whitespace()
            || c == '.'
            || c == '('
            || c == ')'
            || is_operator(c)
    });
    let has_digit = text.chars().any(|c| c.is_ascii_digit());
    // A binary operator or a bracket, not just a leading sign.
    let has_operation = text
        .char_indices()
        .any(|(i, c)| c == '(' || (is_operator(c) && i > 0));
    allowed && has_digit && has_operation
}

const MAX_DEPTH: usize = 64;

struct Parser {
    chars: Vec<char>,
    at: usize,
    depth: usize,
}

impl Parser {
    fn nested(&mut self, parse: impl FnOnce(&mut Self) -> Option<f64>) -> Option<f64> {
        if self.depth >= MAX_DEPTH {
            return None;
        }
        self.depth += 1;
        let result = parse(self);
        self.depth -= 1;
        result
    }
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn expression(&mut self) -> Option<f64> {
        let mut value = self.term()?;
        while let Some(c @ ('+' | '-')) = self.peek() {
            self.at += 1;
            let rhs = self.term()?;
            value = if c == '+' { value + rhs } else { value - rhs };
        }
        Some(value)
    }

    fn term(&mut self) -> Option<f64> {
        let mut value = self.unary()?;
        while let Some(c @ ('*' | '/' | '%' | 'x' | 'X' | '×' | '÷')) = self.peek() {
            self.at += 1;
            let rhs = self.unary()?;
            value = match c {
                '/' | '÷' if rhs == 0.0 => return None,
                '/' | '÷' => value / rhs,
                '%' if rhs == 0.0 => return None,
                '%' => value % rhs,
                _ => value * rhs,
            };
        }
        Some(value)
    }

    /// A sign binds looser than `^`, so `-2^2` is -(2^2) = -4.
    fn unary(&mut self) -> Option<f64> {
        match self.peek()? {
            '-' => {
                self.at += 1;
                Some(-self.nested(Self::unary)?)
            }
            '+' => {
                self.at += 1;
                self.nested(Self::unary)
            }
            _ => self.power(),
        }
    }

    /// `^` binds tighter than `*` and is right-associative: `2^3^2` = 2^9.
    /// The exponent may carry a sign: `2^-1` = 0.5.
    fn power(&mut self) -> Option<f64> {
        let base = self.primary()?;
        if self.peek() == Some('^') {
            self.at += 1;
            let exponent = self.nested(Self::unary)?;
            return Some(base.powf(exponent));
        }
        Some(base)
    }

    fn primary(&mut self) -> Option<f64> {
        if self.peek()? == '(' {
            self.at += 1;
            let value = self.nested(Self::expression)?;
            if self.peek()? != ')' {
                return None;
            }
            self.at += 1;
            return Some(value);
        }
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit() || c == '.') {
            self.at += 1;
        }
        let number: String = self.chars[start..self.at].iter().collect();
        number.parse().ok()
    }
}

/// A smart unit, base, color, or timestamp conversion for the launcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Conversion {
    pub(crate) display: String,
    pub(crate) copy_value: String,
    pub(crate) subtitle: String,
}

/// Attempts smart conversions when `text` is a hex/binary literal, hex color,
/// Unix timestamp, or `<value> <from> to|in <to>` unit expression.
pub(crate) fn convert(text: &str) -> Option<Conversion> {
    let raw = text.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(c) = convert_color(raw) {
        return Some(c);
    }
    if let Some(c) = convert_radix(raw) {
        return Some(c);
    }
    if let Some(c) = convert_units(raw) {
        return Some(c);
    }
    convert_timestamp(raw)
}

fn convert_color(raw: &str) -> Option<Conversion> {
    let hex = raw.strip_prefix('#')?;
    let (r, g, b) = if hex.len() == 6 && hex.bytes().all(|c| c.is_ascii_hexdigit()) {
        (
            u8::from_str_radix(&hex[0..2], 16).ok()?,
            u8::from_str_radix(&hex[2..4], 16).ok()?,
            u8::from_str_radix(&hex[4..6], 16).ok()?,
        )
    } else if hex.len() == 3 && hex.bytes().all(|c| c.is_ascii_hexdigit()) {
        let d = |i| u8::from_str_radix(&hex[i..i + 1], 16).ok().map(|v| v * 17);
        (d(0)?, d(1)?, d(2)?)
    } else {
        return None;
    };
    let (h, s, l) = rgb_to_hsl(r, g, b);
    let rgb = format!("rgb({r}, {g}, {b})");
    Some(Conversion {
        display: format!("{rgb} · hsl({h}, {s}%, {l}%)"),
        copy_value: rgb,
        subtitle: format!("Color #{}", hex.to_ascii_uppercase()),
    })
}

fn rgb_to_hsl(r: u8, g: u8, b: u8) -> (u16, u8, u8) {
    let rf = f32::from(r) / 255.0;
    let gf = f32::from(g) / 255.0;
    let bf = f32::from(b) / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let d = max - min;
    let l = (max + min) * 0.5;
    let (h, s) = if d <= f32::EPSILON {
        (0.0, 0.0)
    } else {
        let s = d / (1.0 - (2.0 * l - 1.0).abs());
        let h = if (max - rf).abs() <= f32::EPSILON {
            ((gf - bf) / d).rem_euclid(6.0)
        } else if (max - gf).abs() <= f32::EPSILON {
            (bf - rf) / d + 2.0
        } else {
            (rf - gf) / d + 4.0
        } * 60.0;
        (h, s)
    };
    (
        h.round() as u16 % 360,
        (s * 100.0).round() as u8,
        (l * 100.0).round() as u8,
    )
}

fn convert_radix(raw: &str) -> Option<Conversion> {
    let lower = raw.to_ascii_lowercase();
    if let Some(hex) = lower.strip_prefix("0x") {
        let clean: String = hex.chars().filter(|&c| c != '_').collect();
        let n = u64::from_str_radix(&clean, 16).ok()?;
        let dec = n.to_string();
        return Some(Conversion {
            display: format!("{dec} (0b{n:b})"),
            copy_value: dec,
            subtitle: format!("Hex 0x{}", clean.to_ascii_uppercase()),
        });
    }
    if let Some(bin) = lower.strip_prefix("0b") {
        let clean: String = bin.chars().filter(|&c| c != '_').collect();
        let n = u64::from_str_radix(&clean, 2).ok()?;
        let dec = n.to_string();
        return Some(Conversion {
            display: format!("{dec} (0x{n:X})"),
            copy_value: dec,
            subtitle: format!("Binary 0b{clean}"),
        });
    }
    let parts: Vec<&str> = lower.split_whitespace().collect();
    if parts.len() == 3 && (parts[1] == "to" || parts[1] == "in") {
        let n: u64 = parts[0].parse().ok()?;
        match parts[2] {
            "hex" => {
                let hex = format!("0x{n:X}");
                return Some(Conversion {
                    display: hex.clone(),
                    copy_value: hex,
                    subtitle: format!("Decimal {n} to hexadecimal"),
                });
            }
            "bin" | "binary" => {
                let bin = format!("0b{n:b}");
                return Some(Conversion {
                    display: bin.clone(),
                    copy_value: bin,
                    subtitle: format!("Decimal {n} to binary"),
                });
            }
            _ => {}
        }
    }
    None
}

fn convert_timestamp(raw: &str) -> Option<Conversion> {
    if !raw.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let secs: i64 = match raw.len() {
        10 => raw.parse().ok()?,
        13 => raw.parse::<i64>().ok()? / 1000,
        _ => return None,
    };
    if !(946_684_800..=4_102_444_800).contains(&secs) {
        return None;
    }
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    let formatted = format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02} UTC");
    Some(Conversion {
        display: formatted.clone(),
        copy_value: formatted,
        subtitle: "Unix timestamp".to_owned(),
    })
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

fn convert_units(raw: &str) -> Option<Conversion> {
    let lower = raw.to_ascii_lowercase();
    let (left, to_raw) = lower
        .split_once(" to ")
        .or_else(|| lower.split_once(" in "))?;
    let to_unit = to_raw.trim();
    let left = left.trim();
    let split = left
        .find(|c: char| !c.is_ascii_digit() && c != '.' && c != '-' && c != '+')
        .unwrap_or(left.len());
    let num_str = left[..split].trim();
    let from_unit = left[split..].trim();
    if num_str.is_empty() || from_unit.is_empty() || to_unit.is_empty() {
        return None;
    }
    let val: f64 = num_str.parse().ok()?;
    let (result, canon_to) = convert_temperature(val, from_unit, to_unit)
        .or_else(|| convert_factor(val, from_unit, to_unit, length_factor))
        .or_else(|| convert_factor(val, from_unit, to_unit, mass_factor))
        .or_else(|| convert_factor(val, from_unit, to_unit, data_factor))
        .or_else(|| convert_factor(val, from_unit, to_unit, css_factor))?;
    if !result.is_finite() {
        return None;
    }
    let num_out = format_compact(result);
    Some(Conversion {
        display: format!("{num_out} {canon_to}"),
        copy_value: num_out,
        subtitle: format!("{val} {from_unit} → {canon_to}"),
    })
}

fn format_compact(v: f64) -> String {
    if v.fract().abs() < 1e-9 && v.abs() < 1e15 {
        return format!("{}", v.round() as i64);
    }
    let text = format!("{v:.4}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

fn convert_factor(
    val: f64,
    from: &str,
    to: &str,
    table: fn(&str) -> Option<(f64, &'static str)>,
) -> Option<(f64, &'static str)> {
    let (f_from, _) = table(from)?;
    let (f_to, name_to) = table(to)?;
    Some((val * f_from / f_to, name_to))
}

fn length_factor(u: &str) -> Option<(f64, &'static str)> {
    Some(match u {
        "mm" => (0.001, "mm"),
        "cm" => (0.01, "cm"),
        "m" => (1.0, "m"),
        "km" => (1000.0, "km"),
        "in" | "inch" | "inches" => (0.0254, "in"),
        "ft" | "foot" | "feet" => (0.3048, "ft"),
        "yd" | "yard" | "yards" => (0.9144, "yd"),
        "mi" | "mile" | "miles" => (1609.344, "mi"),
        _ => return None,
    })
}

fn mass_factor(u: &str) -> Option<(f64, &'static str)> {
    Some(match u {
        "mg" => (0.000_001, "mg"),
        "g" => (0.001, "g"),
        "kg" => (1.0, "kg"),
        "oz" => (0.028_349_523_125, "oz"),
        "lb" | "lbs" => (0.453_592_37, "lb"),
        _ => return None,
    })
}

fn data_factor(u: &str) -> Option<(f64, &'static str)> {
    Some(match u {
        "b" | "byte" | "bytes" => (1.0, "B"),
        "kb" => (1024.0, "KB"),
        "mb" => (1024.0 * 1024.0, "MB"),
        "gb" => (1024.0 * 1024.0 * 1024.0, "GB"),
        "tb" => (1024.0 * 1024.0 * 1024.0 * 1024.0, "TB"),
        _ => return None,
    })
}

fn css_factor(u: &str) -> Option<(f64, &'static str)> {
    Some(match u {
        "px" => (1.0, "px"),
        "rem" | "em" => (16.0, "rem"),
        "pt" => (96.0 / 72.0, "pt"),
        _ => return None,
    })
}

fn convert_temperature(val: f64, from: &str, to: &str) -> Option<(f64, &'static str)> {
    let celsius = match from {
        "c" | "°c" => val,
        "f" | "°f" => (val - 32.0) * 5.0 / 9.0,
        "k" => val - 273.15,
        _ => return None,
    };
    Some(match to {
        "c" | "°c" => (celsius, "°C"),
        "f" | "°f" => (celsius * 9.0 / 5.0 + 32.0, "°F"),
        "k" => (celsius + 273.15, "K"),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_units_colors_radix_and_timestamps() {
        assert_eq!(convert("100 c to f").unwrap().copy_value, "212");
        assert_eq!(convert("5 km to mi").unwrap().copy_value, "3.1069");
        assert_eq!(convert("2 kg to g").unwrap().copy_value, "2000");
        assert_eq!(convert("1 gb to mb").unwrap().copy_value, "1024");
        assert_eq!(convert("32 px to rem").unwrap().copy_value, "2");
        assert_eq!(convert("0xff").unwrap().copy_value, "255");
        assert_eq!(convert("255 to hex").unwrap().copy_value, "0xFF");
        assert_eq!(convert("10 to bin").unwrap().copy_value, "0b1010");
        assert_eq!(convert("#ff8000").unwrap().copy_value, "rgb(255, 128, 0)");
        assert_eq!(
            convert("1700000000").unwrap().copy_value,
            "2023-11-14 22:13:20 UTC"
        );
        assert!(convert("hello").is_none());
    }
}
