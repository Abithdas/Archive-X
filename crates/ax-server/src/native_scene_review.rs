//! `GET /api/metadata/scene-match-review` (routes_media `scene_match_review_list`, with `routes._scene_match_review_unresolved_catalog`,
//! `entity_identity.mapped_video_entity_context`, `suggestions.candidate_mapping_conflicts` and `scene_links`): the pending provider
//! suggestions a person reviews, without the ones that contradict a performer or studio the video already has, and the videos still
//! missing a performer, a studio or an identification that no suggestion covers. Read-only.
//!
//! The suggestions, the unresolved videos and their channels are read on the filtered views, so each mode lists only its own videos, as in
//! Python. The conflict check reads a video's existing performers and studios through `main.`, because Python's reads the writer's
//! connection, which has no mode views. It only hides suggestions: no name it reads is shown.
//!
//! What could come out differently goes to Python: a parameter written in a form only `int()` reads (a plus, an underscore, other digits,
//! white space) and a repeated parameter; a payload or a list of aliases or provider ids that serde_json refuses where Python's `json` may
//! read it (NaN, Infinity, a `\u` escape, deep nesting); a value shown as it is that holds a float Python would spell its own way; a value
//! Python's `str()` spells its own way (a float, a list or an object where text is read); a name, alias or provider name outside the
//! characters whose `casefold()` and NFKD this port matches; and what Python fails on (a list of performers that is a number, evidence that
//! is not text, a message id `int()` refuses).

use std::collections::{HashMap, HashSet};

use ax_config::pyfmt::py_strip;
use ax_core::text::casefold;
use ax_db::rusqlite::types::ValueRef;
use ax_db::rusqlite::Connection;
use hyper::header::HeaderMap;
use hyper::Response;
use serde_json::{json, Map, Value};

use crate::native::{query_params, Native};
use crate::native_duplicates::{float_or_zero, int_or_zero};
use crate::native_library::py_int;
use crate::native_mapping::python_json_value;
use crate::native_performer_audit::{canonical_key, display_name, plain};
use crate::native_suggested::{column_text, first, norm, py_str, text_or_empty, truthy};
use crate::proxy::Body;

/// `routes.SCENE_MATCH_FIELD_STATUS_CTE`.
const FIELD_STATUS: &str = "
WITH media_field_status AS (
    SELECT m.id,
        CASE WHEN
            EXISTS (
                SELECT 1 FROM video_performers vp
                JOIN performers p ON p.id=vp.performer_id
                WHERE vp.video_id=m.id
                  AND LOWER(TRIM(COALESCE(p.name,''))) NOT IN ('unknown performer','unknown')
            )
            OR EXISTS (
                SELECT 1 FROM local_video_performers lvp
                JOIN performers p ON p.id=lvp.performer_id
                WHERE lvp.video_id=m.id
                  AND LOWER(TRIM(COALESCE(p.name,''))) NOT IN ('unknown performer','unknown')
            )
            THEN 0 ELSE 1 END AS missing_performer,
        CASE WHEN
            EXISTS (
                SELECT 1 FROM video_studios vs
                JOIN studios s ON s.id=vs.studio_id
                WHERE vs.video_id=m.id
                  AND LOWER(TRIM(COALESCE(s.name,''))) NOT IN ('unknown studio','unknown')
            )
            OR (
                TRIM(COALESCE(m.site_name,''))<>''
                AND LOWER(TRIM(COALESCE(m.site_name,''))) NOT IN ('unknown studio','unknown')
            )
            THEN 0 ELSE 1 END AS missing_studio,
        CASE WHEN
            UPPER(COALESCE(m.identification_state,'')) IN ('UNIDENTIFIED','PARTIAL','REPAIR','REJECTED')
            OR LOWER(COALESCE(m.metadata_source,'')) IN ('needs_review','unmatched','unidentified','partial')
            THEN 1 ELSE 0 END AS unresolved_state
    FROM media m
)
";

const UNRESOLVED: &str = "
        (fs.missing_performer=1 OR fs.missing_studio=1 OR fs.unresolved_state=1)
        AND NOT EXISTS (
            SELECT 1 FROM metadata_suggestions s
            WHERE s.video_id=m.id AND s.status='PENDING'
              AND UPPER(COALESCE(m.identification_state,'')) NOT IN ('MATCHED','VERIFIED')
        )
    ";

/// `mapped_video_entity_context`'s placeholders.
const UNKNOWN: [&str; 7] = ["unknown", "unknown performer", "unknown studio", "unknown site", "unknown channel", "n/a", "none"];

/// `scene_links.SCENE_PAGES` and `PROVIDER_NAMES`.
const SCENE_PAGES: [(&str, &str); 3] = [("stashdb", "https://stashdb.org/scenes/"), ("theporndb", "https://theporndb.net/scenes/"), ("tpdb", "https://theporndb.net/scenes/")];
const PROVIDER_NAMES: [(&str, &str); 3] = [("stashdb", "StashDB"), ("theporndb", "ThePornDB"), ("tpdb", "ThePornDB")];

