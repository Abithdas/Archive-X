//! Three Movies & Shows reads answered by the front door (routes_screen.py). `/api/screen` is a library prefix, so the request's `media`
//! is the mode's view; `media_screen`, `screen_titles` and `screen_episodes` are the real tables, as in Python.
//!
//! - `GET /api/screen/of-media?ids=` (`titles_of_media`): the movies and shows a set of videos belong to, one entry for each title, and the
//!   ids that have none (`loose`). Only the mode's videos are looked at (the join with `media`), so an id of the other mode is never named.
//! - `GET /api/screen/calendar.ics?days=` (`screen_calendar` with `ics_calendar`): the coming episodes of the shows in the library, as an
//!   iCalendar file.
//! - `GET /api/screen/review` (`screen_review`): the mode's videos the providers could not settle, with their candidates and what the
//!   file's name says (`ax_core::screen_names::parse_name`).

use std::collections::{HashMap, HashSet};

use ax_config::pyfmt::py_strip;
use ax_db::rusqlite::types::ValueRef;
use hyper::{HeaderMap, Response, StatusCode};
use serde_json::{json, Map, Value};

use crate::auth::json_error;
use crate::native::{query_params, Native};
use crate::native_mapping::python_json_value;
use crate::native_scene_review::{fits, loads};
use crate::optimize::{json_response, typed_response};
use crate::proxy::Body;

/// screen_ids.IMAGE
const IMAGE: &str = "https://image.tmdb.org/t/p";

/// How many ids one query asks about, and how many are looked at in all (Python's numbers).
const BATCH: usize = 400;
const MOST: usize = 5000;

const CALENDAR: &str = "SELECT t.id,t.title,e.season,e.episode,e.name,e.air_date FROM screen_episodes e JOIN screen_titles t ON t.id=e.title_id \
    AND t.kind='tv' WHERE e.air_date>=date('now') AND e.air_date<=date('now',?) AND e.title_id IN (SELECT s.title_id FROM media_screen s \
    JOIN media m ON m.id=s.media_id WHERE s.state='MATCHED') ORDER BY e.air_date,t.title LIMIT 2000";

const CALENDAR_HEAD: [&str; 5] = ["BEGIN:VCALENDAR", "VERSION:2.0", "PRODID:-//Archive X//Airing//EN", "CALSCALE:GREGORIAN", "X-WR-CALNAME:Archive X: airing"];

