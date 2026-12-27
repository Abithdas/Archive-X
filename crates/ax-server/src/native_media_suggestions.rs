//! `GET /api/media/suggestions?channel_id=&message_id=` (routes_media `media_suggestions`, with `metadata/suggestions.list_for_video` and
//! `candidate_display_fields`): the pending provider suggestions for one video, best first, without those that contradict the performers
//! or studio already mapped to it.
//!
//! The video is looked up through the current mode's view of `media`, so another mode's video has none, as in Python (`/api/media` is
//! behind its content filter). The suggestions themselves are read from the table, as `list_for_video` does. Python answers what could
//! come out differently: a message id `int()` reads its own way, a repeated parameter, a payload that is not a JSON object or that
//! serde_json refuses, a value Python's `json` would write otherwise (see `fits`), and whatever the shared readers hand off.

use ax_db::rusqlite::types::ValueRef;
use ax_db::rusqlite::{Connection, OptionalExtension};
use hyper::{HeaderMap, Response, StatusCode};
use serde_json::{Map, Value};

use crate::auth::json_error;
use crate::native::{query_params, Native};
use crate::native_mapping::{plain_int, python_json_value};
use crate::native_scene_review::{conflicts, context, fits, loads, Context};
use crate::native_suggested::{display_fields, truthy};
use crate::optimize::json_response;
use crate::proxy::Body;

/// `json.loads(r["payload"] or "{}")`, as an object; `None` hands off (a payload that is not an object makes Python fail on `.get`).
fn payload(v: ValueRef<'_>) -> Option<Map<String, Value>> {
    let text = match v {
        ValueRef::Null => return Some(Map::new()),
        ValueRef::Text(t) => std::str::from_utf8(t).ok()?, // "" too: Python's json refuses it, so {}
        _ => return None,
    };
    match loads(text)? {
        Some(Value::Object(o)) => Some(o),
        None => Some(Map::new()), // refused by Python's json too: the route and list_for_video both take {}
        Some(_) => None,
    }
}

/// `a or b`: the first true value, else the last one; `None` (to Python) where Python's `json` would write it otherwise.
fn either(payload: &Map<String, Value>, a: &str, b: &str) -> Option<Value> {
    let v = if truthy(payload.get(a)) { payload.get(a) } else { payload.get(b) };
    let v = v.cloned().unwrap_or(Value::Null);
    fits(&v).then_some(v)
}

fn read(c: &Connection, channel: &str, message: i64) -> ax_db::rusqlite::Result<Option<Vec<Value>>> {
    // through the mode's view: another mode's video is not found
    let found = c
        .query_row("SELECT id FROM media WHERE source_channel=?1 AND source_message_id=?2", (channel, message), |r| {
            Ok(match r.get_ref(0)? {
                ValueRef::Integer(i) => Some(i),
                _ => None,
            })
        })
        .optional()?;
    let media_id = match found {
        None | Some(Some(0)) => return Ok(Some(Vec::new())),
        Some(Some(i)) => i,
        Some(None) => return Ok(None), // int() of something else: Python's to read
    };
    let mut stmt = c.prepare("SELECT * FROM main.metadata_suggestions WHERE video_id=?1 AND status='PENDING' ORDER BY score DESC, id")?;
    let mut rows = stmt.query([media_id])?;
    let mut ctx: Option<Context> = None;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let Some(payload) = payload(r.get_ref("payload")?) else { return Ok(None) };
        if ctx.is_none() {
            let Some(found) = context(c, media_id)? else { return Ok(None) };
            ctx = Some(found);
        }
        let Some(conflict) = conflicts(ctx.as_ref().unwrap(), &payload) else { return Ok(None) };
        if conflict {
            continue;
        }
        let mut item = Map::new();
        for (key, column) in [
            ("id", "id"),
            ("provider", "provider"),
            ("confidence", "confidence"),
            ("score", "score"),
            ("reason", "reason"),
            ("performer_id", "suggested_performer_id"),
            ("performer_name", "suggested_performer_name"),
        ] {
            let Some(v) = python_json_value(r.get_ref(column)?) else { return Ok(None) };
            item.insert(key.into(), v);
        }
        let title = payload.get("title").cloned().unwrap_or(Value::Null);
        // (display_fields below hands such a title off as well, since it writes it with str(); this keeps the item's own field safe)
        if !fits(&title) {
            return Ok(None);
        }
        item.insert("title".into(), title);
        let Some(studio) = either(&payload, "studio", "site") else { return Ok(None) };
        item.insert("studio".into(), studio);
        let Some(image) = either(&payload, "image", "thumbnail") else { return Ok(None) };
        item.insert("image".into(), image);
        let Some(fields) = display_fields(r)? else { return Ok(None) };
        item.extend(fields);
        out.push(Value::Object(item));
    }
    Ok(Some(out))
}

impl Native {
    pub(crate) async fn media_suggestions(&self, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let params = query_params(query)?;
        // str(channel_id or "").strip(); int(message_id or 0), 0 when int() refuses (other spellings it reads are Python's)
        let channel = ax_config::pyfmt::py_strip(params.get("channel_id").map(String::as_str).unwrap_or("")).to_string();
        let raw = params.get("message_id").map(String::as_str).unwrap_or("");
        let message = match plain_int(raw) {
            Some(n) => n,
            // int() refuses text with no digit of any script (it reads other scripts' digits, signs, spaces and underscores itself)
            None if !raw.chars().any(char::is_numeric) => 0,
            None => return None,
        };
        if channel.is_empty() || message == 0 {
            return Some(json_error(StatusCode::BAD_REQUEST, "channel_id and message_id are required"));
        }
        match self.db.read(move |c| read(c, &channel, message)).await {
            Ok(Some(items)) => Some(json_response(request, serde_json::to_vec(&Value::Array(items)).unwrap_or_default())),
            Ok(None) => None,
            Err(e) => {
                tracing::error!("media suggestions: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The suggestions could not be read"))
            }
        }
    }
}