struct Request {
    limit: usize,
    offset: usize,
    unresolved_limit: i64,
    unresolved_offset: i64,
    channel: String,
    field: &'static str,
}

/// The route's parameters; `None` for a form only Python reads.
fn parse(query: Option<&str>) -> Option<Request> {
    let params = query_params(query)?;
    // `int(q.get(k) or default)`, clamped; a value `int()` refuses is the default
    let number = |k: &str, default: i64, lo: i64, hi: i64| -> Option<i64> {
        let n = match params.get(k).map(String::as_str) {
            None | Some("") => default,
            Some(v) => match py_int(v)? {
                Ok(n) => n,
                Err(()) => return Some(default),
            },
        };
        Some(n.clamp(lo, hi))
    };
    let channel: String = py_strip(params.get("unresolved_channel_id").map(String::as_str).unwrap_or("")).chars().take(128).collect();
    let field = py_strip(params.get("unresolved_missing_field").map(String::as_str).unwrap_or("all")).to_lowercase();
    Some(Request {
        limit: number("limit", 250, 1, 500)? as usize,
        offset: number("offset", 0, 0, 1_000_000)? as usize,
        unresolved_limit: number("unresolved_limit", 100, 1, 250)?,
        unresolved_offset: number("unresolved_offset", 0, 0, 1_000_000)?,
        channel,
        field: match field.as_str() {
            "performer" => "performer",
            "studio" => "studio",
            _ => "all",
        },
    })
}

/// `json.loads(text)`: `Some(Some(v))` read, `Some(None)` refused by Python too (the caller's fallback), `None` where serde_json refuses
/// what Python's `json` may read (NaN and Infinity, a `\u` escape serde_json refuses such as a lone surrogate, nesting past serde's limit).
pub(crate) fn loads(text: &str) -> Option<Option<Value>> {
    match serde_json::from_str(text) {
        Ok(v) => Some(Some(v)),
        Err(_) => {
            let deep = text.bytes().filter(|b| matches!(b, b'[' | b'{')).count() >= 100;
            (!(text.contains("NaN") || text.contains("Infinity") || text.contains("\\u") || deep)).then_some(None)
        }
    }
}

/// `json.loads(row["payload"] or "{}")` as a dict, `{}` when Python's `json` refuses it or it is not an object.
fn payload_of(v: ValueRef<'_>) -> Option<Map<String, Value>> {
    let text = match v {
        ValueRef::Null | ValueRef::Integer(_) | ValueRef::Real(_) => return Some(Map::new()), // "{}", or a TypeError the route catches
        ValueRef::Text(t) => std::str::from_utf8(t).ok()?,
        ValueRef::Blob(_) => return None, // json.loads reads bytes too
    };
    Some(match loads(if text.is_empty() { "{}" } else { text })? {
        Some(Value::Object(o)) => o,
        _ => Map::new(),
    })
}

/// `entity_identity._load_json(value, default)`: the JSON when it is of the default's kind, else the default.
fn load_json(v: ValueRef<'_>, want_list: bool) -> Option<Value> {
    let empty = if want_list { Value::Array(Vec::new()) } else { Value::Object(Map::new()) };
    let text = match v {
        ValueRef::Null | ValueRef::Integer(_) | ValueRef::Real(_) | ValueRef::Text([]) => return Some(empty),
        ValueRef::Text(t) => std::str::from_utf8(t).ok()?,
        ValueRef::Blob(_) => return None,
    };
    Some(match loads(text)? {
        Some(v @ Value::Array(_)) if want_list => v,
        Some(v @ Value::Object(_)) if !want_list => v,
        _ => empty,
    })
}

/// A value shown as Python's `json` would write it: no float spelled otherwise by Python's `repr` (an exponent, `-0.0`, a big integer
/// that serde_json read as a float).
pub(crate) fn fits(v: &Value) -> bool {
    match v {
        Value::Number(n) if !(n.is_i64() || n.is_u64()) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            f.is_finite() && ((f == 0.0 && f.is_sign_positive()) || (f.abs() >= 1e-4 && f.abs() < 1e16))
        }
        Value::Array(a) => a.iter().all(fits),
        Value::Object(o) => o.values().all(fits),
        _ => true,
    }
}

/// A value shown as it is: `None` (to Python) where it does not fit.
fn shown(v: Option<&Value>) -> Option<Value> {
    let v = v.cloned().unwrap_or(Value::Null);
    fits(&v).then_some(v)
}

/// `a or b or ...`: the first true value, else the last one.
fn either<'a>(payload: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    first(payload, keys).or_else(|| payload.get(*keys.last()?))
}

/// Python's truth of a column value.
fn column_truthy(v: ValueRef<'_>) -> bool {
    match v {
        ValueRef::Null => false,
        ValueRef::Integer(i) => i != 0,
        ValueRef::Real(f) => f != 0.0,
        ValueRef::Text(t) | ValueRef::Blob(t) => !t.is_empty(),
    }
}

