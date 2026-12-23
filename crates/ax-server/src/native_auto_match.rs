//! `GET /api/metadata/auto-match-review` (routes_media `auto_match_review_list`, `metadata/auto_match_review.candidates`): the earlier
//! filename auto-matches that today's rule would only suggest, for the operator to keep or undo. Read-only.
//!
//! The videos and their performers come from the filtered `media`, `video_performers` and `performers` views, so each mode lists only its
//! own videos, as in Python. Today's rule is `matching._filename_provider_score`, `_title_overlap` and `classify_confidence` for a
//! filename parse, ported over printable ASCII, where Python's NFKD, combining-mark removal and `casefold()` change nothing but the case.
//! What could come out differently goes to Python: text outside printable ASCII (a tab, an accent) in the filename or in the provider record's
//! title and names (an applied title or studio is only shown, so any text goes there), a payload that is not text or that
//! serde_json refuses (Python's `json` reads NaN), a value Python's `str()` would spell its own way (a number, list or object where text is
//! written), a performer list that is not a list, a message id that is not an integer, and a title of 200 tokens' worth of characters
//! or more (difflib's "autojunk" starts there).

use std::collections::BTreeSet;
use std::sync::OnceLock;

use ax_db::rusqlite::types::ValueRef;
use hyper::header::HeaderMap;
use hyper::Response;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::native::Native;
use crate::native_mapping::python_json_value;
use crate::native_performer_audit::ratio;
use crate::proxy::Body;

const FILENAME_MARK: &str = "filename search";
const LIMIT: usize = 500;
const STOPWORDS: [&str; 19] = ["the", "and", "with", "from", "for", "in", "on", "of", "a", "an", "to", "at", "by", "video", "porn", "scene", "hd", "web", "dl"];

/// Text this port reads exactly as Python does: printable ASCII, so `\s` is the space and `\b` the ASCII word edge.
fn plain(s: &str) -> bool {
    s.bytes().all(|b| (b' '..=b'~').contains(&b))
}

/// `re.sub` of a zero-width pattern: a space before each character where `edge(previous, this, next)` holds.
fn split_at(s: &str, edge: impl Fn(u8, u8, Option<u8>) -> bool) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len() + 8);
    for (i, &c) in b.iter().enumerate() {
        if i > 0 && edge(b[i - 1], c, b.get(i + 1).copied()) {
            out.push(' ');
        }
        out.push(c as char);
    }
    out
}

/// `matching._tokens` on plain text.
fn tokens(value: &str) -> Vec<String> {
    static FOUR_ON_ONE: OnceLock<Regex> = OnceLock::new();
    let four = FOUR_ON_ONE.get_or_init(|| Regex::new(r"(?i)\b4\s+on\s+1\b").expect("pattern"));
    let text = four.replace_all(value, "4on1");
    let text = split_at(&text, |p, c, n| p.is_ascii_uppercase() && c.is_ascii_uppercase() && n.is_some_and(|n| n.is_ascii_lowercase()));
    let text = split_at(&text, |p, c, _| p.is_ascii_lowercase() && c.is_ascii_uppercase());
    let text = split_at(&text, |p, c, _| (p.is_ascii_alphabetic() && c.is_ascii_digit()) || (p.is_ascii_digit() && c.is_ascii_alphabetic()));
    let text: String = text.to_ascii_lowercase().chars().filter(|&c| c != '\'' && c != '`').collect();
    text.split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .filter(|t| t.len() >= 2 && !STOPWORDS.contains(t))
        .map(str::to_string)
        .collect()
}

/// `matching._contains_name`.
fn contains_name(filename: &str, name: &str) -> bool {
    let (needle, hay) = (tokens(name), tokens(filename));
    !needle.is_empty() && !hay.is_empty() && needle.len() <= hay.len() && hay.windows(needle.len()).any(|w| w == needle.as_slice())
}

