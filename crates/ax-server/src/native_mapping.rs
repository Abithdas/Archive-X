//! Small library reads answered by the front door (Phase 2 of docs/rust-migration-plan.md, remaining read routes):
//!
//! - `GET /api/videos/lookup?channel_id=&message_id=` (routes_library.py `lookup_video`): the catalogued media id of a Telegram message;
//! - `GET /api/mapping/locks?media_ids=1,2` (`mapping_locks`): the locked mapping fields of those videos;
//! - `GET /api/mapping/history/{media_id}` (`mapping_history`): the last 100 mapping changes of a video;
//! - `GET /api/operations/library-summary` (routes_system.py, `library_health.library_catalogue_counts`): the Library's counts for the
//!   Operations overview. `/api/operations` is a management page, which Python reads unfiltered (it counts both modes), so this one reads
//!   the real tables (`main.`), not the mode's views; a view in `main` reads `main` tables too.
//!
//! Both prefixes are on Python's content-filtered list (app.py `ContentFilterMiddleware.CONTENT`), and the front door's read connection is
//! the filtered one, so `media` here is what the current SFW / NSFW mode shows, as in Python. Input Python would fail on (a number `int()`
//! refuses, or one too big for SQLite) goes to Python, so its error is the one shown.

use ax_config::pyfmt::py_strip;
use ax_db::rusqlite::params_from_iter;
use hyper::{HeaderMap, Response, StatusCode};
use serde_json::{json, Value};

use crate::auth::json_error;
use crate::native::{query_params, rows_with, Native};
use crate::optimize::json_response;
use crate::proxy::Body;

/// A plain decimal integer that fits SQLite's 64 bits, as `int()` reads it (`None`: Python answers).
pub(crate) fn plain_int(s: &str) -> Option<i64> {
    let digits = s.strip_prefix('-').unwrap_or(s);
    if digits.is_empty() || digits.len() > 18 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// `lookup_video`'s inputs: `str(channel_id or "").strip()` and `int(message_id or 0)`.
pub(crate) fn lookup_args(query: Option<&str>) -> Option<(String, i64)> {
    let q = query_params(query)?;
    let channel = py_strip(q.get("channel_id").map(String::as_str).unwrap_or("")).to_string();
    let message = match q.get("message_id").map(String::as_str).unwrap_or("") {
        "" => 0,
        // int() also takes spaces, a plus sign and underscores; those spellings go to Python
        m => plain_int(m)?,
    };
    Some((channel, message))
}

/// `mapping_locks`'s ids: the comma-separated items whose stripped text `isdigit()`.
pub(crate) fn lock_ids(query: Option<&str>) -> Option<Vec<i64>> {
    let q = query_params(query)?;
    let raw = q.get("media_ids").map(String::as_str).unwrap_or("");
    if !raw.is_ascii() {
        return None; // str.isdigit() takes other scripts' digits, which int() may then refuse
    }
    let mut ids = Vec::new();
    for item in raw.split(',') {
        let item = py_strip(item);
        if !item.is_empty() && item.bytes().all(|b| b.is_ascii_digit()) {
            ids.push(plain_int(item)?);
        }
    }
    // SQLite allows 32766 bound values: a longer list fails in Python
    (ids.len() <= 32_000).then_some(ids)
}

impl Native {
    pub(crate) async fn video_lookup(&self, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let (channel, message) = lookup_args(query)?;
        let read = self.db.read(move |c| rows_with(c, "SELECT id FROM media WHERE source_channel=? AND source_message_id=?", (channel, message))).await;
        self.reply(
            read.map(|rows| json!({"media_id": rows.into_iter().next().and_then(|r| r.get("id").cloned()).unwrap_or(Value::Null)})),
            request,
            "video lookup",
        )
    }

    pub(crate) async fn mapping_locks(&self, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let ids = lock_ids(query)?;
        if ids.is_empty() {
            return Some(json_response(request, b"[]".to_vec()));
        }
        let marks = vec!["?"; ids.len()].join(",");
        let read = self
            .db
            .read(move |c| {
                rows_with(
                    c,
                    &format!("SELECT video_id,field,locked,reason,updated_at FROM metadata_mapping_locks WHERE video_id IN ({marks}) AND locked=1"),
                    params_from_iter(ids),
                )
            })
            .await;
        self.reply(read.map(|rows| Value::Array(rows.into_iter().map(Value::Object).collect())), request, "mapping locks")
    }

    pub(crate) async fn mapping_history(&self, media_id: i64, request: &HeaderMap) -> Option<Response<Body>> {
        let read = self.db.read(move |c| rows_with(c, "SELECT * FROM metadata_mapping_history WHERE video_id=? ORDER BY id DESC LIMIT 100", [media_id])).await;
        self.reply(read.map(|rows| Value::Array(rows.into_iter().map(Value::Object).collect())), request, "mapping history")
    }

    pub(crate) async fn library_summary(&self, request: &HeaderMap) -> Option<Response<Body>> {
        const LIBRARY: &str = "SELECT id FROM main.archive_x_library_media";
        let read = self
            .db
            .read(|c| {
                let count = |sql: &str| c.query_row(sql, [], |r| r.get::<_, Option<i64>>(0)).map(|n| n.unwrap_or(0));
                let videos = count("SELECT COUNT(*) FROM main.archive_x_library_media")?;
                let performers = count(&format!(
                    "SELECT COUNT(*) FROM (SELECT p.id FROM main.performers p LEFT JOIN (\
                     SELECT performer_id,video_id FROM main.video_performers WHERE video_id IN ({LIBRARY}) UNION \
                     SELECT performer_id,video_id FROM main.local_video_performers WHERE video_id IN ({LIBRARY})\
                     ) linked ON linked.performer_id=p.id GROUP BY p.id HAVING COUNT(DISTINCT linked.video_id)>0 OR p.name='Unknown Performer')"
                ))?;
                let studios = count(&format!(
                    "SELECT COUNT(*) FROM (SELECT s.id FROM main.studios s LEFT JOIN main.video_studios vs ON vs.studio_id=s.id \
                     GROUP BY s.id HAVING COUNT(DISTINCT CASE WHEN vs.video_id IN ({LIBRARY}) THEN vs.video_id END)>0 OR s.name='Unknown Studio')"
                ))?;
                Ok(json!({"videos": videos, "performers": performers, "studios": studios}))
            })
            .await;
        self.reply(read, request, "library summary")
    }

    pub(crate) fn reply(&self, read: Result<Value, ax_db::DbError>, request: &HeaderMap, what: &str) -> Option<Response<Body>> {
        match read {
            Ok(v) => Some(json_response(request, serde_json::to_vec(&v).unwrap_or_default())),
            Err(e) => {
                tracing::error!("{what}: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The library could not be read"))
            }
        }
    }
}