/// `values(raw)` of `candidate_mapping_conflicts`: a list's items, else the value itself unless it is None or "".
fn values(v: Option<&Value>) -> Vec<&Value> {
    match v {
        Some(Value::Array(a)) => a.iter().collect(),
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(s)) if s.is_empty() => Vec::new(),
        Some(other) => vec![other],
    }
}

/// `canonical_key(text)`, for the characters this port matches.
fn key(text: &str) -> Option<String> {
    plain(text).then(|| canonical_key(text))
}

/// `normalized_name(text)`, for the characters this port matches.
fn normalized(text: &str) -> Option<String> {
    norm(&display_name(text))
}

/// `str(source or "").strip().casefold()`, for the characters this port matches.
fn source_key(source: &str) -> Option<String> {
    let s = py_strip(source);
    plain(s).then(|| casefold(s))
}

type Ids = HashMap<String, HashSet<String>>;

/// `add_ids(target, source, raw_ids)`: `None` where a value is spelled by Python's `str()` its own way.
fn add_ids(target: &mut Ids, source: &str, raw_ids: Option<&Value>) -> Option<()> {
    let source = source_key(source)?;
    if source.is_empty() {
        return Some(());
    }
    for raw in values(raw_ids) {
        let value = text_or_empty(Some(raw))?;
        let value = py_strip(&value);
        if !value.is_empty() {
            target.entry(source.clone()).or_default().insert(value.to_string());
        }
    }
    Some(())
}

/// `mapped_video_entity_context`, as far as the conflict check uses it: the canonical keys of the names (empty keys left out, as its
/// `unique` does) and the provider ids, of performers and of studios.
#[derive(Default)]
pub(crate) struct Context {
    performer_keys: HashSet<String>,
    performer_ids: Ids,
    studio_keys: HashSet<String>,
    studio_ids: Ids,
}

/// `display_name(str(v or ""))` of a column, and whether it is a name (not empty, not a placeholder); `None` hands off.
fn known_name(v: ValueRef<'_>) -> Option<Option<String>> {
    let name = display_name(&column_text(v)?);
    if name.is_empty() {
        return Some(None);
    }
    let n = normalized(&name)?;
    Some((!UNKNOWN.contains(&n.as_str())).then_some(name))
}

/// The aliases of a row that `mapped_video_entity_context` adds: text items, not empty, not a placeholder.
fn aliases(v: ValueRef<'_>, keys: &mut HashSet<String>) -> Option<()> {
    let Value::Array(items) = load_json(v, true)? else { return Some(()) };
    for item in &items {
        let Value::String(s) = item else { continue };
        let name = display_name(s);
        if name.is_empty() || UNKNOWN.contains(&normalized(s)?.as_str()) {
            continue;
        }
        keys.insert(key(&name)?);
    }
    Some(())
}

/// `collect_provider_ids(target, raw)`.
fn collect_ids(v: ValueRef<'_>, target: &mut Ids) -> Option<()> {
    let Value::Object(map) = load_json(v, false)? else { return Some(()) };
    for (source, raw) in &map {
        let source = source_key(source)?;
        if source.is_empty() {
            continue;
        }
        // _provider_id_values: one or many, `str(item or "").strip()`, not empty
        let items: Vec<&Value> = match raw {
            Value::Array(a) => a.iter().collect(),
            other => vec![other],
        };
        let mut found = Vec::new();
        for item in items {
            let text = text_or_empty(Some(item))?;
            let text = py_strip(&text);
            if !text.is_empty() {
                found.push(text.to_string());
            }
        }
        if !found.is_empty() {
            target.entry(source).or_default().extend(found);
        }
    }
    Some(())
}