/// The ids of `ids=`: `int(x)` of each comma-separated part whose stripped text `isdigit()`, first appearance kept, at most 5,000.
/// `None` for text Python reads its own way (digits of other scripts, which `isdigit()` accepts) or a number too large for SQLite.
fn media_ids(ids: &str) -> Option<Vec<i64>> {
    if !ids.is_ascii() {
        return None;
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for part in ids.split(',') {
        let digits = py_strip(part);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        // past i64, SQLite cannot take it: Python's OverflowError
        let id = digits.parse::<i64>().ok()?;
        if seen.insert(id) {
            out.push(id);
        }
    }
    out.truncate(MOST);
    Some(out)
}

/// `si.image_url(path, size)`: nothing for no picture, a whole address as it is, else TMDB's address of that size.
fn image_url(path: ValueRef<'_>, size: &str) -> Option<String> {
    Some(match path {
        ValueRef::Null => String::new(),
        ValueRef::Text(t) => {
            let p = std::str::from_utf8(t).ok()?;
            if p.is_empty() {
                String::new()
            } else if p.starts_with("http") {
                p.to_string()
            } else {
                format!("{IMAGE}/{size}{p}")
            }
        }
        _ => return None, // a number is `str()`-ed into the address: left to Python
    })
}

/// `str(title).lower()`, the sort key. `None` when the title is not text (or NULL), or has a letter whose lower case could differ between
/// Python's Unicode tables and Rust's (one that lowers to more than one letter, or a sigma, which depends on its neighbours).
fn sort_key(title: &Value) -> Option<String> {
    match title {
        Value::Null => Some("none".into()),
        Value::String(s) => {
            let simple = s.chars().all(|c| c.is_ascii() || (c != 'Σ' && c.to_lowercase().count() == 1));
            simple.then(|| s.to_lowercase())
        }
        _ => None,
    }
}

/// `ids` → `{"titles": […], "loose": […]}`; `None` for Python.
fn of_media(c: &ax_db::rusqlite::Connection, ids: &[i64]) -> ax_db::rusqlite::Result<Option<Value>> {
    let mut titles: Vec<Map<String, Value>> = Vec::new();
    let mut at: HashMap<i64, usize> = HashMap::new();
    let mut matched = HashSet::new();
    for part in ids.chunks(BATCH) {
        let marks = vec!["?"; part.len()].join(",");
        let sql = format!(
            "SELECT s.media_id,t.id,t.kind,t.title,t.year,t.poster FROM media_screen s JOIN media m ON m.id=s.media_id \
             JOIN screen_titles t ON t.id=s.title_id WHERE s.state='MATCHED' AND s.media_id IN ({marks})"
        );
        let mut stmt = c.prepare(&sql)?;
        let mut rows = stmt.query(ax_db::rusqlite::params_from_iter(part.iter()))?;
        while let Some(row) = rows.next()? {
            let (ValueRef::Integer(media_id), ValueRef::Integer(id)) = (row.get_ref(0)?, row.get_ref(1)?) else { return Ok(None) };
            matched.insert(media_id);
            if let Some(&i) = at.get(&id) {
                let n = titles[i]["videos"].as_i64().unwrap_or(0);
                titles[i].insert("videos".into(), json!(n + 1));
                continue;
            }
            let (Some(kind), Some(title), Some(year), Some(poster)) = (
                python_json_value(row.get_ref(2)?),
                python_json_value(row.get_ref(3)?),
                python_json_value(row.get_ref(4)?),
                image_url(row.get_ref(5)?, "w342"),
            ) else {
                return Ok(None);
            };
            let mut e = Map::new();
            e.insert("id".into(), json!(id));
            e.insert("kind".into(), kind);
            e.insert("title".into(), title);
            e.insert("year".into(), year);
            e.insert("poster".into(), json!(poster));
            e.insert("videos".into(), json!(1));
            at.insert(id, titles.len());
            titles.push(e);
        }
    }
    let mut keyed = Vec::with_capacity(titles.len());
    for t in titles {
        let Some(key) = sort_key(&t["title"]) else { return Ok(None) };
        keyed.push((key, t));
    }
    keyed.sort_by(|a, b| a.0.cmp(&b.0)); // stable, as Python's sorted; Rust's `str` order is by code point, as Python's
    let loose: Vec<i64> = ids.iter().copied().filter(|m| !matched.contains(m)).collect();
    Ok(Some(json!({"titles": keyed.into_iter().map(|(_, t)| Value::Object(t)).collect::<Vec<_>>(), "loose": loose})))
}

/// FastAPI's `int` for `days`, then `max(1, min(days, 365))`; `None` for a form it reads its own way (a sign, spaces, other digits) or
/// refuses (its 422).
fn days_of(params: &HashMap<String, String>) -> Option<i64> {
    let Some(raw) = params.get("days") else { return Some(90) };
    let digits = raw.strip_prefix('-').unwrap_or(raw);
    if digits.is_empty() || digits.len() > 18 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(raw.parse::<i64>().ok()?.clamp(1, 365))
}

/// `_ics_text`: backslash, semicolon, comma and line breaks escaped, carriage returns dropped.
fn ics_text(v: &str) -> String {
    v.replace('\\', "\\\\").replace(';', "\\;").replace(',', "\\,").replace('\r', "").replace('\n', "\\n")
}

/// `_ics_fold`: lines of at most 75 bytes, never splitting a character; a continued line starts with a space.
fn ics_fold(line: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut data = line.as_bytes().to_vec();
    while data.len() > 75 {
        let mut cut = 75;
        while cut > 0 && (data[cut] & 0xC0) == 0x80 {
            cut -= 1;
        }
        out.push(String::from_utf8_lossy(&data[..cut]).into_owned());
        let mut rest = vec![b' '];
        rest.extend_from_slice(&data[cut..]);
        data = rest;
    }
    out.push(String::from_utf8_lossy(&data).into_owned());
    out.join("\r\n")
}

/// An f-string's `{value}` of a season or episode number: an integer as itself, NULL as `None`; `None` (for Python) otherwise.
fn number_text(v: ValueRef<'_>) -> Option<String> {
    match v {
        ValueRef::Integer(i) => Some(i.to_string()),
        ValueRef::Null => Some("None".into()),
        _ => None,
    }
}

fn text_of(v: ValueRef<'_>) -> Option<Option<String>> {
    match v {
        ValueRef::Null => Some(None),
        ValueRef::Text(t) => Some(Some(std::str::from_utf8(t).ok()?.to_string())),
        _ => None,
    }
}

/// The calendar's text, or `None` for Python.
fn calendar(c: &ax_db::rusqlite::Connection, days: i64) -> ax_db::rusqlite::Result<Option<String>> {
    let mut lines: Vec<String> = CALENDAR_HEAD.iter().map(|s| s.to_string()).collect();
    let mut stmt = c.prepare(CALENDAR)?;
    let mut rows = stmt.query([format!("+{days} day")])?;
    while let Some(row) = rows.next()? {
        let ValueRef::Integer(id) = row.get_ref(0)? else { return Ok(None) };
        let (Some(title), Some(season), Some(episode), Some(name), Some(Some(date))) =
            (text_of(row.get_ref(1)?), number_text(row.get_ref(2)?), number_text(row.get_ref(3)?), text_of(row.get_ref(4)?), text_of(row.get_ref(5)?))
        else {
            return Ok(None);
        };
        // str(date).replace("-", "")[:8], kept only when it is eight digits
        let day: String = date.replace('-', "").chars().take(8).collect();
        if day.chars().count() != 8 || !day.bytes().all(|b| b.is_ascii_digit()) {
            if !day.is_ascii() {
                return Ok(None); // `isdigit()` accepts other scripts' digits
            }
            continue;
        }
        let title = title.unwrap_or_else(|| "None".into());
        lines.push("BEGIN:VEVENT".into());
        lines.push(format!("UID:ep-{id}-{season}-{episode}@archive-x"));
        lines.push(format!("DTSTAMP:{day}T000000Z"));
        lines.push(format!("DTSTART;VALUE=DATE:{day}"));
        lines.push(format!("SUMMARY:{}", ics_text(&format!("{title} S{season}E{episode}"))));
        if let Some(note) = name.filter(|n| !n.is_empty()) {
            lines.push(format!("DESCRIPTION:{}", ics_text(&note)));
        }
        lines.push("END:VEVENT".into());
    }
    lines.push("END:VCALENDAR".into());
    Ok(Some(lines.iter().map(|l| ics_fold(l)).collect::<Vec<_>>().join("\r\n") + "\r\n"))
}

const REVIEW: &str = "SELECT m.id, m.filename, m.title, s.state, s.season, s.episode, s.candidates FROM media_screen s JOIN media m ON m.id=s.media_id \
    WHERE s.state IN ('REVIEW','UNMATCHED') ORDER BY s.state, m.filename LIMIT 500";

/// `json.loads(candidates or "[]")`; `None` where Python's `json` reads it otherwise, refuses it (its 500), or writes a number differently.
fn candidates_of(v: ValueRef<'_>) -> Option<Value> {
    let text = match v {
        ValueRef::Null => "[]",
        ValueRef::Text(t) => std::str::from_utf8(t).ok()?,
        _ => return None, // a number is a TypeError, a blob is read as bytes
    };
    let value = loads(if text.is_empty() { "[]" } else { text })??;
    fits(&value).then_some(value)
}

/// The review list, or `None` for Python.
fn review(c: &ax_db::rusqlite::Connection) -> ax_db::rusqlite::Result<Option<Value>> {
    let mut stmt = c.prepare(REVIEW)?;
    let mut rows = stmt.query([])?;
    let mut items = Vec::new();
    while let Some(row) = rows.next()? {
        let mut d = Map::new();
        for (i, name) in ["id", "filename", "title", "state", "season", "episode"].iter().enumerate() {
            let Some(v) = python_json_value(row.get_ref(i)?) else { return Ok(None) };
            d.insert((*name).into(), v);
        }
        let Some(candidates) = candidates_of(row.get_ref(6)?) else { return Ok(None) };
        d.insert("candidates".into(), candidates);
        // si.parse_name(filename or "")
        let name = match &d["filename"] {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            _ => return Ok(None),
        };
        let Some(parsed) = ax_core::screen_names::parse_name(&name) else { return Ok(None) };
        d.insert("parsed".into(), parsed);
        items.push(Value::Object(d));
    }
    Ok(Some(json!({"items": items})))
}

impl Native {
    /// GET /api/screen/review
    pub(crate) async fn screen_review(&self, request: &HeaderMap) -> Option<Response<Body>> {
        match self.db.read(review).await {
            Ok(Some(v)) => Some(json_response(request, serde_json::to_vec(&v).unwrap_or_default())),
            Ok(None) => None,
            Err(e) => {
                tracing::error!("Movies & Shows review: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The library could not be read"))
            }
        }
    }

    /// GET /api/screen/of-media
    pub(crate) async fn screen_of_media(&self, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let params = query_params(query)?;
        let ids = media_ids(params.get("ids").map(String::as_str).unwrap_or(""))?;
        if ids.is_empty() {
            return Some(json_response(request, br#"{"titles":[],"loose":[]}"#.to_vec()));
        }
        match self.db.read(move |c| of_media(c, &ids)).await {
            Ok(Some(v)) => Some(json_response(request, serde_json::to_vec(&v).unwrap_or_default())),
            Ok(None) => None,
            Err(e) => {
                tracing::error!("titles of videos: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The library could not be read"))
            }
        }
    }

    /// GET /api/screen/calendar.ics
    pub(crate) async fn screen_calendar(&self, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let days = days_of(&query_params(query)?)?;
        match self.db.read(move |c| calendar(c, days)).await {
            Ok(Some(text)) => Some(typed_response(
                request,
                "text/calendar; charset=utf-8",
                &[("content-disposition", "attachment; filename=\"archive-x-airing.ics\"")],
                text.into_bytes(),
            )),
            Ok(None) => None,
            Err(e) => {
                tracing::error!("airing calendar: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The library could not be read"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_read_like_python() {
        assert_eq!(media_ids(""), Some(vec![]));
        assert_eq!(media_ids(" 3, 1,x,3,007,,-2,0"), Some(vec![3, 1, 7, 0]));
        assert_eq!(media_ids("1,١"), None);
        assert_eq!(media_ids("0000000000000000000001"), Some(vec![1]));
        assert_eq!(media_ids("9223372036854775807"), Some(vec![i64::MAX]));
        assert_eq!(media_ids("9223372036854775808"), None);
        let many = (0..6000).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
        assert_eq!(media_ids(&many).unwrap().len(), MOST);
    }

    #[test]
    fn folding_keeps_characters_whole() {
        // python3 -c "from telegram_archive.web.routes_screen import _ics_fold;print(repr(_ics_fold('SUMMARY:'+'é'*40)))"
        let folded = ics_fold(&format!("SUMMARY:{}", "é".repeat(40)));
        assert_eq!(folded, format!("SUMMARY:{}\r\n {}", "é".repeat(33), "é".repeat(7)));
        assert!(folded.split("\r\n").all(|l| l.len() <= 75));
        assert_eq!(ics_text("A, B; C\\\r\nD"), "A\\, B\\; C\\\\\\nD");
    }

    #[test]
    fn days_are_fastapis_int_clamped() {
        let p = |v: &str| HashMap::from([("days".to_string(), v.to_string())]);
        assert_eq!(days_of(&HashMap::new()), Some(90));
        assert_eq!((days_of(&p("0")), days_of(&p("-5")), days_of(&p("1000")), days_of(&p("30"))), (Some(1), Some(1), Some(365), Some(30)));
        assert_eq!((days_of(&p("")), days_of(&p("+3")), days_of(&p(" 3")), days_of(&p("3.0"))), (None, None, None, None));
    }
}
