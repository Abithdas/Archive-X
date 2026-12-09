//! Two reads of the People page answered by the front door (Phase 2 of docs/rust-migration-plan.md, remaining read routes, batch 3):
//!
//! - `GET /api/photos/faces/performers?q=&limit=` (routes_library.py `photo_face_performer_search`): local performers whose name or aliases
//!   hold every typed word, for naming a face group;
//! - `GET /api/photos/faces/of-photo?channel_id=&message_id=` (`photo_faces_of_photo`): the faces found in one photo and who each is named
//!   after, the choices for "Add to a person".
//!
//! `/api/photos` is on Python's content-filtered list, and the front door's read connection is the filtered one, so both see only what the
//! current SFW / NSFW mode shows, with Python's own SQL. Input Python would read differently goes to Python: a repeated query name, a number
//! in a spelling `int()` (or FastAPI) reads its own way, and a search made only of separators (Python's query then fails).

use ax_config::pyfmt::{is_py_space, py_str_or_empty, py_strip};
use ax_db::rusqlite::types::Value as Sql;
use hyper::{HeaderMap, Response, StatusCode};
use serde_json::{json, Value};

use crate::auth::json_error;
use crate::native::{query_params, rows_with, Native};
use crate::native_mapping::plain_int;
use crate::optimize::json_response;
use crate::proxy::Body;

/// The search's inputs: the words (at most 6), the whole query for the "starts with" order, and the limit. `Some(None)`: fewer than two
/// characters, an empty answer. `None`: Python answers.
#[allow(clippy::type_complexity)]
pub(crate) fn search_args(query: Option<&str>) -> Option<Option<(Vec<String>, String, i64)>> {
    let q = query_params(query)?;
    // str(q or "").strip()[:100]
    let text: String = py_strip(q.get("q").map(String::as_str).unwrap_or("")).chars().take(100).collect();
    // int(limit, default "12"), ValueError -> 12, then 1..24; int() takes spellings plain_int does not (spaces, a sign, underscores)
    let limit = match q.get("limit").map(String::as_str) {
        None => 12,
        Some(s) => match plain_int(s) {
            Some(n) => n,
            None if s.is_empty() => 12,
            None => return None,
        },
    }
    .clamp(1, 24);
    if text.chars().count() < 2 {
        return Some(None);
    }
    // re.split(r"[\s,]+", query), empty parts dropped, the first 6
    let words: Vec<String> = text.split(|c: char| c == ',' || is_py_space(c)).filter(|w| !w.is_empty()).take(6).map(String::from).collect();
    if words.is_empty() {
        return None;
    }
    Some(Some((words, text, limit)))
}

/// `of-photo`'s inputs: FastAPI's `channel_id: str = ""` and `message_id: int = 0`. `Err`: Python's 400. `None`: Python answers.
pub(crate) fn photo_args(query: Option<&str>) -> Option<Result<(String, i64), ()>> {
    let q = query_params(query)?;
    let channel = q.get("channel_id").cloned().unwrap_or_default();
    let message = match q.get("message_id") {
        None => 0,
        Some(s) => plain_int(s)?, // FastAPI's int takes other spellings, and refuses "" with its own 422
    };
    Some(if channel.is_empty() || message <= 0 { Err(()) } else { Ok((channel, message)) })
}

