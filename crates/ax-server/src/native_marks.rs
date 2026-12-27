//! Four small reads answered by the front door:
//!
//! - `GET /api/telegram/channel-marks` (routes_content.channel_marks): every channel with its library and content marks. Not a library page
//!   in Python (`ContentFilterMiddleware` leaves it out), so it reads the real tables (`main.`); in SFW the channels marked NSFW are counted,
//!   not listed.
//! - `GET /api/channels/{id}/edit` (routes_telegram.channel_edit_data): the fields of a channel's edit form, on the mode's channels (the
//!   content guard has already answered a channel of the other mode).
//! - `GET /api/local-folders/settings` (routes_local.local_settings): how many local videos are prepared at once.
//! - `GET /api/media/snapshot-suggestions` (routes_media.snapshot_suggestions with `snapshot_identity.suggestions`): the pending
//!   performers and studio proposed from a video's snapshots. Python reads them on the writer's connection, which has no mode views, so
//!   they are read through `main.` here too; SFW answers none at all.

use ax_config::pyfmt::py_strip;
use ax_db::rusqlite::types::ValueRef;
use ax_db::rusqlite::{params, OptionalExtension};
use hyper::{HeaderMap, Response, StatusCode};
use serde_json::{json, Map, Value};

use crate::auth::json_error;
use crate::native::{query_params, Native};
use crate::native_mapping::python_json_value;
use crate::native_scene_review::{fits, loads};
use crate::optimize::json_response;
use crate::proxy::Body;

const CHANNEL_MARKS: &str = "SELECT c.telegram_id, c.title, c.username, COALESCE(c.in_library,1) AS in_library, COALESCE(c.content_rating,'nsfw') AS content_rating, \
    COALESCE(c.holds,'both') AS holds, CASE WHEN c.role='local' THEN 'local' ELSE 'telegram' END AS kind, \
    (SELECT COUNT(*) FROM main.media m WHERE m.source_channel=c.telegram_id) AS videos, \
    (SELECT COUNT(*) FROM main.photo_library_items p WHERE p.channel_id=c.telegram_id) AS photos \
    FROM main.channels c ORDER BY LOWER(c.title)";

/// `str(title or "").strip().lower() in ("", "unknown channel", "unknown")`.
fn unnamed(title: &Value) -> bool {
    let text = match title {
        Value::Null => String::new(),
        Value::String(s) => py_strip(s).to_lowercase(),
        Value::Bool(false) => String::new(),
        _ => return false, // str() of a number is never one of the three
    };
    matches!(text.as_str(), "" | "unknown channel" | "unknown")
}

/// The rows of a query, each column as Python's `json` writes it; `None` when one is written otherwise (the request goes to Python).
fn python_rows(c: &ax_db::rusqlite::Connection, sql: &str, args: impl ax_db::rusqlite::Params) -> ax_db::rusqlite::Result<Option<Vec<Map<String, Value>>>> {
    let mut stmt = c.prepare(sql)?;
    let names: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
    let mut rows = stmt.query(args)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let mut m = Map::new();
        for (i, name) in names.iter().enumerate() {
            let Some(v) = python_json_value(row.get_ref(i)?) else { return Ok(None) };
            m.insert(name.clone(), v);
        }
        out.push(m);
    }
    Ok(Some(out))
}

