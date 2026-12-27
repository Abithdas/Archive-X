//! `GET /api/performers/{id}/suggested` and `/api/studios/{id}/suggested` (routes_media `performer_suggested_videos` and
//! `studio_suggested_videos`, with `metadata/suggestions.list_for_performer`, `list_for_site` and `candidate_display_fields`): the videos a
//! pending provider suggestion would link to a performer or studio, one per video, for the operator to confirm.
//!
//! Each video is read from the filtered `archive_x_library_media`, so a suggestion for another mode's video is left out, as in Python; the
//! links and the studio are read from their filtered views too. What could come out differently goes to Python: a payload that is not
//! text or that serde_json refuses (Python's `json` reads NaN), a studio payload that is not an object (Python fails on it), a value
//! Python's `str()`, `int()` or `float()` reads its own way (a float or list where text is written, a float written with an exponent, text
//! where a number is), an id that is not an integer, and a name outside the characters whose `casefold()` and NFKD this port matches.

use std::collections::HashSet;

use ax_config::pyfmt::py_strip;
use ax_core::text::casefold;
use ax_db::rusqlite::types::ValueRef;
use ax_db::rusqlite::{Connection, OptionalExtension, Row};
use hyper::header::HeaderMap;
use hyper::Response;
use serde_json::{Map, Value};
use unicode_normalization::char::canonical_combining_class;
use unicode_normalization::UnicodeNormalization;

use crate::native::Native;
use crate::native_duplicates::{float_or_zero, int_or_zero};
use crate::native_mapping::python_json_value;
use crate::native_performer_audit::plain;
use crate::proxy::Body;

/// Python's truth of a JSON value.
pub(crate) fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::Bool(true)) => true,
    }
}

/// `a or b or c` over JSON values.
pub(crate) fn first<'a>(payload: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().map(|k| payload.get(*k)).find(|v| truthy(*v)).flatten()
}

/// `str(v)` of a JSON value, or `None` where this port does not spell it as Python does (a float, a list or an object).
pub(crate) fn py_str(v: &Value) -> Option<String> {
    Some(match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => i.to_string(),
            (None, Some(u)) => u.to_string(),
            _ => return None,
        },
        Value::String(s) => s.clone(),
        _ => return None,
    })
}

/// `str(v or "")`.
pub(crate) fn text_or_empty(v: Option<&Value>) -> Option<String> {
    if !truthy(v) {
        return Some(String::new());
    }
    py_str(v?)
}

/// `str(x or "").strip() or None`.
fn stripped_or_none(v: Option<&Value>) -> Option<Value> {
    let s = text_or_empty(v)?;
    let s = py_strip(&s);
    Some(if s.is_empty() { Value::Null } else { Value::from(s) })
}

/// `str(v or "")` of a column; `None` for a float or blob, whose spelling is not checked here.
pub(crate) fn column_text(v: ValueRef<'_>) -> Option<String> {
    match v {
        ValueRef::Null | ValueRef::Integer(0) => Some(String::new()),
        ValueRef::Integer(i) => Some(i.to_string()),
        ValueRef::Text(t) => std::str::from_utf8(t).ok().map(str::to_string),
        _ => None,
    }
}

/// `json.loads(v or "{}")` of a column holding JSON text, or `None` where Python might read it otherwise.
fn json_column(v: ValueRef<'_>) -> Option<Value> {
    match v {
        ValueRef::Null | ValueRef::Text([]) | ValueRef::Integer(0) => Some(Value::Object(Map::new())),
        // text Python's json refuses as well is caught by candidate_display_fields: {}
        ValueRef::Text(t) => crate::native_scene_review::loads(std::str::from_utf8(t).ok()?)?.or_else(|| Some(Value::Object(Map::new()))),
        _ => None, // json.loads reads bytes, and refuses a number with an error the caller catches
    }
}

/// `list_for_site`'s `norm`: NFKD, casefold, the combining marks dropped, white space made single spaces. Plain text only (see `plain`).
pub(crate) fn norm(s: &str) -> Option<String> {
    if !plain(s) {
        return None;
    }
    let nfkd: String = s.nfkd().collect();
    let folded: String = casefold(&nfkd).chars().filter(|&c| canonical_combining_class(c) == 0).collect();
    Some(folded.split(' ').filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" "))
}

