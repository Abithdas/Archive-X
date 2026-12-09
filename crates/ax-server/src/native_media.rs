//! Library favourites: `POST /api/library/{id}/favorite` and `POST /api/library/bulk-favorite` (routes_library.py).
//!
//! Both write the `favorite` column of `media` (ADR 0007, second amendment). Anything the Python handler would answer with an error or
//! read in a special way (a body that is not an object, ids written as text, more than 500 ids) is declined, so Python answers it as before.

use std::collections::HashSet;

use ax_db::rusqlite::{params_from_iter, OptionalExtension};
use hyper::{HeaderMap, Response, StatusCode};
use serde_json::{json, Value};

use crate::auth::json_error;
use crate::native::Native;
use crate::native_play::now_iso;
use crate::optimize::json_response;
use crate::proxy::Body;

const MAX_IDS: usize = 500;

impl Native {
    /// Flip the favourite mark of one video; 404 when the row is gone.
    pub(crate) async fn library_favorite_toggle(&self, media_id: i64, request: &HeaderMap) -> Option<Response<Body>> {
        let result = self
            .writer
            .write(move |c| {
                c.query_row("UPDATE media SET favorite = CASE WHEN favorite THEN 0 ELSE 1 END WHERE id=? RETURNING favorite", [media_id], |r| r.get::<_, Option<i64>>(0))
                    .optional()
            })
            .await;
        match result {
            Ok(Some(value)) => Some(json_response(request, serde_json::to_vec(&json!({ "ok": true, "favorite": value.unwrap_or(0) != 0 })).unwrap_or_default())),
            Ok(None) => Some(json_error(StatusCode::NOT_FOUND, "Not found")),
            Err(e) => {
                tracing::error!("library favourite: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The favourite could not be saved"))
            }
        }
    }

    /// Set the favourite mark of up to 500 videos at once. Ids that do not exist are reported, not an error.
    pub(crate) async fn library_bulk_favorite(&self, body: &[u8], request: &HeaderMap) -> Option<Response<Body>> {
        let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(body) else { return None };
        let Some(Value::Array(raw)) = obj.get("media_ids") else { return None };
        let Some(Value::Bool(favorite)) = obj.get("favorite") else { return None };
        let favorite = *favorite;
        // Python takes int(value) of anything; only plain JSON integers are handled here.
        let mut requested = Vec::new();
        for v in raw {
            requested.push(v.as_i64()?); // floats and text give None
        }
        let mut seen = HashSet::new();
        let ids: Vec<i64> = requested.into_iter().filter(|v| *v > 0 && seen.insert(*v)).collect();
        if ids.is_empty() || ids.len() > MAX_IDS || raw.len() > MAX_IDS {
            return None; // the 400 and 413 answers are Python's
        }
        let now = now_iso();
        let wanted = ids.clone();
        let result = self
            .writer
            .write(move |c| {
                let marks = vec!["?"; wanted.len()].join(",");
                let found: HashSet<i64> = {
                    let mut stmt = c.prepare(&format!("SELECT id FROM media WHERE id IN ({marks})"))?;
                    let rows = stmt.query_map(params_from_iter(wanted.iter()), |r| r.get::<_, i64>(0))?;
                    rows.collect::<Result<_, _>>()?
                };
                // SQLite walks an IN list in key order, so Python lists the found ids ascending
                let mut valid: Vec<i64> = found.into_iter().collect();
                valid.sort_unstable();
                if !valid.is_empty() {
                    let marks = vec!["?"; valid.len()].join(",");
                    let mut args: Vec<ax_db::rusqlite::types::Value> = vec![i64::from(favorite).into(), now.into()];
                    args.extend(valid.iter().map(|v| (*v).into()));
                    c.execute(&format!("UPDATE media SET favorite=?, updated_at=? WHERE id IN ({marks})"), params_from_iter(args))?;
                }
                Ok(valid)
            })
            .await;
        match result {
            Ok(valid) => {
                let set: HashSet<i64> = valid.iter().copied().collect();
                let missing: Vec<i64> = ids.iter().copied().filter(|v| !set.contains(v)).collect();
                let payload = json!({ "ok": true, "favorite": favorite, "updated": valid.len(), "media_ids": valid, "missing_ids": missing });
                Some(json_response(request, serde_json::to_vec(&payload).unwrap_or_default()))
            }
            Err(e) => {
                tracing::error!("bulk favourite: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The favourites could not be saved"))
            }
        }
    }
}

