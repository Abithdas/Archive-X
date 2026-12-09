//! Step 6 batch 5: `GET /api/performers/{id}/career-counts` and `GET /api/studios/{id}/career-counts`
//! (`routes_entity_pages._entity_career_scene_counts`).
//!
//! The scene totals a provider gives for a performer or studio, kept apart from the library's own videos. StashDB's count and a count
//! ThePornDB already gave are read from `entity_metadata` here. When Python would ask ThePornDB for its total (a token, a ThePornDB id, and
//! no count saved), the request goes to Python: it makes the network call and keeps its cache.
//!
//! `/api/performers` and `/api/studios` are content-filtered, so the rows are read through the front door's filtered views; a performer or
//! studio of the other mode is "Not found", as the content guard has it.

use ax_config::pyfmt::py_strip;
use hyper::{HeaderMap, Response, StatusCode};
use serde_json::{json, Map, Value};

use crate::auth::json_error;
use crate::native::{entity_hidden, rows_with, Native};
use crate::optimize::json_response;
use crate::proxy::Body;

/// Python's `positive_or_zero_count`. `Some(None)` is Python's `None`; `None` means a value Python reads its own way (a number too large
/// to be sure of, a string with characters that are not ASCII, which `str.isdigit` may count as digits), so the request goes to Python.
pub(crate) fn count_of(v: Option<&Value>) -> Option<Option<u64>> {
    Some(match v {
        None | Some(Value::Null) | Some(Value::Bool(_)) => None,
        Some(Value::Number(n)) => {
            if let Some(u) = n.as_u64() {
                Some(u)
            } else if n.is_i64() {
                None // a negative int
            } else {
                let f = n.as_f64()?;
                // serde_json reads an integer too long for 64 bits as a float, which Python keeps exact: leave large values to Python
                if f.is_finite() && f.abs() >= 9_007_199_254_740_992.0 {
                    return None;
                }
                (f >= 0.0 && f.fract() == 0.0).then_some(f as u64)
            }
        }
        Some(Value::String(s)) => {
            let text = py_strip(s).replace(',', "");
            if !text.is_ascii() {
                return None;
            }
            if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
                None
            } else {
                Some(text.parse::<u64>().ok()?) // int() of a longer run of digits is left to Python
            }
        }
        Some(_) => None, // str() of a list or an object is never all digits
    })
}

/// Python's truth value of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Whether `str(v or "").strip()` is not empty.
fn has_text(v: Option<&Value>) -> bool {
    match v {
        Some(Value::String(s)) => !py_strip(s).is_empty(),
        Some(v) => truthy(v),
        None => false,
    }
}

/// `json.loads(text or "{}")`, kept only when it is an object (`{}` otherwise, as Python's `except` and `isinstance` give). `None` when
/// serde_json refuses text Python's `json` might take (`NaN`, `Infinity`), or for a value that is not text.
fn object_of(v: Option<&Value>) -> Option<Map<String, Value>> {
    let text = match v {
        None | Some(Value::Null) => return Some(Map::new()),
        Some(Value::String(s)) if s.is_empty() => return Some(Map::new()),
        Some(Value::String(s)) => s,
        Some(_) => return None,
    };
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(o)) => Some(o),
        Ok(_) => Some(Map::new()),
        Err(_) => None,
    }
}