pub(crate) fn context(c: &Connection, video: i64) -> ax_db::rusqlite::Result<Option<Context>> {
    let mut ctx = Context::default();
    let mut names = Vec::new();
    let mut stmt = c.prepare_cached(
        "SELECT DISTINCT p.id, p.name, p.aliases, p.provider_ids FROM main.performers p WHERE p.id IN (
           SELECT performer_id FROM main.video_performers WHERE video_id=?1
           UNION SELECT performer_id FROM main.local_video_performers WHERE video_id=?1) ORDER BY p.name",
    )?;
    let mut rows = stmt.query([video])?;
    while let Some(r) = rows.next()? {
        let Some(name) = known_name(r.get_ref(1)?) else { return Ok(None) };
        let Some(name) = name else { continue };
        names.push(name);
        let mut alias_keys = HashSet::new();
        if aliases(r.get_ref(2)?, &mut alias_keys).is_none() || collect_ids(r.get_ref(3)?, &mut ctx.performer_ids).is_none() {
            return Ok(None);
        }
        ctx.performer_keys.extend(alias_keys);
    }
    for name in names {
        let Some(k) = key(&name) else { return Ok(None) };
        ctx.performer_keys.insert(k);
    }
    let mut stmt = c.prepare_cached(
        "SELECT DISTINCT s.id, s.name, s.aliases, s.provider_ids FROM main.studios s JOIN main.video_studios vs ON vs.studio_id=s.id \
         WHERE vs.video_id=?1 ORDER BY s.name",
    )?;
    let mut rows = stmt.query([video])?;
    while let Some(r) = rows.next()? {
        let Some(name) = known_name(r.get_ref(1)?) else { return Ok(None) };
        if let Some(name) = name {
            let Some(k) = key(&name) else { return Ok(None) };
            ctx.studio_keys.insert(k);
        }
        let mut alias_keys = HashSet::new();
        if aliases(r.get_ref(2)?, &mut alias_keys).is_none() || collect_ids(r.get_ref(3)?, &mut ctx.studio_ids).is_none() {
            return Ok(None);
        }
        ctx.studio_keys.extend(alias_keys);
    }
    let mut stmt = c.prepare_cached("SELECT site_name FROM main.media WHERE id=?1")?;
    let mut rows = stmt.query([video])?;
    if let Some(r) = rows.next()? {
        let Some(name) = known_name(r.get_ref(0)?) else { return Ok(None) };
        if let Some(name) = name {
            let Some(k) = key(&name) else { return Ok(None) };
            ctx.studio_keys.insert(k);
        }
    }
    // unique() keeps only names whose key is not empty
    ctx.performer_keys.remove("");
    ctx.studio_keys.remove("");
    Ok(Some(ctx))
}

fn overlap(known: &Ids, candidate: &Ids) -> bool {
    candidate.iter().any(|(source, ids)| known.get(source).is_some_and(|k| !k.is_disjoint(ids)))
}

/// `str(v or "")`, then a canonical key added to `names` when not empty (`also_empty` adds an empty key too, as the name of a performer
/// does: it then counts as a clue that matches nothing).
fn add_name(names: &mut HashSet<String>, v: Option<&Value>, also_empty: bool) -> Option<()> {
    let text = text_or_empty(v)?;
    let text = py_strip(&text);
    if text.is_empty() {
        return Some(());
    }
    let k = key(text)?;
    if also_empty || !k.is_empty() {
        names.insert(k);
    }
    Some(())
}

/// `candidate_mapping_conflicts(...)` is not empty; `None` hands off.
pub(crate) fn conflicts(ctx: &Context, candidate: &Map<String, Value>) -> Option<bool> {
    let provider = text_or_empty(first(candidate, &["source", "provider"]))?;
    let provider = py_strip(&provider).to_string();
    if !ctx.performer_keys.is_empty() {
        let raw = first(candidate, &["performer_details", "performers"]);
        let people: Vec<&Value> = match raw {
            Some(v @ (Value::String(_) | Value::Object(_))) => vec![v],
            Some(Value::Array(a)) => a.iter().collect(),
            _ => Vec::new(),
        };
        let (mut names, mut ids) = (HashSet::new(), Ids::new());
        for raw in people {
            let wrapped;
            let person = match raw {
                Value::Object(o) => o,
                other => {
                    wrapped = Map::from_iter([("name".to_string(), other.clone())]);
                    &wrapped
                }
            };
            let name = text_or_empty(person.get("name"))?;
            let name = py_strip(&name);
            if !name.is_empty() {
                names.insert(key(name)?); // an empty key too: a clue that matches nothing
            }
            for alias in values(first(person, &["aliases"])) {
                add_name(&mut names, Some(alias), false)?;
            }
            if let Some(Value::Object(by_source)) = person.get("provider_ids") {
                for (source, raw_id) in by_source {
                    add_ids(&mut ids, source, Some(raw_id))?;
                }
            }
            let source = match first(person, &["provider"]) {
                Some(v) => text_or_empty(Some(v))?,
                None => provider.clone(),
            };
            add_ids(&mut ids, &source, either(person, &["provider_id", "id"]))?;
        }
        let clues = !(names.is_empty() && ids.is_empty());
        if clues && ctx.performer_keys.is_disjoint(&names) && !overlap(&ctx.performer_ids, &ids) {
            return Some(true);
        }
    }
    if !ctx.studio_keys.is_empty() {
        let (mut names, mut ids) = (HashSet::new(), Ids::new());
        for field in ["studio", "site"] {
            for raw in values(candidate.get(field)) {
                match raw {
                    Value::Object(item) => {
                        add_name(&mut names, item.get("name"), true)?;
                        for alias in values(first(item, &["aliases"])) {
                            add_name(&mut names, Some(alias), false)?;
                        }
                    }
                    other => add_name(&mut names, Some(other), true)?,
                }
            }
        }
        if let Some(Value::Object(by_source)) = candidate.get("studio_provider_ids") {
            for (source, raw_id) in by_source {
                add_ids(&mut ids, source, Some(raw_id))?;
            }
        }
        let empty = Map::new();
        let provenance = match candidate.get("field_provenance") {
            Some(Value::Object(o)) => o,
            _ => &empty,
        };
        for (field, id) in [("studio_id", "studio_id"), ("site_id", "site_id")] {
            let source = match first(provenance, &[field]) {
                Some(v) => py_str(v)?,
                None => provider.clone(),
            };
            add_ids(&mut ids, &source, candidate.get(id))?;
        }
        let clues = !(names.is_empty() && ids.is_empty());
        if clues && ctx.studio_keys.is_disjoint(&names) && !overlap(&ctx.studio_ids, &ids) {
            return Some(true);
        }
    }
    Some(false)
}