/// One video of the recommendations as `media_recommendations` shapes it: the names as lists, the first studio, `id` the Telegram message
/// number, `_cid` the channel, a display name and the thumbnail's message. `None` for a value Python reads its own way.
fn recommended(mut d: serde_json::Map<String, Value>) -> Option<Value> {
    use ax_config::pyfmt::py_truthy;
    let names = |d: &serde_json::Map<String, Value>, k: &str| -> Option<Vec<String>> {
        Some(match d.get(k) {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::String(s)) => s.split(',').filter(|x| !x.is_empty()).map(str::to_string).collect(),
            Some(_) => return None,
        })
    };
    let (performers, studios, tags) = (names(&d, "performers")?, names(&d, "studios")?, names(&d, "tags")?);
    let studio = studios.first().cloned().unwrap_or_default();
    d.insert("performers".into(), json!(performers));
    d.insert("studios".into(), json!(studios));
    d.insert("tags".into(), json!(tags));
    d.insert("studio".into(), json!(studio));
    let message = d.get("source_message_id").cloned().unwrap_or(Value::Null);
    let id = message.as_i64()?; // int(): text or a fraction is left to Python
    d.insert("id".into(), json!(id));
    let channel = d.get("source_channel").cloned().unwrap_or(Value::Null);
    d.insert("_cid".into(), channel);
    let pick = |d: &serde_json::Map<String, Value>, k: &str| d.get(k).filter(|v| py_truthy(v)).cloned();
    let name = pick(&d, "title").or_else(|| pick(&d, "filename")).unwrap_or_else(|| json!(format!("video {id}")));
    d.insert("name".into(), name);
    let thumbnail = pick(&d, "thumbnail_message_id").unwrap_or(message);
    d.insert("thumbnail_id".into(), thumbnail);
    Some(Value::Object(d))
}

impl Native {
    /// `GET /api/media/{id}/recommendations` (routes_experience `media_recommendations`): up to 18 other videos sharing a performer, a
    /// studio or a tag, newest first. `/api/media` is content-filtered: the views hide the other mode's videos and names, as in Python.
    pub(crate) async fn media_recommendations(&self, media_id: i64, request: &HeaderMap) -> Option<Response<Body>> {
        let read = self
            .db
            .read(move |c| {
                if c.query_row("SELECT 1 FROM media WHERE id=?", [media_id], |_| Ok(())).optional()?.is_none() {
                    return Ok(Some(Err(())));
                }
                // int(r[...]) of each link: a value that is not an integer is left to Python
                let ids = |sql: &str| -> ax_db::rusqlite::Result<Option<Vec<i64>>> {
                    let mut stmt = c.prepare(sql)?;
                    let got = stmt.query_map([media_id], |r| {
                        Ok(match r.get_ref(0)? {
                            ax_db::rusqlite::types::ValueRef::Integer(i) => Some(i),
                            _ => None,
                        })
                    })?;
                    got.collect()
                };
                let (Some(performers), Some(studios), Some(tags)) = (
                    ids("SELECT performer_id FROM video_performers WHERE video_id=?")?,
                    ids("SELECT studio_id FROM video_studios WHERE video_id=?")?,
                    ids("SELECT tag_id FROM video_tags WHERE video_id=?")?,
                ) else {
                    return Ok(None);
                };
                let mut clauses = Vec::new();
                let mut params: Vec<i64> = vec![media_id];
                for (list, sql) in [
                    (&performers, "m.id IN (SELECT video_id FROM video_performers WHERE performer_id IN ({ph}))"),
                    (&studios, "m.id IN (SELECT video_id FROM video_studios WHERE studio_id IN ({ph}))"),
                    (&tags, "m.id IN (SELECT video_id FROM video_tags WHERE tag_id IN ({ph}))"),
                ] {
                    if !list.is_empty() {
                        clauses.push(format!("({})", sql.replace("{ph}", &vec!["?"; list.len()].join(","))));
                        params.extend(list.iter());
                    }
                }
                if clauses.is_empty() {
                    return Ok(Some(Ok(Vec::new())));
                }
                let sql = format!(
                    "SELECT m.*, GROUP_CONCAT(DISTINCT p.name) performers, GROUP_CONCAT(DISTINCT s.name) studios, GROUP_CONCAT(DISTINCT t.name) tags \
                     FROM archive_x_published_media m LEFT JOIN video_performers vp ON vp.video_id=m.id LEFT JOIN performers p ON p.id=vp.performer_id \
                     LEFT JOIN video_studios vs ON vs.video_id=m.id LEFT JOIN studios s ON s.id=vs.studio_id \
                     LEFT JOIN video_tags vt ON vt.video_id=m.id LEFT JOIN tags t ON t.id=vt.tag_id \
                     WHERE m.id<>? AND ({}) GROUP BY m.id ORDER BY COALESCE(m.upload_date,m.updated_at) DESC LIMIT 18",
                    clauses.join(" OR ")
                );
                let mut stmt = c.prepare(&sql)?;
                let names: Vec<String> = stmt.column_names().map(str::to_string).collect();
                let rows = stmt.query_map(params_from_iter(params), |row| {
                    let mut m = serde_json::Map::new();
                    for (i, name) in names.iter().enumerate() {
                        // dict(row): a repeated column name keeps its first place and its last value, as a Map insert does
                        let Some(v) = crate::native_mapping::python_json_value(row.get_ref(i)?) else { return Ok(None) };
                        m.insert(name.clone(), v);
                    }
                    Ok(Some(m))
                })?;
                let Some(rows) = rows.collect::<ax_db::rusqlite::Result<Option<Vec<_>>>>()? else { return Ok(None) };
                Ok(Some(Ok(rows)))
            })
            .await;
        let rows = match read {
            Ok(None) => return None,
            Ok(Some(Err(()))) => return Some(json_error(StatusCode::NOT_FOUND, "Media not found")),
            Ok(Some(Ok(rows))) => rows,
            Err(e) => return self.reply(Err(e), request, "recommendations"),
        };
        let items = rows.into_iter().map(recommended).collect::<Option<Vec<_>>>()?;
        Some(json_response(request, serde_json::to_vec(&json!({ "items": items })).unwrap_or_default()))
    }
}
