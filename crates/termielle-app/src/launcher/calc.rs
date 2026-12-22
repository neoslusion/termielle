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