/// `candidate_display_fields(suggestion)`.
pub(crate) fn display_fields(row: &Row<'_>) -> ax_db::rusqlite::Result<Option<Map<String, Value>>> {
    let Some(payload) = json_column(row.get_ref("payload")?) else { return Ok(None) };
    let payload = match payload {
        Value::Object(o) => o,
        _ => Map::new(),
    };
    let mut names: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let people = first(&payload, &["performer_details", "performers"]).cloned();
    let people = match people {
        Some(Value::String(s)) => vec![Value::String(s)],
        Some(Value::Array(items)) => items,
        _ => Vec::new(), // a dict, a number: not a list of names
    };
    for item in &people {
        let name = match item {
            Value::Object(o) => text_or_empty(o.get("name")),
            other => text_or_empty(Some(other)),
        };
        let Some(name) = name else { return Ok(None) };
        let name = py_strip(&name);
        if name.is_empty() {
            continue;
        }
        if !plain(name) {
            return Ok(None); // casefold() beyond the characters checked here
        }
        let key = casefold(name).split(' ').filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
        if seen.insert(key) {
            names.push(name.to_string());
        }
    }
    let Some(mut url) = text_or_empty(first(&payload, &["profile", "url"])).map(|u| py_strip(&u).to_string()) else { return Ok(None) };
    if url.is_empty() {
        if let Some(Value::Object(links)) = payload.get("links") {
            let Some(u) = text_or_empty(first(links, &["scene", "url"])) else { return Ok(None) };
            url = py_strip(&u).to_string();
        }
    }
    let lower = url.to_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        url.clear();
    }
    let record_column = row.get_ref("provider_record_id")?;
    let record = match record_column {
        ValueRef::Null | ValueRef::Integer(0) | ValueRef::Text([]) => stripped_or_none(payload.get("id")),
        other => column_text(other).map(|s| {
            let s = py_strip(&s);
            if s.is_empty() {
                Value::Null
            } else {
                Value::from(s)
            }
        }),
    };
    let fields = [
        ("candidate_title", stripped_or_none(payload.get("title"))),
        ("candidate_performers", Some(Value::from(names))),
        ("candidate_studio", stripped_or_none(first(&payload, &["studio", "site"]))),
        ("provider_site", stripped_or_none(first(&payload, &["site", "studio"]))),
        ("provider_site_url", stripped_or_none(first(&payload, &["site_url", "studio_url"]))),
        ("website_variant_conflict", Some(Value::from(truthy(payload.get("_archive_website_variant_conflict"))))),
        ("release_date", stripped_or_none(first(&payload, &["date", "release_date", "production_date"]))),
        ("provider_record_id", record),
        ("provider_url", Some(if url.is_empty() { Value::Null } else { Value::from(url) })),
    ];
    let mut out = Map::new();
    for (k, v) in fields {
        let Some(v) = v else { return Ok(None) };
        out.insert(k.to_string(), v);
    }
    Ok(Some(out))
}

/// The route's own part: each suggestion's video from the library, and the fields the page shows. `None` hands the request to Python.
fn answer(c: &Connection, ids: &[i64]) -> ax_db::rusqlite::Result<Option<Vec<Value>>> {
    let mut suggestion = c.prepare("SELECT * FROM metadata_suggestions WHERE id=?")?;
    let mut media = c.prepare("SELECT id, source_channel, source_message_id, filename, title, duration, size FROM archive_x_library_media WHERE id=?")?;
    let mut out = Vec::new();
    for &id in ids {
        let mut rows = suggestion.query([id])?;
        let Some(r) = rows.next()? else { return Ok(None) };
        let ValueRef::Integer(video) = r.get_ref("video_id")? else { return Ok(None) };
        let mut found = media.query([video])?;
        let Some(m) = found.next()? else { continue };
        let mut item = Map::new();
        for (key, v) in [
            ("suggestion_id", r.get_ref("id")?),
            ("media_id", m.get_ref(0)?),
            ("channel_id", m.get_ref(1)?),
            ("message_id", m.get_ref(2)?),
            ("filename", m.get_ref(3)?),
            ("title", m.get_ref(4)?),
        ] {
            let Some(v) = python_json_value(v) else { return Ok(None) };
            item.insert(key.to_string(), v);
        }
        let (Some(duration), Some(size)) = (float_or_zero(m.get_ref(5)?), int_or_zero(m.get_ref(6)?)) else { return Ok(None) };
        item.insert("duration".into(), Value::from(duration));
        item.insert("size".into(), Value::from(size));
        for key in ["confidence", "score", "provider", "reason"] {
            let Some(v) = python_json_value(r.get_ref(key)?) else { return Ok(None) };
            item.insert(key.to_string(), v);
        }
        let Some(fields) = display_fields(r)? else { return Ok(None) };
        item.extend(fields);
        out.push(Value::Object(item));
    }
    Ok(Some(out))
}