/// `scene_links._http`: the text stripped when it is an http(s) address, else "". Only text can be one.
fn http(v: &Value) -> Option<&str> {
    let Value::String(s) = v else { return None };
    let s = py_strip(s);
    let b = s.as_bytes();
    let web = (b.len() >= 7 && b[..7].eq_ignore_ascii_case(b"http://")) || (b.len() >= 8 && b[..8].eq_ignore_ascii_case(b"https://"));
    web.then_some(s)
}

/// `scene_links._urls`: every value that may hold an address, in order.
fn urls<'a>(v: &'a Value, out: &mut Vec<&'a Value>) {
    match v {
        Value::String(_) => out.push(v),
        Value::Object(o) => match first(o, &["url", "src", "image"]) {
            Some(direct) => out.push(direct),
            None => o.values().for_each(|x| urls(x, out)),
        },
        Value::Array(a) => a.iter().for_each(|x| urls(x, out)),
        _ => {}
    }
}

/// `provider_scene_images(payload)`.
fn scene_images(payload: &Map<String, Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for key in ["image", "thumbnail", "poster", "background", "images"] {
        let mut found = Vec::new();
        if let Some(v) = payload.get(key) {
            urls(v, &mut found);
        }
        for raw in found {
            if let Some(url) = http(raw) {
                if !out.iter().any(|u| u == url) {
                    out.push(url.to_string());
                }
            }
            if out.len() >= 6 {
                return out;
            }
        }
    }
    out
}

/// `provider_scene_url(provider, record_id, payload) or None`.
fn scene_url(provider: &str, record: ValueRef<'_>, payload: &Map<String, Value>) -> Option<Value> {
    for key in ["profile", "url"] {
        if let Some(url) = payload.get(key).and_then(http) {
            return Some(Value::from(url));
        }
    }
    if let Some(Value::Object(links)) = payload.get("links") {
        if let Some(url) = links.values().find_map(http) {
            return Some(Value::from(url));
        }
    }
    let lower = py_strip(provider).to_lowercase();
    let Some((_, page)) = SCENE_PAGES.iter().find(|(name, _)| *name == lower) else { return Some(Value::Null) };
    let rid = if column_truthy(record) { column_text(record)? } else { text_or_empty(payload.get("id"))? };
    let rid = py_strip(&rid);
    Some(if rid.is_empty() || rid.contains('/') { Value::Null } else { Value::from(format!("{page}{rid}")) })
}

/// `"; ".join(evidence.get("evidence") or [])`; `None` where Python fails on it.
fn evidence_text(v: Option<&Value>) -> Option<String> {
    if !truthy(v) {
        return Some(String::new());
    }
    Some(match v? {
        Value::Array(items) => items.iter().map(|i| i.as_str().map(str::to_string)).collect::<Option<Vec<_>>>()?.join("; "),
        Value::String(s) => s.chars().map(String::from).collect::<Vec<_>>().join("; "),
        Value::Object(o) => o.keys().cloned().collect::<Vec<_>>().join("; "),
        _ => return None,
    })
}

/// The names `[str(p.get("name") or "") if dict else str(p) for p in (... or [])]`.
fn performers(payload: &Map<String, Value>) -> Option<Vec<String>> {
    let Some(raw) = first(payload, &["performer_details", "performers"]) else { return Some(Vec::new()) };
    match raw {
        Value::Array(items) => items
            .iter()
            .map(|p| match p {
                Value::Object(o) => text_or_empty(o.get("name")),
                other => py_str(other),
            })
            .collect(),
        Value::String(s) => Some(s.chars().map(String::from).collect()),
        Value::Object(o) => Some(o.keys().cloned().collect()),
        _ => None, // a number is not iterable
    }
}

/// Python's `round(x, 1)`.
fn round1(x: f64) -> f64 {
    format!("{x:.1}").parse().unwrap_or(x)
}

fn missing_fields(performer: ValueRef<'_>, studio: ValueRef<'_>) -> Option<Vec<&'static str>> {
    let mut out = Vec::new();
    for (name, v) in [("performer", performer), ("studio", studio)] {
        if int_or_zero(v)? != 0 {
            out.push(name);
        }
    }
    Some(out)
}

