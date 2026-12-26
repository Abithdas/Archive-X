//! The caption of a video sent to Telegram (`engines/telegram_sender.py`: `render_caption`, `_fmt_duration`, `_strip_tags`,
//! `_remove_hashtag_placeholders`, `_sanitize_send_template`; `core/local_first.py`: `caption_requires_remote_metadata`).
//!
//! A template is lines with `{placeholder}`s. A line whose placeholders are all empty is left out, and the values are HTML-escaped
//! (Telegram reads the caption as HTML). Tags and hashtags are never sent: their placeholders are removed from any template, and a
//! line with `{tags}` or the 🏷️ mark is dropped from a saved one. A caption longer than the limit (counted as Telegram counts it, in
//! characters of the text without its tags and entities) is cut with an ellipsis.
//!
//! Python's `html.unescape` is reproduced exactly (the same 2,231 named entities, the numeric references with their replacements),
//! since the length decides where a caption is cut.

use std::collections::HashMap;
use std::sync::OnceLock;

/// The default caption of Send to Telegram, the Media Manager and Local Upload (`DEFAULT_TEMPLATE`).
pub const DEFAULT_TEMPLATE: &str = "🎬 <b>{title}</b>\n🏢 {studio}\n👤 {performers}\n📅 {date}";
/// The placeholders a template may use (`PLACEHOLDERS`).
pub const PLACEHOLDERS: [&str; 7] = ["title", "filename", "studio", "performers", "date", "duration", "resolution"];
const HASHTAG_PLACEHOLDERS: [&str; 4] = ["{hashtags}", "{performer_tags}", "{tag_tags}", "{studio_tag}"];

/// What a caption is made from (`_video_fields`' answer, or the local file's).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CaptionFields {
    pub title: String,
    pub filename: String,
    pub studio: String,
    pub performers: Vec<String>,
    pub tags: Vec<String>,
    pub date: String,
    pub duration: f64,
    pub height: i64,
}

fn is_py_space(c: char) -> bool {
    ax_config::pyfmt::is_py_space(c)
}

fn rstrip(s: &str) -> &str {
    s.trim_end_matches(is_py_space)
}

fn strip(s: &str) -> &str {
    s.trim_matches(is_py_space)
}

/// `str.splitlines()`: Python's line ends (`\n`, `\r`, `\r\n`, `\v`, `\f`, `\x1c`–`\x1e`, `\x85`, U+2028, U+2029), with no empty last line.
pub fn splitlines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            out.push(&s[start..i]);
            let mut end = i + c.len_utf8();
            if c == '\r' {
                if let Some((j, '\n')) = chars.peek().copied() {
                    chars.next();
                    end = j + 1;
                }
            }
            start = end;
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// `html.escape(s, quote=False)`.
pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// `html.escape(s)` (quotes too).
fn escape_quoted(s: &str) -> String {
    escape(s).replace('"', "&quot;").replace('\'', "&#x27;")
}

fn entities() -> &'static HashMap<&'static str, String> {
    static MAP: OnceLock<HashMap<&'static str, String>> = OnceLock::new();
    MAP.get_or_init(|| {
        web_atoms::NAMED_ENTITIES
            .entries()
            // the table also holds every name's prefixes, as (0, 0), for a tokenizer: they are not entities
            .filter(|(_, (a, _))| *a != 0)
            .map(|(name, (a, b))| {
                let mut text: String = char::from_u32(*a).into_iter().collect();
                if *b != 0 {
                    text.extend(char::from_u32(*b));
                }
                (name.trim_start_matches('&'), text)
            })
            .collect()
    })
}

/// Whether `name` (after the `&`, with its `;` if it has one) is one of HTML5's named references (`html.entities.html5`).
pub fn is_html5_entity(name: &str) -> bool {
    entities().contains_key(name)
}

/// `html._invalid_charrefs`: the numbers a reference may not name and what they read as.
fn invalid_charref(num: u32) -> Option<char> {
    const CP1252: [u32; 32] = [
        0x20AC, 0x81, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x8D, 0x017D, 0x8F, 0x90, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022,
        0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x9D, 0x017E, 0x0178,
    ];
    match num {
        0 => Some('\u{FFFD}'),
        0x0D => Some('\r'),
        0x80..=0x9F => char::from_u32(CP1252[(num - 0x80) as usize]),
        _ => None,
    }
}