/// `list_for_performer(db, performer_id, status="PENDING")`.
fn for_performer(c: &Connection, pid: i64) -> ax_db::rusqlite::Result<Option<Vec<i64>>> {
    let mut stmt = c.prepare(
        "SELECT ms.id, ms.video_id FROM metadata_suggestions ms
         WHERE ms.id IN (
               SELECT id FROM metadata_suggestions WHERE status=?1 AND suggested_performer_id=?2
               UNION
               SELECT msp.suggestion_id FROM metadata_suggestion_performers msp
                 JOIN metadata_suggestions m2 ON m2.id=msp.suggestion_id
                WHERE msp.performer_id=?2 AND m2.status=?1)
           AND NOT EXISTS (
               SELECT 1 FROM metadata_entity_suggestion_decisions d
               WHERE d.video_id=ms.video_id AND d.entity_type='performer'
                 AND d.entity_id=?2 AND d.decision='REJECTED'
           )
           AND NOT EXISTS (
               SELECT 1 FROM metadata_mapping_locks ml
               WHERE ml.video_id=ms.video_id AND ml.field='performer' AND ml.locked=1
           )
           AND NOT EXISTS (
               SELECT 1 FROM video_performers vp
               WHERE vp.video_id=ms.video_id AND vp.performer_id=?2
           )
           AND NOT EXISTS (
               SELECT 1 FROM local_video_performers lvp
               WHERE lvp.video_id=ms.video_id AND lvp.performer_id=?2
           )
         ORDER BY COALESCE(ms.score,0) DESC, ms.id DESC",
    )?;
    let mut rows = stmt.query(("PENDING", pid))?;
    // one per video, the best ranked first
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let (ValueRef::Integer(id), ValueRef::Integer(video)) = (r.get_ref(0)?, r.get_ref(1)?) else { return Ok(None) };
        if seen.insert(video) {
            out.push(id);
        }
    }
    Ok(Some(out))
}

/// The ids of a one-column query, or `None` where one is not an integer (`int()` of it would fail or read it its own way).
fn id_set(c: &Connection, sql: &str, param: Option<i64>) -> ax_db::rusqlite::Result<Option<HashSet<i64>>> {
    let mut stmt = c.prepare(sql)?;
    let mut rows = match param {
        Some(p) => stmt.query([p])?,
        None => stmt.query([])?,
    };
    let mut out = HashSet::new();
    while let Some(r) = rows.next()? {
        let ValueRef::Integer(i) = r.get_ref(0)? else { return Ok(None) };
        out.insert(i);
    }
    Ok(Some(out))
}