impl Native {
    pub(crate) async fn face_performer_search(&self, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let Some((words, text, limit)) = search_args(query)? else {
            return Some(json_response(request, br#"{"ok":true,"items":[]}"#.to_vec()));
        };
        let read = self
            .db
            .read(move |c| {
                let clause = vec!["(name LIKE ? COLLATE NOCASE OR COALESCE(aliases,'') LIKE ? COLLATE NOCASE)"; words.len()].join(" AND ");
                let mut args: Vec<Sql> = Vec::new();
                for w in &words {
                    args.push(Sql::Text(format!("%{w}%")));
                    args.push(Sql::Text(format!("%{w}%")));
                }
                args.push(Sql::Text(format!("{text}%")));
                args.push(Sql::Integer(limit));
                let rows = rows_with(
                    c,
                    &format!("SELECT id,name,image FROM performers WHERE {clause} ORDER BY CASE WHEN name LIKE ? COLLATE NOCASE THEN 0 ELSE 1 END,name COLLATE NOCASE LIMIT ?"),
                    ax_db::rusqlite::params_from_iter(args),
                )?;
                let mut items = Vec::new();
                for r in rows {
                    let Some(id) = r.get("id").and_then(Value::as_i64) else { return Ok(None) };
                    let Ok(name) = py_str_or_empty(r.get("name").unwrap_or(&Value::Null)) else { return Ok(None) };
                    let url = if id != 0 { format!("/api/performers/{id}/image") } else { String::new() };
                    items.push(json!({"id": id, "name": name, "image_url": url}));
                }
                Ok(Some(json!({"ok": true, "items": items})))
            })
            .await;
        match read {
            Ok(None) => None,
            other => self.reply(other.map(|v| v.unwrap_or(Value::Null)), request, "face performer search"),
        }
    }

    pub(crate) async fn faces_of_photo(&self, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let Ok((channel, message)) = photo_args(query)? else {
            return Some(json_error(StatusCode::BAD_REQUEST, "A photo (channel_id and message_id) is required"));
        };
        let read = self
            .db
            .read(move |c| {
                rows_with(
                    c,
                    "SELECT d.id AS detection_id, d.group_id, g.performer_id, COALESCE(pr.name,'') AS performer_name FROM photo_face_detections d \
                     JOIN photo_library_items p ON p.id=d.photo_id LEFT JOIN photo_face_groups g ON g.id=d.group_id LEFT JOIN performers pr ON pr.id=g.performer_id \
                     WHERE p.channel_id=? AND p.message_id=? ORDER BY d.id",
                    (channel, message),
                )
            })
            .await;
        let faces = read.map(|rows| {
            let mut faces = Vec::new();
            for r in rows {
                let id = r.get("detection_id").and_then(Value::as_i64)?;
                faces.push(json!({
                    "detection_id": id,
                    "crop_url": format!("/api/photos/faces/crops/{id}"),
                    "group_id": r.get("group_id").cloned().unwrap_or(Value::Null),
                    "performer_id": r.get("performer_id").cloned().unwrap_or(Value::Null),
                    "performer_name": r.get("performer_name").cloned().unwrap_or(Value::Null),
                }));
            }
            Some(json!({"ok": true, "faces": faces}))
        });
        match faces {
            Ok(None) => None,
            other => self.reply(other.map(|v| v.unwrap_or(Value::Null)), request, "faces of a photo"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_inputs_like_python() {
        let words = |q: &str| search_args(Some(q)).unwrap().unwrap().0;
        assert_eq!(words("q=stone%20ava"), vec!["stone", "ava"]);
        assert_eq!(words("q=%20a,,b%E3%80%80c%1Fd%20"), vec!["a", "b", "c", "d"], "commas and Python's whitespace, including U+3000 and \\x1f");
        assert_eq!(words("q=1+2+3+4+5+6+7+8").len(), 6);
        assert_eq!(search_args(Some("q=a")), Some(None), "one character: nothing");
        assert_eq!(search_args(Some("q=%20%20a%20%20")), Some(None), "one after stripping");
        assert_eq!(search_args(None), Some(None));
        assert_eq!(search_args(Some("q=,,")), None, "only separators: Python's query fails");
        let text = search_args(Some(&format!("q={}", "é".repeat(150)))).unwrap().unwrap().1;
        assert_eq!(text.chars().count(), 100, "the first 100 characters, not bytes");
        let limit = |q: &str| search_args(Some(q)).map(|a| a.unwrap().2);
        assert_eq!(limit("q=ab"), Some(12));
        assert_eq!(limit("q=ab&limit="), Some(12), "ValueError -> 12");
        assert_eq!(limit("q=ab&limit=0"), Some(1));
        assert_eq!(limit("q=ab&limit=99"), Some(24));
        assert_eq!(limit("q=ab&limit=%2B5"), None, "int() takes it");
        assert_eq!(limit("q=ab&limit=x"), None);
        assert_eq!(search_args(Some("q=ab&q=cd")), None, "repeated");
    }

    #[test]
    fn photo_inputs_like_fastapi() {
        assert_eq!(photo_args(Some("channel_id=-7&message_id=5")), Some(Ok(("-7".into(), 5))));
        assert_eq!(photo_args(Some("channel_id=%20-7%20&message_id=5")), Some(Ok((" -7 ".into(), 5))), "not stripped");
        assert_eq!(photo_args(None), Some(Err(())));
        assert_eq!(photo_args(Some("message_id=5")), Some(Err(())));
        assert_eq!(photo_args(Some("channel_id=-7")), Some(Err(())));
        assert_eq!(photo_args(Some("channel_id=-7&message_id=-5")), Some(Err(())));
        assert_eq!(photo_args(Some("channel_id=-7&message_id=")), None, "FastAPI's 422");
        assert_eq!(photo_args(Some("channel_id=-7&message_id=%2B5")), None);
    }
}