/// A column as Python's `json` would write it, or `None` where it writes something else (a blob it cannot write at all, a float it spells
/// with an exponent where serde_json's spelling differs, text that is not UTF-8) and the request goes to Python.
pub(crate) fn python_json_value(v: ax_db::rusqlite::types::ValueRef<'_>) -> Option<Value> {
    use ax_db::rusqlite::types::ValueRef;
    Some(match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::from(i),
        // repr() switches to an exponent below 1e-4 and from 1e16 on
        ValueRef::Real(f) if f.is_finite() && (f == 0.0 || (f.abs() >= 1e-4 && f.abs() < 1e16)) => json!(f),
        ValueRef::Real(_) | ValueRef::Blob(_) => return None,
        ValueRef::Text(t) => Value::String(std::str::from_utf8(t).ok()?.to_string()),
    })
}

impl Native {
    /// `GET /api/metadata/provenance/{media_id}` (routes_experience `metadata_provenance`): which provider gave each field of a video. On the
    /// filtered `provider_field_sources` view, so another mode's video has none, as in Python.
    pub(crate) async fn metadata_provenance(&self, media_id: i64, request: &HeaderMap) -> Option<Response<Body>> {
        let read = self
            .db
            .read(move |c| {
                let mut stmt = c.prepare("SELECT * FROM provider_field_sources WHERE media_id=? ORDER BY field,provider")?;
                let names: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
                let rows = stmt.query_map([media_id], |row| {
                    let mut m = serde_json::Map::new();
                    for (i, name) in names.iter().enumerate() {
                        let Some(v) = python_json_value(row.get_ref(i)?) else { return Ok(None) };
                        m.insert(name.clone(), v);
                    }
                    Ok(Some(Value::Object(m)))
                })?;
                rows.collect::<Result<Option<Vec<Value>>, _>>()
            })
            .await;
        match read {
            Ok(rows) => self.reply(Ok(Value::Array(rows?)), request, "metadata provenance"),
            Err(e) => self.reply(Err(e), request, "metadata provenance"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_inputs_like_python() {
        assert_eq!(lookup_args(Some("channel_id=+-1001+&message_id=42")), Some(("-1001".into(), 42)));
        assert_eq!(lookup_args(None), Some((String::new(), 0)));
        assert_eq!(lookup_args(Some("channel_id=-1001&message_id=")), Some(("-1001".into(), 0)));
        assert_eq!(lookup_args(Some("message_id=x")), None, "int('x') fails in Python");
        assert_eq!(lookup_args(Some("message_id=%2B5")), None, "int('+5') works in Python; its spelling goes there");
        assert_eq!(lookup_args(Some("message_id=99999999999999999999")), None);
        assert_eq!(lookup_args(Some("message_id=1&message_id=2")), None);
    }

    #[test]
    fn lock_ids_like_python() {
        assert_eq!(lock_ids(Some("media_ids=1,%202%20,x,,-3,4")), Some(vec![1, 2, 4]), "'-3'.isdigit() is False");
        assert_eq!(lock_ids(None), Some(vec![]));
        assert_eq!(lock_ids(Some("media_ids=1,%C2%B2")), None, "'²'.isdigit() is True but int('²') fails");
        assert_eq!(lock_ids(Some("media_ids=99999999999999999999")), None);
    }
}