/// `list_for_site(db, site_id, status="PENDING")`; `Some(vec![])` when the studio is not there (or not in this mode).
fn for_site(c: &Connection, sid: i64) -> ax_db::rusqlite::Result<Option<Vec<i64>>> {
    let site = c
        .query_row("SELECT name, provider_ids FROM studios WHERE id=?", [sid], |r| Ok((column_text(r.get_ref(0)?), json_column(r.get_ref(1)?))))
        .optional()?;
    let Some((name, ids)) = site else { return Ok(Some(Vec::new())) };
    let (Some(name), Some(ids)) = (name, ids) else { return Ok(None) };
    let ids = match ids {
        Value::Object(o) => o,
        _ => Map::new(),
    };
    let Some(site_name) = norm(&name) else { return Ok(None) };
    // {str(v) for v in site_provider_ids.values() if v is not None}
    let mut values: HashSet<String> = HashSet::new();
    for v in ids.values().filter(|v| !v.is_null()) {
        let Some(s) = py_str(v) else { return Ok(None) };
        values.insert(s);
    }
    let Some(associated) = id_set(c, "SELECT suggestion_id FROM metadata_suggestion_studios WHERE studio_id=?", Some(sid))? else { return Ok(None) };
    let Some(rejected) = id_set(c, "SELECT video_id FROM metadata_entity_suggestion_decisions WHERE entity_type='studio' AND entity_id=? AND decision='REJECTED'", Some(sid))?
    else {
        return Ok(None);
    };
    let Some(locked) = id_set(c, "SELECT video_id FROM metadata_mapping_locks WHERE field='site' AND locked=1", None)? else { return Ok(None) };
    let Some(linked) = id_set(c, "SELECT video_id FROM video_studios WHERE studio_id=?", Some(sid))? else { return Ok(None) };
    let mut stmt = c.prepare("SELECT id, video_id, provider, payload FROM metadata_suggestions WHERE status='PENDING' ORDER BY score DESC, id")?;
    let mut rows = stmt.query([])?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let Some(Value::Object(payload)) = json_column(r.get_ref(3)?) else { return Ok(None) }; // a list or number: payload.get fails in Python
        let Some(provider) = column_text(r.get_ref(2)?).map(|p| py_strip(&p).to_string()) else { return Ok(None) };
        let Some(candidate_id) = text_or_empty(first(&payload, &["studio_id", "site_id"])).map(|s| py_strip(&s).to_string()) else { return Ok(None) };
        let Some(candidate_name) = text_or_empty(first(&payload, &["studio", "site"])).and_then(|s| norm(&s)) else { return Ok(None) };
        let (ValueRef::Integer(id), ValueRef::Integer(video)) = (r.get_ref(0)?, r.get_ref(1)?) else { return Ok(None) };
        let mut matched = associated.contains(&id);
        if !matched && !provider.is_empty() && !candidate_id.is_empty() {
            let Some(own) = text_or_empty(ids.get(&provider)) else { return Ok(None) };
            matched = own == candidate_id;
        }
        if !matched && !candidate_id.is_empty() && values.contains(&candidate_id) {
            matched = true;
        }
        if !matched && !site_name.is_empty() && !candidate_name.is_empty() && site_name == candidate_name {
            matched = true;
        }
        if matched && !linked.contains(&video) && !rejected.contains(&video) && !locked.contains(&video) && seen.insert(video) {
            out.push(id);
        }
    }
    Ok(Some(out))
}

impl Native {
    pub(crate) async fn suggested_videos(&self, studio: bool, id: i64, request: &HeaderMap) -> Option<Response<Body>> {
        let read = self
            .db
            .read(move |c| {
                let ids = if studio { for_site(c, id)? } else { for_performer(c, id)? };
                match ids {
                    Some(ids) => answer(c, &ids),
                    None => Ok(None),
                }
            })
            .await;
        let rows = match read {
            Ok(found) => found?,
            Err(e) => return self.reply(Err(e), request, "suggested videos"),
        };
        self.reply(Ok(Value::Array(rows)), request, "suggested videos")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_read_like_python() {
        // str(v or "") and str(v) in Python 3
        assert_eq!(text_or_empty(Some(&Value::from(0))).as_deref(), Some(""));
        assert_eq!(text_or_empty(Some(&Value::from(true))).as_deref(), Some("True"));
        assert_eq!(text_or_empty(Some(&serde_json::json!([]))).as_deref(), Some(""));
        assert_eq!(text_or_empty(Some(&serde_json::json!(["a"]))), None);
        assert_eq!(text_or_empty(Some(&serde_json::json!(1.5))), None);
        assert_eq!(py_str(&Value::from(false)).as_deref(), Some("False"));
        assert_eq!(norm(" Zoë   Studios ").as_deref(), Some("zoe studios"));
        assert_eq!(norm("STRAßE").as_deref(), Some("strasse"));
        assert_eq!(norm("Ωmega"), None);
    }
}
