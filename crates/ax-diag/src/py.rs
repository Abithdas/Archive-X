//! The few Python built-ins the diagnostics code leans on, for values read from JSON.

use ax_core::pyjson::float_repr;
use ax_core::scene_parser::{digit_value, py_strip};
use serde_json::{Map, Value};

/// A Python exception the ported code would raise; the name is the exception's type (`AttributeError`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PyError(pub &'static str);

pub type R<T> = Result<T, PyError>;

/// The answer cannot be made here the way Python makes it (an input this port does not read the same way): ask Python.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unsure;

/// `bool(value)`.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `a or b` on two optional values: the first when it is truthy.
pub fn or<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    match a {
        Some(v) if truthy(v) => Some(v),
        _ => b,
    }
}

fn repr_str(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::from(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// `repr(value)`.
pub fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) if n.is_f64() => float_repr(n.as_f64().unwrap_or(0.0)),
        Value::Number(n) => n.to_string(),
        Value::String(s) => repr_str(s),
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(o) => format!("{{{}}}", o.iter().map(|(k, x)| format!("{}: {}", repr_str(k), py_repr(x))).collect::<Vec<_>>().join(", ")),
    }
}

/// `str(value)`.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// `str(a or default)`.
pub fn str_or(v: Option<&Value>, default: &str) -> String {
    match v {
        Some(x) if truthy(x) => py_str(x),
        _ => default.to_string(),
    }
}

/// `value.get(key)`, which raises unless the value is a dict.
pub fn get<'a>(v: &'a Value, key: &str) -> R<Option<&'a Value>> {
    match v {
        Value::Object(o) => Ok(o.get(key)),
        _ => Err(PyError("AttributeError")),
    }
}

/// `(value or {}).get(key)`.
pub fn get_or_empty<'a>(v: Option<&'a Value>, key: &str) -> R<Option<&'a Value>> {
    match v {
        Some(x) if truthy(x) => get(x, key),
        _ => Ok(None),
    }
}

/// `map.get(key, {}).get(sub)`: a missing key reads as `{}`, a present one must be a dict.
pub fn get_in<'a>(map: &'a Map<String, Value>, key: &str, sub: &str) -> R<Option<&'a Value>> {
    match map.get(key) {
        None => Ok(None),
        Some(v) => get(v, sub),
    }
}

/// `round(x, digits)` for a float.
pub fn py_round(x: f64, digits: usize) -> f64 {
    format!("{x:.digits$}").parse().unwrap_or(x)
}

/// `round(x)`: an int, halves to even.
pub fn py_round_int(x: f64) -> i64 {
    x.round_ties_even() as i64
}

/// `text[:n]`, counted in characters.
pub fn head(text: &str, n: usize) -> &str {
    match text.char_indices().nth(n) {
        Some((at, _)) => &text[..at],
        None => text,
    }
}

/// Characters other than decimal digits that `str.isdigit` accepts (superscripts, circled digits and the like).
const OTHER_DIGITS: &[(u32, u32)] = &[
    (0xB2, 0xB3),
    (0xB9, 0xB9),
    (0x1369, 0x1371),
    (0x19DA, 0x19DA),
    (0x2070, 0x2070),
    (0x2074, 0x2079),
    (0x2080, 0x2089),
    (0x2460, 0x2468),
    (0x2474, 0x247C),
    (0x2488, 0x2490),
    (0x24EA, 0x24EA),
    (0x24F5, 0x24FD),
    (0x24FF, 0x24FF),
    (0x2776, 0x277E),
    (0x2780, 0x2788),
    (0x278A, 0x2792),
    (0x10A40, 0x10A43),
    (0x10E60, 0x10E68),
    (0x11052, 0x1105A),
    (0x1F100, 0x1F10A),
];

/// `text.isdigit()`: not empty, and every character a digit.
pub fn isdigit(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| digit_value(c).is_some() || OTHER_DIGITS.iter().any(|&(a, b)| (a..=b).contains(&(c as u32))))
}