fn item(r: &ax_db::rusqlite::Row<'_>, payload: &Map<String, Value>) -> ax_db::rusqlite::Result<Option<Value>> {
    let col = |name: &str| r.get_ref(name);
    let (ValueRef::Integer(suggestion), ValueRef::Integer(media)) = (col("suggestion_id")?, col("media_id")?) else { return Ok(None) };
    let empty = Map::new();
    let evidence = match payload.get("_archive_match") {
        Some(Value::Object(o)) => o,
        _ => &empty,
    };
    let reason_column = col("reason")?;
    let row_reason = if column_truthy(reason_column) { python_json_value(reason_column).map(Some) } else { Some(None) };
    let Some(row_reason) = row_reason else { return Ok(None) };
    let reason = match (&row_reason, first(payload, &["_archive_reason"])) {
        (Some(v), _) => Some(v.clone()),
        (None, Some(v)) => shown(Some(v)),
        (None, None) => Some(Value::from("Candidate needs review")),
    };
    let signals = match first(evidence, &["evidence_text"]) {
        Some(v) => shown(Some(v)),
        None => match evidence_text(evidence.get("evidence")) {
            None => None,
            Some(s) if !s.is_empty() => Some(Value::from(s)),
            Some(_) => Some(row_reason.clone().unwrap_or_else(|| Value::from("No strong clue agreement"))),
        },
    };
    let Some(score) = float_or_zero(col("score")?) else { return Ok(None) };
    let score = if score < 1.0 { score } else { 1.0 };
    let score = if score > 0.0 { score } else { 0.0 };
    let Some(duration) = float_or_zero(col("duration")?) else { return Ok(None) };
    let Some(channel) = column_text(col("source_channel")?) else { return Ok(None) };
    let Some(message) = int_or_zero(col("source_message_id")?) else { return Ok(None) };
    let Some(provider) = column_text(col("provider")?) else { return Ok(None) };
    let stripped = py_strip(&provider);
    let provider_name = match PROVIDER_NAMES.iter().find(|(k, _)| *k == stripped.to_lowercase()) {
        Some((_, label)) => Value::from(*label),
        None if stripped.is_empty() => Value::Null,
        None => Value::from(stripped),
    };
    let Some(url) = scene_url(&provider, col("provider_record_id")?, payload) else { return Ok(None) };
    let Some(names) = performers(payload) else { return Ok(None) };
    let Some(missing) = missing_fields(col("missing_performer")?, col("missing_studio")?) else { return Ok(None) };
    let title_column = col("channel_title")?;
    let channel_title = if column_truthy(title_column) { python_json_value(title_column) } else { Some(Value::from("Unknown channel")) };
    let raw = |name: &str| -> ax_db::rusqlite::Result<Option<Value>> { Ok(python_json_value(r.get_ref(name)?)) };
    let fields: Vec<(&str, Option<Value>)> = vec![
        ("suggestion_id", Some(Value::from(suggestion))),
        ("media_id", Some(Value::from(media))),
        ("provider", raw("provider")?),
        ("provider_record_id", raw("provider_record_id")?),
        ("confidence", raw("confidence")?),
        ("score", Some(json!(round1(score * 100.0)))),
        ("reason", reason),
        ("signals", signals),
        ("dimension_scores", if truthy(evidence.get("dimension_scores")) { shown(evidence.get("dimension_scores")) } else { Some(json!({})) }),
        ("filename", raw("filename")?),
        ("local_title", raw("local_title")?),
        ("duration", Some(json!(duration))),
        ("candidate_title", shown(payload.get("title"))),
        ("missing_fields", Some(json!(missing))),
        ("performers", Some(json!(names))),
        ("studio", shown(either(payload, &["studio", "site"]))),
        ("provider_site", shown(either(payload, &["site", "studio"]))),
        ("provider_site_url", shown(either(payload, &["site_url", "studio_url"]))),
        ("website_variant_conflict", Some(Value::from(truthy(payload.get("_archive_website_variant_conflict"))))),
        ("release_date", shown(either(payload, &["date", "release_date", "production_date"]))),
        ("provider_image", shown(either(payload, &["image", "thumbnail"]))),
        ("provider_images", Some(json!(scene_images(payload)))),
        ("provider_url", Some(url)),
        ("provider_name", Some(provider_name)),
        (
            "local_grid_url",
            Some(if !channel.is_empty() && message != 0 { Value::from(format!("/api/play/preview-grid/{channel}/{message}")) } else { Value::Null }),
        ),
        ("channel_id", Some(Value::from(channel))),
        ("channel_title", channel_title),
        ("message_id", Some(Value::from(message))),
        ("created_at", raw("created_at")?),
    ];
    let mut out = Map::new();
    for (k, v) in fields {
        let Some(v) = v else { return Ok(None) };
        out.insert(k.to_string(), v);
    }
    Ok(Some(Value::Object(out)))
}

