//! `GET /api/entity-lookup?kind=performers|studios&names=[...]` (routes_media `entity_lookup`, `performer_catalogue.lookup_entities_sync`):
//! the few performer or studio rows for names a detail page already knows, matched without regard to case.
//!
//! The rows come from the filtered `performers`, `studios` and link views, so each mode finds only its own records, as in Python. What
//! could read differently goes to Python: a query string that repeats a name, `names` that serde_json and Python's `json` might read
//! differently (anything serde_json refuses, a float, a list or object among the names), a name outside the characters whose `lower()`
//! this port matches exactly, a gender that is a blob or not plain text, and a column Python's `json` would write another way.

use hyper::header::HeaderMap;
use hyper::{Response, StatusCode};
use serde_json::{Map, Value};

use crate::auth::json_error;
use crate::native::{query_params, Native};
use crate::native_mapping::python_json_value;
use crate::native_performer_audit::plain;
use crate::optimize::json_response;
use crate::proxy::Body;

const PERFORMERS: &str = "SELECT p.id,p.name,p.image,p.gender,COUNT(DISTINCT combined.video_id) video_count,\
    EXISTS(SELECT 1 FROM performer_image_cache pic WHERE pic.performer_id=p.id AND pic.data IS NOT NULL AND length(pic.data)>0) AS has_cached_image \
    FROM performers p LEFT JOIN (SELECT performer_id, video_id FROM video_performers WHERE video_id IN (SELECT id FROM archive_x_library_media) \
    UNION SELECT performer_id, video_id FROM local_video_performers WHERE video_id IN (SELECT id FROM archive_x_library_media)) combined \
    ON combined.performer_id=p.id WHERE lower(p.name) IN ({marks}) GROUP BY p.id";

const STUDIOS: &str = "SELECT s.id,s.name,s.image,COUNT(DISTINCT CASE WHEN vs.video_id IN (SELECT id FROM archive_x_library_media) THEN vs.video_id END) video_count,\
    (SELECT MAX(sic.updated_at) FROM studio_image_cache sic WHERE sic.studio_id=s.id) AS image_cache_updated_at,\
    EXISTS(SELECT 1 FROM studio_image_cache sic WHERE sic.studio_id=s.id AND sic.data IS NOT NULL AND length(sic.data)>0 AND (COALESCE(s.image,'')='' OR COALESCE(sic.url,'')=COALESCE(s.image,''))) AS has_cached_image \
    FROM studios s LEFT JOIN video_studios vs ON vs.studio_id=s.id WHERE lower(s.name) IN ({marks}) GROUP BY s.id";

/// `str(n or "").strip().lower()` for one JSON value, or `None` (to Python) where this port would not read it exactly as Python does.
fn wanted_name(n: &Value) -> Option<String> {
    let text = match n {
        Value::Null | Value::Bool(false) => String::new(),
        Value::Bool(true) => "True".into(),
        Value::Number(x) => match (x.as_i64(), x.as_u64()) {
            (Some(0), _) => String::new(),
            (Some(i), _) => i.to_string(),
            (None, Some(u)) => u.to_string(),
            _ => return None, // a float: Python's repr of it is not checked here
        },
        Value::String(s) if plain(s) => s.clone(),
        _ => return None,
    };
    // plain text has no white space but the space, and lower() agrees with Rust's on it
    Some(text.trim_matches(' ').to_lowercase())
}

/// `lookup_entities_sync`'s gender: "trans" when the word is in it, male or female as they are, else empty.
fn gender_of(v: ax_db::rusqlite::types::ValueRef<'_>) -> Option<Value> {
    use ax_db::rusqlite::types::ValueRef;
    let g = match v {
        // str() of a number never holds those words; str() of a blob is "b'...'", whose words are not checked here
        ValueRef::Null | ValueRef::Integer(_) | ValueRef::Real(_) => String::new(),
        ValueRef::Blob(_) => return None,
        ValueRef::Text(t) => {
            let t = std::str::from_utf8(t).ok()?;
            if !plain(t) {
                return None;
            }
            t.trim_matches(' ').to_lowercase()
        }
    };
    Some(Value::from(if g.contains("trans") {
        "trans"
    } else if g == "male" || g == "female" {
        g.as_str()
    } else {
        ""
    }))
}

impl Native {
    pub(crate) async fn entity_lookup(&self, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let params = query_params(query)?;
        let kind = params.get("kind").cloned().unwrap_or_default();
        let names: Value = match params.get("names").map(String::as_str) {
            None | Some("") => Value::Array(Vec::new()),
            Some(raw) => serde_json::from_str(raw).ok()?, // Python's json reads some text serde_json refuses (NaN) and refuses the rest
        };
        let Value::Array(names) = names else {
            return Some(json_error(StatusCode::BAD_REQUEST, "kind must be performers or studios, and names a JSON array"));
        };
        let performers = match kind.as_str() {
            "performers" => true,
            "studios" => false,
            _ => return Some(json_error(StatusCode::BAD_REQUEST, "kind must be performers or studios, and names a JSON array")),
        };
        let mut wanted: Vec<String> = Vec::new();
        for n in &names {
            let name = wanted_name(n)?;
            if !name.is_empty() && !wanted.contains(&name) {
                wanted.push(name);
            }
        }
        wanted.truncate(300);
        if wanted.is_empty() {
            return Some(json_response(request, b"[]".to_vec()));
        }
        let read = self
            .db
            .read(move |c| {
                let marks = vec!["?"; wanted.len()].join(",");
                let sql = if performers { PERFORMERS } else { STUDIOS }.replace("{marks}", &marks);
                let mut stmt = c.prepare(&sql)?;
                let names: Vec<String> = stmt.column_names().map(str::to_string).collect();
                let rows = stmt.query_map(ax_db::rusqlite::params_from_iter(wanted.iter()), |row| {
                    let mut m = Map::new();
                    for (i, name) in names.iter().enumerate() {
                        let v = row.get_ref(i)?;
                        let Some(v) = (if name == "gender" { gender_of(v) } else { python_json_value(v) }) else { return Ok(None) };
                        m.insert(name.clone(), v);
                    }
                    Ok(Some(m))
                })?;
                rows.collect::<ax_db::rusqlite::Result<Option<Vec<_>>>>()
            })
            .await;
        let rows = match read {
            Ok(found) => Value::Array(found?.into_iter().map(Value::Object).collect()),
            Err(e) => return self.reply(Err(e), request, "entity lookup"),
        };
        self.reply(Ok(rows), request, "entity lookup")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn names_read_like_python() {
        // str(n or "").strip().lower() in Python 3
        let read = |v: Value| wanted_name(&v);
        assert_eq!(read(json!("  Zoë ÉCLAIR ")).as_deref(), Some("zoë éclair"));
        assert_eq!(read(json!(true)).as_deref(), Some("true"));
        assert_eq!(read(json!(false)).as_deref(), Some(""));
        assert_eq!(read(json!(0)).as_deref(), Some(""));
        assert_eq!(read(json!(-12)).as_deref(), Some("-12"));
        assert_eq!(read(json!(18446744073709551615u64)).as_deref(), Some("18446744073709551615"));
        assert_eq!(read(json!(null)).as_deref(), Some(""));
        assert_eq!(read(json!(1.5)), None);
        assert_eq!(read(json!(["a"])), None);
        assert_eq!(read(json!("a\tb")), None);
        assert_eq!(read(json!("Σίσυφος")), None);
    }
}