/// `local_videos.workers_for`: `max(1, min(4, int(db.setting("local_prepare_workers") or 2)))`, 2 when `int()` refuses. `None` for a
/// value `int()` reads its own way (a float, a number written with a sign, spaces or underscores, other digits).
fn workers(raw: Option<ValueRef<'_>>) -> Option<i64> {
    let text = match raw {
        None | Some(ValueRef::Null) => return Some(2), // no row; a NULL value is not JSON and stays None
        Some(ValueRef::Text(t)) => std::str::from_utf8(t).ok()?.to_string(),
        Some(_) => return None, // not text (the column is TEXT, so only from another writer): Python's own reading decides
    };
    let value = match serde_json::from_str::<Value>(&text) {
        Ok(v) => v,
        Err(_) if loads(&text).is_some() => Value::String(text.clone()), // not JSON: db.setting keeps the text
        Err(_) => return None,
    };
    let plain = |s: &str| {
        let digits = s.strip_prefix('-').unwrap_or(s);
        !digits.is_empty() && digits.len() <= 18 && digits.bytes().all(|b| b.is_ascii_digit())
    };
    let n = match &value {
        Value::Null | Value::Bool(false) => return Some(2),
        Value::Bool(true) => 1,
        Value::Number(n) => match n.as_i64() {
            Some(0) => return Some(2), // `0 or 2`
            Some(i) => i,
            None if n.is_u64() => 4,
            None => return None,
        },
        Value::String(s) if s.is_empty() => return Some(2),
        Value::String(s) if plain(s) => s.parse::<i64>().ok()?,
        Value::String(s) if !s.chars().any(char::is_numeric) => return Some(2), // no digit of any script: int() refuses
        Value::String(_) => return None,
        Value::Array(_) | Value::Object(_) => return Some(2), // empty: `or 2`; else int() of a list or dict, a TypeError, caught
    };
    Some(n.clamp(1, 4))
}

/// One pending suggestion as `snapshot_identity.suggestions` builds it, or `None` where Python reads the row its own way or fails on it.
fn suggestion(row: &ax_db::rusqlite::Row<'_>) -> ax_db::rusqlite::Result<Option<Value>> {
    let kind = python_json_value(row.get_ref(0)?);
    let id = match row.get_ref(1)? {
        ValueRef::Integer(i) => i,
        _ => return Ok(None), // int() of text or a float, or a TypeError on NULL
    };
    let score = match row.get_ref(2)? {
        ValueRef::Integer(i) if i.unsigned_abs() < 1 << 53 => i as f64,
        ValueRef::Real(f) => f,
        _ => return Ok(None),
    };
    let score = json!(score);
    if !fits(&score) {
        return Ok(None);
    }
    let evidence = match row.get_ref(3)? {
        ValueRef::Null | ValueRef::Integer(_) | ValueRef::Real(_) => Map::new(), // a TypeError json.loads raises, caught: {}
        ValueRef::Text(t) => {
            let Ok(text) = std::str::from_utf8(t) else { return Ok(None) };
            match loads(text) {
                None => return Ok(None),
                Some(None) => Map::new(),
                Some(Some(Value::Object(mut o))) => {
                    o.shift_remove("faces");
                    o
                }
                Some(Some(_)) => return Ok(None), // `.pop("faces", None)` on a list or text fails in Python
            }
        }
        ValueRef::Blob(_) => return Ok(None), // json.loads reads bytes too
    };
    let evidence = Value::Object(evidence);
    if !fits(&evidence) {
        return Ok(None);
    }
    let (Some(kind), Some(name)) = (kind, python_json_value(row.get_ref(5)?)) else { return Ok(None) };
    Ok(Some(json!({ "kind": kind, "id": id, "name": name, "score": score, "evidence": evidence })))
}

/// FastAPI's `int` query parameter in its plain form; `None` for anything it reads its own way or refuses (422).
fn plain_message_id(v: Option<&String>) -> Option<i64> {
    let Some(v) = v else { return Some(0) };
    let digits = v.strip_prefix('-').unwrap_or(v);
    if digits.is_empty() || digits.len() > 18 || !digits.bytes().all(|b| b.is_ascii_digit()) || (digits.len() > 1 && digits.starts_with('0')) {
        return None;
    }
    v.parse().ok()
}