/// `str(v or "")` of a JSON value where it is plain text (or nothing); `None` for what Python's `str()` spells its own way.
fn text_or_empty(v: Option<&Value>) -> Option<String> {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Some(String::new()),
        Some(Value::String(s)) if plain(s) => Some(s.clone()),
        Some(Value::Number(n)) if n.as_i64() == Some(0) => Some(String::new()),
        _ => None,
    }
}

/// Python's truth of a JSON value.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::Bool(true)) => true,
    }
}

/// `providers._performer_details`: the performer names of a provider record (the text `p.get("name")` gives).
fn performer_names(best: &Map<String, Value>) -> Option<Vec<String>> {
    let raw = ["performer_details", "performers"].into_iter().map(|k| best.get(k)).find(|v| truthy(*v)).flatten();
    let items = match raw {
        None => return Some(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => return None, // a string or object is iterated by character or key
    };
    let mut out = Vec::new();
    for item in items {
        match item {
            Value::String(s) if plain(s) => out.push(s.clone()),
            Value::Object(o) if truthy(o.get("name")) => match o.get("name") {
                Some(Value::String(s)) if plain(s) => out.push(s.clone()),
                _ => return None,
            },
            Value::String(_) => return None,
            _ => {} // not a name: skipped, as in Python
        }
    }
    Some(out)
}

/// Today's rule for one earlier filename match: (confidence, reason), as `auto_match_review._current_rule` gives it.
fn current_rule(filename: &str, best: &Map<String, Value>) -> Option<(&'static str, String)> {
    let names = performer_names(best)?;
    let title = text_or_empty(best.get("title"))?;
    // _filename_provider_score
    let stripped: Vec<&str> = names.iter().map(|n| n.trim_matches(' ')).collect();
    let matched: Vec<&str> = stripped.iter().copied().filter(|n| contains_name(filename, n)).collect();
    let pscore = if stripped.is_empty() { 0.0 } else { (matched.len() as f64 / stripped.len().clamp(1, 2) as f64).min(1.0) };
    let file_tokens: BTreeSet<String> = tokens(filename).into_iter().collect();
    let title_tokens: BTreeSet<String> = tokens(&title).into_iter().collect();
    let overlap = if title_tokens.is_empty() { 0.0 } else { file_tokens.intersection(&title_tokens).count() as f64 / title_tokens.len() as f64 };
    let similarity = if !file_tokens.is_empty() && !title_tokens.is_empty() {
        let join = |s: &BTreeSet<String>| s.iter().map(String::as_str).collect::<Vec<_>>().join(" ");
        ratio(&join(&file_tokens), &join(&title_tokens))?
    } else {
        0.0
    };
    let title_score = if similarity * 0.85 > overlap { similarity * 0.85 } else { overlap };
    let score = (0.70 * pscore + 0.30 * title_score).min(1.0);
    // _title_overlap: the title's words without the performers' names
    let name_tokens: BTreeSet<String> = names.iter().flat_map(|n| tokens(n)).collect();
    let words: Vec<String> = tokens(&title).into_iter().filter(|t| !name_tokens.contains(t)).collect();
    let title_overlap = if words.is_empty() { 0.0 } else { words.iter().filter(|t| file_tokens.contains(*t)).count() as f64 / words.len() as f64 };
    // classify_confidence({}, best, "tpdb filename parse", ...)
    Some(if !matched.is_empty() {
        let names = matched.iter().take(3).copied().collect::<Vec<_>>().join(", ");
        let count = matched.len();
        if title_overlap >= 0.6 && ((count >= 2 && score >= 0.55) || score >= 0.62) {
            ("HIGH", format!("filename/provider agreement: performer name matched ({names}) and scene title correlated"))
        } else {
            ("MEDIUM", format!("filename/provider agreement: performer name matched ({names}); confirmation recommended"))
        }
    } else if score >= 0.55 {
        ("MEDIUM", "provider filename candidate has strong title correlation; confirmation recommended".into())
    } else {
        ("LOW", "filename heuristic only — please confirm".into())
    })
}

/// `str(v or "")` of a column that is only shown: any text, or `None` where Python's `str()` would spell it its own way.
fn shown_text(v: ValueRef<'_>) -> Option<String> {
    match v {
        ValueRef::Null | ValueRef::Integer(0) => Some(String::new()),
        ValueRef::Text(t) => std::str::from_utf8(t).ok().map(str::to_string),
        _ => None,
    }
}

/// `str(v or "")` of a column that is compared word by word: plain text only (see `plain`).
fn column_text(v: ValueRef<'_>) -> Option<String> {
    match v {
        ValueRef::Null | ValueRef::Integer(0) => Some(String::new()),
        ValueRef::Text(t) => {
            let t = std::str::from_utf8(t).ok()?;
            plain(t).then(|| t.to_string())
        }
        _ => None,
    }
}

fn read(c: &ax_db::rusqlite::Connection) -> ax_db::rusqlite::Result<Option<Vec<Value>>> {
    let mut stmt = c.prepare(
        "SELECT m.id, m.source_channel, m.source_message_id, m.filename, m.title, m.site_name, m.provider_payload \
         FROM media m WHERE m.identification_state='MATCHED' \
         AND m.provider_payload LIKE ? \
         AND COALESCE(m.status,'')<>'SOURCE_DELETED' \
         AND NOT EXISTS (SELECT 1 FROM metadata_mapping_locks l WHERE l.video_id=m.id AND l.locked=1) \
         ORDER BY m.id DESC",
    )?;
    let mut performers = c.prepare("SELECT p.name FROM video_performers vp JOIN performers p ON p.id=vp.performer_id WHERE vp.video_id=? ORDER BY p.name")?;
    let mut rows = stmt.query([format!("%{FILENAME_MARK}%")])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        // _payload: JSON text; anything else is read as nothing by Python only after a check this port does not make
        let ValueRef::Text(raw) = r.get_ref(6)? else { return Ok(None) };
        let Ok(raw) = std::str::from_utf8(raw) else { return Ok(None) };
        let best = match serde_json::from_str::<Value>(if raw.is_empty() { "{}" } else { raw }) {
            Ok(Value::Object(o)) => o,
            Ok(_) => Map::new(),
            Err(_) => return Ok(None),
        };
        let confidence = match best.get("confidence") {
            Some(Value::String(s)) => s.clone(),
            v if !truthy(v) => String::new(),
            _ => return Ok(None), // str() of a list or number
        };
        if !confidence.contains(FILENAME_MARK) {
            continue;
        }
        let Some(filename) = column_text(r.get_ref(3)?) else { return Ok(None) };
        let Some((rule, reason)) = current_rule(&filename, &best) else { return Ok(None) };
        if rule == "HIGH" {
            continue; // still a safe automatic match
        }
        let ValueRef::Integer(id) = r.get_ref(0)? else { return Ok(None) };
        let channel = match r.get_ref(1)? {
            ValueRef::Integer(i) => i.to_string(),
            ValueRef::Text(t) => match std::str::from_utf8(t) {
                Ok(t) => t.to_string(),
                Err(_) => return Ok(None),
            },
            _ => return Ok(None), // str(None) is "None"; a float has its own spelling
        };
        let ValueRef::Integer(message) = r.get_ref(2)? else { return Ok(None) };
        let (Some(title), Some(studio)) = (shown_text(r.get_ref(4)?), shown_text(r.get_ref(5)?)) else { return Ok(None) };
        let provider = match best.get("source") {
            Some(Value::String(s)) => s.clone(),
            v if !truthy(v) => String::new(),
            _ => return Ok(None),
        };
        let mut names = Vec::new();
        let mut linked = performers.query([id])?;
        while let Some(p) = linked.next()? {
            let Some(name) = python_json_value(p.get_ref(0)?) else { return Ok(None) };
            names.push(name);
        }
        out.push(json!({
            "video_id": id, "channel_id": channel, "message_id": message,
            "filename": filename, "applied_title": title, "applied_studio": studio,
            "applied_performers": names, "provider": provider,
            "current_rule": rule, "reason": reason,
        }));
        if out.len() >= LIMIT {
            break;
        }
    }
    Ok(Some(out))
}