/// `html._invalid_codepoints`: the numbers a reference to reads as nothing.
fn invalid_codepoint(num: u32) -> bool {
    matches!(num, 0x1..=0x8 | 0xB | 0xE..=0x1F | 0x7F..=0x9F | 0xFDD0..=0xFDEF) || (num & 0xFFFE) == 0xFFFE
}

/// `html.unescape(s)`.
pub fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '&' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        match charref(&chars[i + 1..]) {
            Some((taken, text)) => {
                out.push_str(&text);
                i += 1 + taken;
            }
            None => {
                out.push('&');
                i += 1;
            }
        }
    }
    out
}

/// One reference after an `&`: how many characters it takes, and what it reads as (`_charref` and `_replace_charref`).
fn charref(rest: &[char]) -> Option<(usize, String)> {
    let first = *rest.first()?;
    if first == '#' {
        let hex = matches!(rest.get(1), Some('x' | 'X'));
        let start = if hex { 2 } else { 1 };
        let digits = rest[start..].iter().take_while(|c| if hex { c.is_ascii_hexdigit() } else { c.is_ascii_digit() }).count();
        if digits == 0 {
            // `#` with no digits does not match a numeric reference, and `#` cannot start a name
            return None;
        }
        let text: String = rest[start..start + digits].iter().collect();
        let taken = start + digits + usize::from(rest.get(start + digits) == Some(&';'));
        let num = u32::from_str_radix(&text, if hex { 16 } else { 10 }).unwrap_or(u32::MAX);
        let read = if let Some(c) = invalid_charref(num) {
            c.to_string()
        } else if (0xD800..=0xDFFF).contains(&num) || num > 0x10FFFF {
            "\u{FFFD}".to_string()
        } else if invalid_codepoint(num) {
            String::new()
        } else {
            char::from_u32(num).map(String::from).unwrap_or_default()
        };
        return Some((taken, read));
    }
    let name_len = rest.iter().take(32).take_while(|c| !matches!(c, '\t' | '\n' | '\x0c' | ' ' | '<' | '&' | '#' | ';')).count();
    if name_len == 0 {
        return None;
    }
    let taken = name_len + usize::from(rest.get(name_len) == Some(&';'));
    let s: String = rest[..taken].iter().collect();
    let map = entities();
    if let Some(text) = map.get(s.as_str()) {
        return Some((taken, text.clone()));
    }
    let chars: Vec<char> = s.chars().collect();
    for x in (2..chars.len()).rev() {
        let prefix: String = chars[..x].iter().collect();
        if let Some(text) = map.get(prefix.as_str()) {
            let tail: String = chars[x..].iter().collect();
            return Some((taken, format!("{text}{tail}")));
        }
    }
    Some((taken, format!("&{s}")))
}