/// What the read found.
#[derive(Debug, PartialEq)]
pub(crate) enum Career {
    /// The answer, unless `ask_tpdb` (Python would ask ThePornDB when a token is set).
    Counts { counts: Vec<(&'static str, u64)>, ask_tpdb: bool },
    /// No such row in this mode: `true` when it is the other mode's (the content guard's "Not found").
    Missing(bool),
}

/// The provider name `str(x or "").strip().casefold()`; `None` for a name that is not ASCII (casefold turns some letters into ASCII ones).
fn provider_name(v: Option<&Value>) -> Option<String> {
    match v {
        None | Some(Value::Null) => Some(String::new()),
        Some(Value::String(s)) => {
            let t = py_strip(s);
            t.is_ascii().then(|| t.to_ascii_lowercase())
        }
        Some(_) => None,
    }
}

/// The counts from the entity row and its `entity_metadata` rows, in Python's order.
pub(crate) fn career_counts(performer: bool, entity: &Map<String, Value>, meta: &[Map<String, Value>]) -> Option<Career> {
    if performer {
        let name = match entity.get("name") {
            Some(Value::String(s)) => py_strip(s).to_lowercase(),
            _ => String::new(),
        };
        if name == "unknown performer" {
            return Some(Career::Counts { counts: Vec::new(), ask_tpdb: false });
        }
    }
    struct Item {
        provider: String,
        provider_id: Option<Value>,
        normalized: Map<String, Value>,
        details: Map<String, Value>,
    }
    let mut items = Vec::new();
    for row in meta {
        let normalized = object_of(row.get("normalized"))?;
        let details = match normalized.get("details") {
            Some(Value::Object(d)) => d.clone(),
            _ => Map::new(),
        };
        let provider_id = match row.get("provider_id") {
            None | Some(Value::Null) => None,
            Some(v @ Value::String(_)) => Some(v.clone()),
            Some(v @ Value::Number(n)) if n.is_i64() || n.is_u64() => Some(v.clone()),
            Some(_) => return None,
        };
        items.push(Item { provider: provider_name(row.get("provider"))?, provider_id, normalized, details });
    }
    // `details.get(key, normalized.get(key))`: a key in details wins even when it holds null
    let field = |it: &Item, key: &str| -> Option<Value> { it.details.get(key).or_else(|| it.normalized.get(key)).cloned() };
    let mut counts = Vec::new();
    if performer {
        for it in items.iter().filter(|it| it.provider == "stashdb" || it.provider == "stash_db") {
            if let Some(n) = count_of(field(it, "scene_count").as_ref())? {
                counts.push(("StashDB", n));
                break;
            }
        }
    }
    let mut ask_tpdb = false;
    if let Some(it) = items.iter().find(|it| it.provider == "theporndb" || it.provider == "tpdb") {
        let mut explicit = None;
        for key in ["scene_count", "scenes_count", "total_scenes", "video_count", "videos_count"] {
            explicit = count_of(field(it, key).as_ref())?;
            if explicit.is_some() {
                break;
            }
        }
        if let Some(n) = explicit {
            counts.push(("ThePornDB", n));
        } else {
            let mut linked = has_text(it.provider_id.as_ref());
            if !linked {
                let id = it.normalized.get("id").filter(|v| truthy(v)).or_else(|| it.normalized.get("_id"));
                linked = has_text(id);
            }
            if !linked {
                let ids = object_of(entity.get("provider_ids"))?;
                let id = ids.get("theporndb").filter(|v| truthy(v)).or_else(|| ids.get("tpdb"));
                linked = has_text(id);
            }
            ask_tpdb = linked;
        }
    }
    Some(Career::Counts { counts, ask_tpdb })
}

impl Native {
    pub(crate) async fn career_counts(&self, performer: bool, id: i64, request: &HeaderMap) -> Option<Response<Body>> {
        if id <= 0 {
            return Some(json_error(StatusCode::BAD_REQUEST, "Invalid entity"));
        }
        let (table, kind) = if performer { ("performers", "performer") } else { ("studios", "studio") };
        let read = self
            .db
            .read(move |c| {
                let sql = format!("SELECT id,name,provider_ids FROM {table} WHERE id=?");
                let Some(entity) = rows_with(c, &sql, [id])?.into_iter().next() else {
                    return Ok(Some(Career::Missing(entity_hidden(c, table, id))));
                };
                let meta = rows_with(
                    c,
                    "SELECT provider,provider_id,normalized FROM entity_metadata WHERE entity_type=? AND entity_id=? ORDER BY provider",
                    ax_db::rusqlite::params![kind, id],
                )?;
                Ok(career_counts(performer, &entity, &meta))
            })
            .await;
        let found = match read {
            Ok(found) => found?,
            Err(e) => return self.reply(Err(e), request, "career counts"),
        };
        let counts = match found {
            Career::Missing(true) => return Some(json_error(StatusCode::NOT_FOUND, "Not found")),
            Career::Missing(false) => {
                return Some(json_error(StatusCode::NOT_FOUND, if performer { "Performer not found" } else { "Studio not found" }));
            }
            Career::Counts { counts, ask_tpdb } => {
                if ask_tpdb {
                    // Python asks ThePornDB (or reads its cached answer) when a token is set; without one it gives what is here
                    let keys = self.proxy.internal_json("/internal/provider-keys").await.ok()?;
                    if !keys.get("tpdb").and_then(Value::as_str)?.is_empty() {
                        return None;
                    }
                }
                counts
            }
        };
        let list: Vec<Value> = counts.into_iter().map(|(p, n)| json!({ "provider": p, "count": n })).collect();
        let body = serde_json::to_vec(&json!({ "entity_type": kind, "career_counts": list })).unwrap_or_default();
        Some(json_response(request, body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn counts_like_python() {
        let c = |v: Value| count_of(Some(&v));
        assert_eq!(c(json!(5)), Some(Some(5)));
        assert_eq!(c(json!(0)), Some(Some(0)));
        assert_eq!(c(json!(-1)), Some(None));
        assert_eq!(c(json!(7.0)), Some(Some(7)));
        assert_eq!(c(json!(-0.0)), Some(Some(0)));
        assert_eq!(c(json!(7.5)), Some(None));
        assert_eq!(c(json!(true)), Some(None));
        assert_eq!(c(json!(null)), Some(None));
        assert_eq!(c(json!(" 1,234 ")), Some(Some(1234)));
        assert_eq!(c(json!("007")), Some(Some(7)));
        assert_eq!(c(json!("000")), Some(Some(0)));
        assert_eq!(c(json!("12a")), Some(None));
        assert_eq!(c(json!("")), Some(None));
        assert_eq!(c(json!("-3")), Some(None));
        assert_eq!(c(json!([1])), Some(None));
        assert_eq!(c(json!("²")), None, "str.isdigit says yes and int() fails: Python's own answer");
        assert_eq!(c(json!(1e300)), None);
        assert_eq!(count_of(None), Some(None));
    }

    #[test]
    fn the_rules_of_each_provider() {
        let entity = obj(json!({"id": 1, "name": "Ava", "provider_ids": null}));
        let row = |p: &str, id: Value, n: Value| obj(json!({"provider": p, "provider_id": id, "normalized": n.to_string()}));
        let counts = |performer, meta: &[Map<String, Value>]| career_counts(performer, &entity, meta);
        // StashDB's count for performers only; the first StashDB row with a count wins
        let meta = [row("StashDB", json!("a"), json!({"details": {}})), row("stash_db", json!("b"), json!({"scene_count": "12"}))];
        assert_eq!(counts(true, &meta), Some(Career::Counts { counts: vec![("StashDB", 12)], ask_tpdb: false }));
        assert_eq!(counts(false, &meta), Some(Career::Counts { counts: vec![], ask_tpdb: false }));
        // a key in details wins even when null
        let meta = [row("stashdb", json!(""), json!({"details": {"scene_count": null}, "scene_count": 4}))];
        assert_eq!(counts(true, &meta), Some(Career::Counts { counts: vec![], ask_tpdb: false }));
        // ThePornDB: a saved count, else a lookup when it is linked
        let meta = [row("tpdb", json!(""), json!({"details": {"videos_count": 9}}))];
        assert_eq!(counts(false, &meta), Some(Career::Counts { counts: vec![("ThePornDB", 9)], ask_tpdb: false }));
        let meta = [row("ThePornDB", json!(" "), json!({"_id": 77}))];
        assert_eq!(counts(false, &meta), Some(Career::Counts { counts: vec![], ask_tpdb: true }));
        let meta = [row("theporndb", json!(""), json!({}))];
        assert_eq!(counts(false, &meta), Some(Career::Counts { counts: vec![], ask_tpdb: false }));
        let linked = obj(json!({"id": 1, "name": "Ava", "provider_ids": "{\"tpdb\": \"x\"}"}));
        assert_eq!(career_counts(false, &linked, &meta), Some(Career::Counts { counts: vec![], ask_tpdb: true }));
        // the Unknown Performer has none; text Python's json may read and a provider casefold may change go to Python
        let unknown = obj(json!({"id": 1, "name": " Unknown PERFORMER ", "provider_ids": null}));
        assert_eq!(
            career_counts(true, &unknown, &[row("stashdb", json!(""), json!({"scene_count": 3}))]),
            Some(Career::Counts { counts: vec![], ask_tpdb: false })
        );
        assert_eq!(counts(true, &[obj(json!({"provider": "stashdb", "provider_id": "", "normalized": "{\"scene_count\": NaN}"}))]), None);
        assert_eq!(counts(true, &[row("ſtashdb", json!(""), json!({"scene_count": 3}))]), None);
        // normalized that is not an object reads as {}
        assert_eq!(
            counts(true, &[obj(json!({"provider": "stashdb", "provider_id": "", "normalized": "[1]"}))]),
            Some(Career::Counts { counts: vec![], ask_tpdb: false })
        );
    }
}
