//! Python's own ideas of white space and lines, which the notebook and knowledge code lean on.

use ax_core::scene_parser::is_py_space;

/// `str.split()` with no argument: runs of white space (Unicode white space and U+001C to U+001F) separate the words.
pub fn split_words(s: &str) -> impl Iterator<Item = &str> {
    s.split(is_py_space).filter(|w| !w.is_empty())
}

/// `str.splitlines()`: lines end at `\n`, `\r`, `\r\n`, vertical tab, form feed, U+001C to U+001E, U+0085, U+2028 and U+2029.
pub fn splitlines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut iter = s.char_indices().peekable();
    while let Some((i, c)) = iter.next() {
        let breaks = matches!(c, '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}');
        if breaks {
            out.push(&s[start..i]);
            let mut end = i + c.len_utf8();
            if c == '\r' {
                if let Some(&(j, '\n')) = iter.peek() {
                    iter.next();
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

/// `text[:n]` by characters.
pub fn head(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// `str.lstrip(chars)`.
pub fn lstrip_chars<'a>(s: &'a str, chars: &str) -> &'a str {
    s.trim_start_matches(|c| chars.contains(c))
}

/// `json.dumps(value, ensure_ascii=ascii)` (moved to `ax_core::pyjson`, shared with `ax-db`).
pub use ax_core::pyjson::dumps;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_split_like_python() {
        assert_eq!(splitlines("a\nb\r\nc\rd\u{2028}e\u{85}f\u{b}g\n"), vec!["a", "b", "c", "d", "e", "f", "g"]);
        assert_eq!(splitlines(""), Vec::<&str>::new());
        assert_eq!(splitlines("\n"), vec![""]);
        assert_eq!(splitlines("a\n\nb"), vec!["a", "", "b"]);
        assert_eq!(splitlines("a\r\r\nb"), vec!["a", "", "b"]);
    }

    #[test]
    fn words_split_like_python() {
        assert_eq!(split_words(" a\u{1c}b\u{a0}\u{3000}c ").collect::<Vec<_>>(), vec!["a", "b", "c"]);
    }
}