impl Native {
    pub(crate) async fn auto_match_review(&self, request: &HeaderMap) -> Option<Response<Body>> {
        let items = match self.db.read(read).await {
            Ok(found) => found?,
            Err(e) => return self.reply(Err(e), request, "auto-match review"),
        };
        self.reply(Ok(json!({"count": items.len(), "items": items})), request, "auto-match review")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn tokens_like_python() {
        // matching._tokens in Python 3
        assert_eq!(
            tokens("MiaKhalifa BangBros TheBabysitter 4 On 1 Don't 1080p XXXVideo a_b"),
            ["mia", "khalifa", "bang", "bros", "babysitter", "dont", "1080", "xxx"]
        );
        assert_eq!(tokens("HDVideo2023ABCdef"), ["2023", "ab", "cdef"]);
        // "4on1" is split again at its digits, so neither survives
        assert!(tokens("x4 on 1y 4  on  1").is_empty());
        assert!(contains_name("Riley.Reid.Pool.Party.mp4", "riley reid"));
        assert!(!contains_name("Riley.Pool.Reid.mp4", "Riley Reid"));
    }

    #[test]
    fn the_rule_like_python() {
        // auto_match_review._current_rule in Python 3, on the same records
        let case = |f: &str, v: Value| current_rule(f, &record(v));
        assert_eq!(
            case("Riley Reid Pool Party.mp4", json!({"title": "Office Affair", "performers": ["Riley Reid"]})),
            Some(("MEDIUM", "filename/provider agreement: performer name matched (Riley Reid); confirmation recommended".to_string()))
        );
        assert_eq!(
            case("Riley Reid Office Affair 1080p.mp4", json!({"title": "Office Affair", "performer_details": [{"name": " Riley Reid "}, {"name": ""}, 5]})),
            Some(("HIGH", "filename/provider agreement: performer name matched (Riley Reid) and scene title correlated".to_string()))
        );
        assert_eq!(
            case("office affair part two.mp4", json!({"title": "Office Affair Part Two"})),
            Some(("LOW", "filename heuristic only — please confirm".to_string())) // the title alone gives at most 0.3
        );
        assert_eq!(case("random.mp4", json!({"title": null})), Some(("LOW", "filename heuristic only — please confirm".to_string())));
        // the performers' names are taken out of the title before it is compared (else 2 of 3 words would agree)
        let medium = Some(("MEDIUM", "filename/provider agreement: performer name matched (Riley Reid); confirmation recommended".to_string()));
        let high = Some(("HIGH", "filename/provider agreement: performer name matched (Riley Reid) and scene title correlated".to_string()));
        assert_eq!(case("Riley Reid Pool Party.mp4", json!({"title": "Riley Reid Office", "performers": ["Riley Reid"]})), medium);
        // one name of three is half the performer score: two names are enough for all of it
        assert_eq!(case("Riley Reid Office Affair.mp4", json!({"title": "Office Affair", "performers": ["Riley Reid", "X Y", "Z W"]})), high);
        // an empty name in the list still counts as a performer
        assert_eq!(case("Riley Reid Office Affair.mp4", json!({"title": "Office Affair Party", "performers": ["Riley Reid", ""]})), medium);
        assert_eq!(case("Riley Reid Office Affair.mp4", json!({"title": "Office Affair Party", "performers": ["Riley Reid"]})), high);
        assert_eq!(case("x", json!({"performers": "Riley"})), None);
        assert_eq!(case("x", json!({"title": 5})), None);
        assert_eq!(case("x", json!({"performers": [{"name": 7}]})), None);
    }
}