/// A row as Python's `dict(row)`: every column by its name, in order.
fn row_map(r: &ax_db::rusqlite::Row<'_>, names: &[String]) -> ax_db::rusqlite::Result<Option<Map<String, Value>>> {
    let mut m = Map::new();
    for (i, name) in names.iter().enumerate() {
        let Some(v) = python_json_value(r.get_ref(i)?) else { return Ok(None) };
        m.insert(name.clone(), v);
    }
    Ok(Some(m))
}

/// The total, the page of videos and the channels.
type Unresolved = (i64, Vec<Value>, Vec<Value>);

/// `_scene_match_review_unresolved_catalog`.
fn unresolved(c: &Connection, q: &Request) -> ax_db::rusqlite::Result<Option<Unresolved>> {
    let mut filter = UNRESOLVED.to_string();
    let mut params: Vec<ax_db::rusqlite::types::Value> = Vec::new();
    if !q.channel.is_empty() {
        filter.push_str("\n        AND CAST(m.source_channel AS TEXT)=?");
        params.push(q.channel.clone().into());
    }
    match q.field {
        "performer" => filter.push_str("\n        AND fs.missing_performer=1"),
        "studio" => filter.push_str("\n        AND fs.missing_studio=1"),
        _ => {}
    }
    let total: Option<i64> = c.query_row(
        &format!("{FIELD_STATUS}SELECT COUNT(*) FROM media m JOIN media_field_status fs ON fs.id=m.id WHERE {filter}"),
        ax_db::rusqlite::params_from_iter(params.iter()),
        |r| r.get(0),
    )?;
    let mut page_params = params.clone();
    page_params.push(q.unresolved_limit.into());
    page_params.push(q.unresolved_offset.into());
    let mut stmt = c.prepare(&format!(
        "{FIELD_STATUS}SELECT m.id AS media_id,m.source_channel AS channel_id,
                     COALESCE(NULLIF(TRIM(c.title),''),'Unknown channel') AS channel_title,
                     m.source_message_id AS message_id,m.filename,m.title,m.duration,
                     COALESCE(
                         NULLIF(CASE WHEN LOWER(TRIM(COALESCE(m.site_name,''))) NOT IN ('unknown studio','unknown')
                                     THEN TRIM(m.site_name) END,''),
                         (SELECT s.name FROM video_studios vs JOIN studios s ON s.id=vs.studio_id
                          WHERE vs.video_id=m.id
                            AND LOWER(TRIM(COALESCE(s.name,''))) NOT IN ('unknown studio','unknown')
                          ORDER BY s.name LIMIT 1)
                     ) AS studio_name,
                     m.identification_state,
                     fs.missing_performer,fs.missing_studio,fs.unresolved_state
               FROM media m JOIN media_field_status fs ON fs.id=m.id
               LEFT JOIN channels c ON CAST(c.telegram_id AS TEXT)=CAST(m.source_channel AS TEXT)
              WHERE {filter}
              ORDER BY CASE UPPER(COALESCE(m.identification_state,''))
                           WHEN 'REPAIR' THEN 0 WHEN 'PARTIAL' THEN 1
                           WHEN 'UNIDENTIFIED' THEN 2 ELSE 3 END,
                       m.id ASC
              LIMIT ? OFFSET ?"
    ))?;
    let names: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
    let mut rows = Vec::new();
    let mut found = stmt.query(ax_db::rusqlite::params_from_iter(page_params.iter()))?;
    while let Some(r) = found.next()? {
        let ValueRef::Integer(id) = r.get_ref(0)? else { return Ok(None) };
        let Some(m) = row_map(r, &names)? else { return Ok(None) };
        let Some(missing) = missing_fields(r.get_ref("missing_performer")?, r.get_ref("missing_studio")?) else { return Ok(None) };
        rows.push((id, m, missing));
    }
    let mut stmt = c.prepare(&format!(
        "{FIELD_STATUS}SELECT DISTINCT CAST(m.source_channel AS TEXT) AS channel_id,
                     COALESCE(NULLIF(TRIM(c.title),''),'Unknown channel') AS title
              FROM media m JOIN media_field_status fs ON fs.id=m.id
              LEFT JOIN channels c ON CAST(c.telegram_id AS TEXT)=CAST(m.source_channel AS TEXT)
              WHERE {UNRESOLVED}
                AND TRIM(COALESCE(m.source_channel,''))<>''
              ORDER BY LOWER(COALESCE(NULLIF(TRIM(c.title),''),'Unknown channel')),channel_id"
    ))?;
    let names: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
    let mut channels = Vec::new();
    let mut found = stmt.query([])?;
    while let Some(r) = found.next()? {
        let Some(m) = row_map(r, &names)? else { return Ok(None) };
        channels.push(Value::Object(m));
    }
    let mut by_video: HashMap<i64, Vec<Value>> = HashMap::new();
    if !rows.is_empty() {
        let marks = vec!["?"; rows.len()].join(",");
        let mut stmt = c.prepare(&format!(
            "SELECT video_id,name FROM (
                    SELECT DISTINCT vp.video_id AS video_id,p.name AS name
                    FROM video_performers vp JOIN performers p ON p.id=vp.performer_id
                    WHERE vp.video_id IN ({marks})
                      AND LOWER(TRIM(COALESCE(p.name,''))) NOT IN ('unknown performer','unknown')
                    UNION
                    SELECT DISTINCT lvp.video_id AS video_id,p.name AS name
                    FROM local_video_performers lvp JOIN performers p ON p.id=lvp.performer_id
                    WHERE lvp.video_id IN ({marks})
                      AND LOWER(TRIM(COALESCE(p.name,''))) NOT IN ('unknown performer','unknown')
                ) ORDER BY video_id,name"
        ))?;
        let ids: Vec<i64> = rows.iter().map(|(id, _, _)| *id).collect();
        let mut found = stmt.query(ax_db::rusqlite::params_from_iter(ids.iter().chain(ids.iter())))?;
        while let Some(r) = found.next()? {
            let ValueRef::Integer(video) = r.get_ref(0)? else { return Ok(None) };
            // str(name): None is "None"
            let name = match r.get_ref(1)? {
                ValueRef::Null => Some("None".to_string()),
                other => column_text(other),
            };
            let Some(name) = name else { return Ok(None) };
            by_video.entry(video).or_default().push(Value::from(name));
        }
    }
    let items = rows
        .into_iter()
        .map(|(id, mut m, missing)| {
            m.insert("performers".into(), Value::Array(by_video.remove(&id).unwrap_or_default()));
            m.insert("missing_fields".into(), json!(missing));
            Value::Object(m)
        })
        .collect();
    Ok(Some((total.unwrap_or(0), items, channels)))
}