/// `text.strip()`.
pub fn strip(text: &str) -> &str {
    py_strip(text)
}

/// `text.splitlines()`.
pub fn splitlines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        if matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            out.push(&text[start..at]);
            let mut end = at + c.len_utf8();
            if c == '\r' && chars.peek().is_some_and(|&(_, n)| n == '\n') {
                chars.next();
                end += 1;
            }
            start = end;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// Whether `int(text, 16)` reads the text: spaces around it, a sign, a `0x` prefix, and `_` between digits are all allowed, and a
/// decimal digit of any script counts as its value.
pub fn parses_as_hex(text: &str) -> bool {
    let mut s = strip(text);
    if let Some(rest) = s.strip_prefix(['+', '-']) {
        s = rest;
    }
    let mut after_prefix = false;
    if let Some(rest) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        s = rest;
        after_prefix = true;
    }
    let mut digits = 0;
    let mut last_underscore = false;
    for c in s.chars() {
        if c == '_' {
            if last_underscore || (digits == 0 && !after_prefix) {
                return false;
            }
            last_underscore = true;
        } else if c.is_ascii_hexdigit() || digit_value(c).is_some() {
            digits += 1;
            last_underscore = false;
        } else {
            return false;
        }
    }
    digits > 0 && !last_underscore
}

/// `json.dumps(value, indent=indent, ensure_ascii=ascii)`: one item a line, `", "` replaced by `","` at the line ends, and empty
/// lists and dicts kept as `[]` and `{}`.
pub fn dumps_indent(value: &Value, indent: usize, ascii: bool) -> String {
    fn go(v: &Value, indent: usize, ascii: bool, level: usize, out: &mut String) {
        let pad = |n: usize| " ".repeat(indent * n);
        match v {
            Value::Array(a) if !a.is_empty() => {
                out.push('[');
                for (i, x) in a.iter().enumerate() {
                    out.push_str(if i == 0 { "\n" } else { ",\n" });
                    out.push_str(&pad(level + 1));
                    go(x, indent, ascii, level + 1, out);
                }
                out.push('\n');
                out.push_str(&pad(level));
                out.push(']');
            }
            Value::Object(o) if !o.is_empty() => {
                out.push('{');
                for (i, (k, x)) in o.iter().enumerate() {
                    out.push_str(if i == 0 { "\n" } else { ",\n" });
                    out.push_str(&pad(level + 1));
                    out.push_str(&ax_core::pyjson::dumps_with(&Value::String(k.clone()), ascii, (", ", ": ")));
                    out.push_str(": ");
                    go(x, indent, ascii, level + 1, out);
                }
                out.push('\n');
                out.push_str(&pad(level));
                out.push('}');
            }
            leaf => out.push_str(&ax_core::pyjson::dumps_with(leaf, ascii, (", ", ": "))),
        }
    }
    let mut out = String::new();
    go(value, indent, ascii, 0, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn built_ins_behave_like_python() {
        assert_eq!(py_str(&json!(null)), "None");
        assert_eq!(py_str(&json!(12.5)), "12.5");
        assert_eq!(py_str(&json!(3)), "3");
        assert_eq!(py_str(&json!([1, "a", {"b": true}])), "[1, 'a', {'b': True}]");
        assert_eq!(head("éé", 1), "é");
        assert!(isdigit("²٣4") && !isdigit("") && !isdigit("1a"));
        assert_eq!(splitlines("a\r\nb\rc\n\nd\u{85}e\n"), ["a", "b", "c", "", "d", "e"]);
        assert_eq!(splitlines(""), Vec::<&str>::new());
        for (text, ok) in [("ff", true), (" +0x_f ", true), ("0x", false), ("_f", false), ("f_", false), ("f__f", false), ("٣f", true), ("g", false)] {
            assert_eq!(parses_as_hex(text), ok, "{text}");
        }
        assert_eq!(py_round_int(2.5), 2);
        assert_eq!(py_round_int(3.5), 4);
        assert_eq!(py_round(1.005, 2), 1.0);
    }
}