impl Native {
    pub(crate) async fn channel_marks(&self, request: &HeaderMap) -> Option<Response<Body>> {
        let read = self.db.read(|c| Ok((ax_db::content_guard::nsfw(c)?, python_rows(c, CHANNEL_MARKS, [])?))).await;
        let (nsfw, rows) = match read {
            Ok((nsfw, Some(rows))) => (nsfw, rows),
            Ok((_, None)) => return None,
            Err(e) => {
                tracing::error!("channel marks: {e}");
                return Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The channels could not be read"));
            }
        };
        let mut shown = Vec::new();
        let mut hidden = 0;
        for mut r in rows {
            let flag = unnamed(r.get("title").unwrap_or(&Value::Null));
            r.insert("unnamed".into(), Value::Bool(flag));
            if !nsfw && r.get("content_rating").and_then(Value::as_str) == Some("nsfw") {
                hidden += 1;
            } else {
                shown.push(Value::Object(r));
            }
        }
        let out = json!({ "ok": true, "mode": if nsfw { "nsfw" } else { "sfw" }, "channels": shown, "hidden": hidden });
        Some(json_response(request, serde_json::to_vec(&out).unwrap_or_default()))
    }

    pub(crate) async fn channel_edit(&self, id: i64, request: &HeaderMap) -> Option<Response<Body>> {
        let read = self
            .db
            .read(move |c| {
                python_rows(
                    c,
                    "SELECT telegram_id,title,username,image,image_source,title_locked,image_locked FROM channels WHERE telegram_id=?",
                    params![id.to_string()],
                )
            })
            .await;
        match read {
            Ok(Some(rows)) => Some(match rows.into_iter().next() {
                Some(row) => json_response(request, serde_json::to_vec(&row).unwrap_or_default()),
                None => json_error(StatusCode::NOT_FOUND, "Channel not found"),
            }),
            Ok(None) => None,
            Err(e) => {
                tracing::error!("channel edit: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The channel could not be read"))
            }
        }
    }

    pub(crate) async fn local_folder_settings(&self, request: &HeaderMap) -> Option<Response<Body>> {
        let read = self
            .db
            .read(|c| {
                let mut stmt = c.prepare("SELECT value FROM main.settings WHERE key='local_prepare_workers'")?;
                let mut rows = stmt.query([])?;
                Ok(match rows.next()? {
                    Some(row) => workers(Some(row.get_ref(0)?)),
                    None => workers(None),
                })
            })
            .await;
        match read {
            Ok(Some(n)) => Some(json_response(request, serde_json::to_vec(&json!({ "ok": true, "workers": n })).unwrap_or_default())),
            Ok(None) => None,
            Err(e) => {
                tracing::error!("local folder settings: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The settings could not be read"))
            }
        }
    }

    pub(crate) async fn snapshot_suggestions(&self, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let params = query_params(query)?;
        let message = plain_message_id(params.get("message_id"))?;
        let channel = py_strip(params.get("channel_id").map(String::as_str).unwrap_or("")).to_string();
        let read = self
            .db
            .read(move |c| {
                if !ax_db::content_guard::nsfw(c)? {
                    return Ok(Some(Ok(Vec::new()))); // no adult names in SFW
                }
                let media: Option<i64> = if message == 0 {
                    None
                } else {
                    c.query_row("SELECT id FROM main.media WHERE source_channel=? AND source_message_id=?", params![channel, message], |r| r.get(0))
                        .optional()?
                };
                let Some(media) = media else { return Ok(Some(Err(()))) };
                let mut stmt = c.prepare(
                    "SELECT q.kind,q.entity_id,q.score,q.evidence_json,q.status,COALESCE(p.name,s.name,'') AS name FROM main.video_snapshot_suggestions q \
                     LEFT JOIN main.performers p ON q.kind='performer' AND p.id=q.entity_id LEFT JOIN main.studios s ON q.kind='studio' AND s.id=q.entity_id \
                     WHERE q.video_id=? AND q.status='PENDING' ORDER BY q.kind,q.score DESC",
                )?;
                let mut rows = stmt.query([media])?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    let Some(item) = suggestion(row)? else { return Ok(None) };
                    out.push(item);
                }
                Ok(Some(Ok(out)))
            })
            .await;
        match read {
            Ok(Some(Ok(items))) => Some(json_response(request, serde_json::to_vec(&json!({ "suggestions": items })).unwrap_or_default())),
            Ok(Some(Err(()))) => Some(json_error(StatusCode::NOT_FOUND, "Video not found")),
            Ok(None) => None,
            Err(e) => {
                tracing::error!("snapshot suggestions: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The suggestions could not be read"))
            }
        }
    }
}