/// `_strip_tags(text)`: every `<...>` with no `<` or `>` inside removed.
pub fn strip_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        match after.find(['<', '>']) {
            Some(j) if after.as_bytes()[j] == b'>' => rest = &after[j + 1..],
            _ => {
                out.push('<');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// `_fmt_duration(sec)`: `m:ss`, or `h:mm:ss` from an hour; empty for 0.
pub fn fmt_duration(sec: f64) -> String {
    let sec = if sec.is_finite() { sec.trunc() as i64 } else { 0 };
    if sec == 0 {
        return String::new();
    }
    let (h, m, s) = (sec.div_euclid(3600), sec.rem_euclid(3600).div_euclid(60), sec.rem_euclid(60));
    if h != 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// `_remove_hashtag_placeholders(template)`: the hashtag placeholders taken out, with the lines they leave empty.
pub fn remove_hashtag_placeholders(template: &str) -> String {
    let mut text = template.to_string();
    for token in HASHTAG_PLACEHOLDERS {
        text = text.replace(token, "");
    }
    let lines: Vec<&str> = splitlines(&text).into_iter().map(rstrip).filter(|l| !strip(l).is_empty()).collect();
    strip(&lines.join("\n")).to_string()
}

/// `_sanitize_send_template(template)`: what a saved template becomes; the default when nothing is left.
pub fn sanitize_send_template(template: &str) -> String {
    let text = remove_hashtag_placeholders(template);
    let lines: Vec<&str> = splitlines(&text).into_iter().filter(|l| !(l.contains("{tags}") || l.contains("🏷️")) && !strip(l).is_empty()).map(rstrip).collect();
    let cleaned = strip(&lines.join("\n")).to_string();
    if cleaned.is_empty() {
        DEFAULT_TEMPLATE.to_string()
    } else {
        cleaned
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The `{name}`s of a line, in order (`re.findall(r"\{(\w+)\}", line)`).
fn placeholders(line: &str) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(off) = line[i..].find('{') {
        let open = i + off;
        let name_start = open + 1;
        let name_len: usize = line[name_start..].chars().take_while(|c| is_word(*c)).map(char::len_utf8).sum();
        let close = name_start + name_len;
        if name_len > 0 && line[close..].starts_with('}') {
            out.push((open, close + 1, &line[name_start..close]));
            i = close + 1;
        } else {
            i = name_start;
        }
    }
    out
}

/// `caption_requires_remote_metadata(template, fields)`: whether the template names a value the given fields do not have (`present`:
/// each field's name and whether it has a value). The hashtag placeholders never need one.
pub fn requires_remote_metadata(template: &str, present: &[(&str, bool)]) -> bool {
    let required: std::collections::HashSet<String> = placeholders(template).into_iter().map(|(_, _, n)| n.to_lowercase()).collect();
    if required.is_empty() {
        return false;
    }
    let mut available: std::collections::HashSet<String> = present.iter().filter(|(_, has)| *has).map(|(n, _)| n.to_lowercase()).collect();
    available.extend(["hashtags", "performer_tags", "tag_tags", "studio_tag"].map(String::from));
    required.iter().any(|n| !available.contains(n))
}

/// Python's `s[:n]` by characters.
fn head(s: &str, n: i64) -> String {
    let count = s.chars().count() as i64;
    let keep = if n < 0 { (count + n).max(0) } else { n.min(count) };
    s.chars().take(keep as usize).collect()
}

/// `render_caption(template, v, limit)`: the caption Telegram is sent (an empty template is the default one).
pub fn render_caption(template: &str, v: &CaptionFields, limit: i64) -> String {
    let template = remove_hashtag_placeholders(template);
    let h = v.height;
    let resolution = if h == 0 {
        String::new()
    } else if h >= 2160 {
        "4K".into()
    } else {
        format!("{h}p")
    };
    let values: HashMap<&str, String> = [
        ("title", v.title.clone()),
        ("filename", v.filename.clone()),
        ("studio", v.studio.clone()),
        ("performers", v.performers.join(", ")),
        ("tags", v.tags.join(", ")),
        ("date", v.date.clone()),
        ("duration", fmt_duration(v.duration)),
        ("resolution", resolution),
        ("hashtags", String::new()),
        ("performer_tags", String::new()),
        ("tag_tags", String::new()),
        ("studio_tag", String::new()),
    ]
    .into_iter()
    .map(|(k, val)| (k, escape(&val)))
    .collect();
    let template = if template.is_empty() { DEFAULT_TEMPLATE.to_string() } else { template };
    let mut out: Vec<String> = Vec::new();
    for line in splitlines(&template) {
        let found = placeholders(line);
        let known: Vec<&str> = found.iter().map(|(_, _, n)| *n).filter(|n| values.contains_key(n)).collect();
        if !known.is_empty() && known.iter().all(|n| values[n].is_empty()) {
            continue;
        }
        let mut text = String::new();
        let mut at = 0;
        for (start, end, name) in found {
            text.push_str(&line[at..start]);
            match values.get(name) {
                Some(value) => text.push_str(value),
                None => text.push_str(&line[start..end]),
            }
            at = end;
        }
        text.push_str(&line[at..]);
        out.push(text);
    }
    let text = strip(&out.join("\n")).to_string();
    if strip_tags(&unescape(&text)).chars().count() as i64 <= limit {
        return text;
    }
    let plain = unescape(&strip_tags(&text));
    escape_quoted(&format!("{}…", head(&plain, limit - 1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_line_ends() {
        assert_eq!(splitlines("a\r\nb\rc\n\nd\u{2028}e\n"), vec!["a", "b", "c", "", "d", "e"]);
        assert_eq!(splitlines(""), Vec::<&str>::new());
    }

    #[test]
    fn references_read_as_python_reads_them() {
        assert_eq!(unescape("&amp;&lt;&gt &notit; &#65;&#x42;&#0;&#128;&#1;&#xD800;&#99999999999; &# &zz;"), "&<> ¬it; AB\u{FFFD}€\u{FFFD}\u{FFFD} &# &zz;");
    }
}