fn read(c: &Connection, q: &Request) -> ax_db::rusqlite::Result<Option<Value>> {
    let mut stmt = c.prepare(&format!(
        "{FIELD_STATUS}SELECT s.id AS suggestion_id,s.provider,s.provider_record_id,
                              s.confidence,s.score,s.reason,s.payload,s.created_at,
                              m.id AS media_id,m.filename,m.title AS local_title,m.duration,
                               m.source_channel,m.source_message_id,
                               COALESCE(NULLIF(TRIM(c.title),''),'Unknown channel') AS channel_title,
                              fs.missing_performer,fs.missing_studio
                        FROM metadata_suggestions s JOIN media m ON m.id=s.video_id
                        LEFT JOIN channels c ON CAST(c.telegram_id AS TEXT)=CAST(m.source_channel AS TEXT)
                       JOIN media_field_status fs ON fs.id=m.id
                       WHERE s.status='PENDING' AND UPPER(COALESCE(m.identification_state,'')) NOT IN ('MATCHED','VERIFIED')
                       ORDER BY COALESCE(s.score,0) DESC, s.updated_at DESC, s.id DESC"
    ))?;
    let mut rows = stmt.query([])?;
    let mut contexts: HashMap<i64, Context> = HashMap::new();
    let mut total = 0usize;
    let mut items = Vec::new();
    while let Some(r) = rows.next()? {
        let ValueRef::Integer(media) = r.get_ref("media_id")? else { return Ok(None) };
        let Some(payload) = payload_of(r.get_ref("payload")?) else { return Ok(None) };
        let ctx = match contexts.entry(media) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let Some(ctx) = context(c, media)? else { return Ok(None) };
                e.insert(ctx)
            }
        };
        let Some(hidden) = conflicts(ctx, &payload) else { return Ok(None) };
        if hidden {
            continue;
        }
        // Python builds the items of the page only
        if total >= q.offset && items.len() < q.limit {
            let Some(item) = item(r, &payload)? else { return Ok(None) };
            items.push(item);
        }
        total += 1;
    }
    let Some((unresolved_count, unresolved_items, channels)) = unresolved(c, q)? else { return Ok(None) };
    let shown = items.len();
    let unresolved_more = q.unresolved_offset + (unresolved_items.len() as i64) < unresolved_count;
    Ok(Some(json!({
        "count": total, "items": items, "limit": q.limit, "offset": q.offset,
        "has_more": q.offset + shown < total,
        "unresolved_count": unresolved_count, "unresolved_items": unresolved_items,
        "unresolved_limit": q.unresolved_limit, "unresolved_offset": q.unresolved_offset,
        "unresolved_has_more": unresolved_more,
        "unresolved_channels": channels,
        "unresolved_filter_channel": q.channel,
        "unresolved_filter_field": q.field,
    })))
}

impl Native {
    pub(crate) async fn scene_match_review(&self, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let q = parse(query)?;
        let found = match self.db.read(move |c| read(c, &q)).await {
            Ok(found) => found?,
            Err(e) => return self.reply(Err(e), request, "scene match review"),
        };
        self.reply(Ok(found), request, "scene match review")
    }
}
