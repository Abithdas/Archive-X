//! A sent copy's bookkeeping and the repair of its cover (`engines/telegram_sender.py`): `repair_existing_cover` gives an already-sent
//! video its custom cover without sending it again; `_register_copy` writes the send log, the destination's Library row (its
//! relationships copied from the source) and its cached still; `_record_verified_send_copy` is the Library ledger's record of the copy
//! ([`send_copy_delivery`], written by `ax_db::upgrade::record_verified_delivery`); `reconcile_existing_send_copy` records it again
//! for a copy sent before.

use std::future::Future;
use std::sync::Mutex;

use ax_config::pyfmt::{py_strip, py_truthy};
use ax_db::rusqlite::{self, params, types::Value as Sql, Connection, OptionalExtension};
use ax_db::upgrade::delivery::Delivery;
use serde_json::{json, Map, Value};

use crate::cover::{message_has_custom_cover, upload_cover_photo, CoverReuse, Sending};
use crate::local_send::SendError;
use crate::send_retry::{retry, Pause};
use crate::send_settings::{ensure_sent_log, video_fields, VideoFields};
use crate::split::{py_float, py_int, py_str};
use crate::TelegramApi;

fn first_message(found: Vec<Option<crate::Message>>) -> Option<crate::Message> {
    found.into_iter().flatten().next()
}

/// `repair_existing_cover(db, client, source_channel_id, source_message_id, target_channel_id, target_message_id, thumb_getter)`: the
/// destination video gets the custom cover in place (`messages.editMessage`, keeping its document), and Telegram must show it after.
/// The sheet is asked for (`thumb`, with the source's channel and message) only when the destination has no cover yet. Answers
/// Python's dict.
#[allow(clippy::too_many_arguments)]
pub async fn repair_existing_cover<T, P, F, Fut>(
    api: &T,
    sending: &Sending<'_, P>,
    reuse: &CoverReuse,
    source_channel_id: i64,
    source_message_id: i64,
    target_channel_id: i64,
    target_message_id: i64,
    thumb: F,
) -> Result<Value, SendError>
where
    T: TelegramApi,
    P: Pause,
    F: FnOnce(i64, i64) -> Fut,
    Fut: Future<Output = Option<Vec<u8>>>,
{
    let source = first_message(api.messages(source_channel_id, &[source_message_id]).await.map_err(SendError::Telegram)?);
    let dest = first_message(api.messages(target_channel_id, &[target_message_id]).await.map_err(SendError::Telegram)?);
    if source.as_ref().and_then(|m| m.document.as_ref()).is_none() {
        return Err(SendError::Missing("Source video no longer exists".into()));
    }
    let Some(dest) = dest.filter(|m| m.document.is_some()) else {
        return Err(SendError::Missing("Destination video message no longer exists".into()));
    };
    if message_has_custom_cover(&dest) {
        return Ok(json!({"ok": true, "changed": false, "message_id": dest.id, "detail": "cover already present"}));
    }
    let sheet = thumb(source_channel_id, source_message_id).await.filter(|t| !t.is_empty());
    let Some(sheet) = sheet else {
        return Err(SendError::Runtime("No custom thumbnail is available for this video".into()));
    };
    api.channel(target_channel_id).await.map_err(SendError::Telegram)?;
    let cover = upload_cover_photo(api, target_channel_id, &sheet, None, reuse, sending).await.map_err(SendError::Fault)?;
    let document = dest.document.as_ref().expect("checked");
    retry(|| api.edit_cover(target_channel_id, dest.id, document, cover), 3, 1.0, 30.0, None, sending.pause, &mut |s| {
        sending.timer.lock().unwrap_or_else(|p| p.into_inner()).flood(s as f64)
    })
    .await
    .map_err(SendError::Telegram)?;
    let checked = first_message(api.messages(target_channel_id, &[dest.id]).await.map_err(SendError::Telegram)?);
    if !checked.as_ref().is_some_and(message_has_custom_cover) {
        return Err(SendError::Runtime("Telegram did not persist the custom video cover".into()));
    }
    Ok(json!({"ok": true, "changed": true, "message_id": dest.id}))
}

/// A sent copy for [`register_copy`].
pub struct Copy<'a> {
    pub channel_id: &'a str,
    pub message_id: i64,
    /// The destination channel's marked id, as text.
    pub target_id: &'a str,
    pub sent_id: i64,
    /// The size Telegram shows for the sent file (used when the Library row has none).
    pub sent_size: i64,
    /// The separate contact-sheet document.
    pub thumb_message_id: Option<i64>,
    /// Whether a sheet was sent as the cover (the row's `thumbnail_status` is then `COVER`).
    pub has_thumb: bool,
    /// The source's caption fields and Library row (`_video_fields`).
    pub fields: &'a VideoFields,
    pub caption: Option<&'a str>,
    /// The representative still, cached as the destination's Library thumbnail.
    pub playback_snapshot: Option<&'a [u8]>,
    /// `config.now_iso()`
    pub now: &'a str,
}

/// A Library row's value as SQLite gets it back.
fn sql(v: Option<&Value>) -> Sql {
    match v {
        None | Some(Value::Null) => Sql::Null,
        Some(Value::Bool(b)) => Sql::Integer(i64::from(*b)),
        Some(Value::Number(n)) => n.as_i64().map(Sql::Integer).unwrap_or_else(|| Sql::Real(n.as_f64().unwrap_or(0.0))),
        Some(Value::String(s)) => Sql::Text(s.clone()),
        Some(other) => Sql::Text(other.to_string()),
    }
}

/// `src.get(key) or fallback`
fn or(row: &Map<String, Value>, key: &str, fallback: Sql) -> Sql {
    match row.get(key) {
        Some(v) if py_truthy(v) => sql(Some(v)),
        _ => fallback,
    }
}

/// `_register_copy(db, channel_id, message_id, target_id, sent, thumb_msg, thumb, v, playback_snapshot=)`: one transaction.
pub fn register_copy(conn: &Connection, c: &Copy<'_>) -> rusqlite::Result<()> {
    ensure_sent_log(conn)?;
    let tx = conn.unchecked_transaction()?;
    let src = &c.fields.row;
    let v = &c.fields.fields;
    tx.execute(
        "INSERT INTO sent_log(source_channel,message_id,target_channel,sent_message_id,thumb_message_id,sent_at) VALUES(?,?,?,?,?,?)",
        params![c.channel_id, c.message_id, c.target_id, c.sent_id, c.thumb_message_id, c.now],
    )?;
    let values: Vec<Sql> = vec![
        Sql::Text(c.target_id.into()),
        Sql::Integer(c.sent_id),
        Sql::Text(v.filename.clone()),
        or(src, "title", Sql::Text(v.title.clone())),
        or(src, "size", Sql::Integer(c.sent_size)),
        Sql::Real(v.duration),
        or(src, "width", Sql::Integer(0)),
        or(src, "height", Sql::Integer(0)),
        or(src, "fps", Sql::Integer(0)),
        sql(src.get("codec")),
        sql(src.get("audio_codec")),
        sql(src.get("orientation")),
        sql(src.get("resolution_category")),
        sql(src.get("streamable")),
        c.thumb_message_id.map_or(Sql::Null, Sql::Integer),
        if c.has_thumb { Sql::Text("COVER".into()) } else { Sql::Null },
        c.caption.filter(|t| !t.is_empty()).map_or(Sql::Null, |t| Sql::Text(t.into())),
        Sql::Text(c.now.into()),
        sql(src.get("release_date")),
        sql(src.get("metadata_source")),
        sql(src.get("provider_scene_id")),
        sql(src.get("provider_updated_at")),
        sql(src.get("metadata_synced_at")),
        sql(src.get("scene_type")),
        sql(src.get("site_name")),
        sql(src.get("site_url")),
        sql(src.get("provider_url")),
        sql(src.get("provider_payload")),
        Sql::Text("SENT".into()),
        Sql::Text(c.now.into()),
        Sql::Text(c.now.into()),
    ];
    tx.execute(
        "INSERT OR IGNORE INTO media(source_channel,source_message_id,filename,title,size,duration,width,height, fps,codec,audio_codec,\
         orientation,resolution_category,streamable,thumbnail_message_id,thumbnail_status, caption,upload_date,release_date,metadata_source,\
         provider_scene_id,provider_updated_at,metadata_synced_at, scene_type,site_name,site_url,provider_url,provider_payload,status,\
         created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        rusqlite::params_from_iter(values),
    )?;
    let new: Option<i64> = tx
        .query_row("SELECT id FROM media WHERE source_channel=? AND source_message_id=?", params![c.target_id, c.sent_id], |r| r.get(0))
        .optional()?;
    let old = src.get("id").filter(|v| py_truthy(v)).map(|v| sql(Some(v)));
    if let (Some(nid), Some(old)) = (new, old) {
        for statement in [
            "INSERT OR IGNORE INTO video_studios(video_id,studio_id) SELECT ?,studio_id FROM video_studios WHERE video_id=?",
            "INSERT OR IGNORE INTO video_tags(video_id,tag_id) SELECT ?,tag_id FROM video_tags WHERE video_id=?",
            "INSERT OR IGNORE INTO video_performers(video_id,performer_id) SELECT ?,performer_id FROM video_performers WHERE video_id=?",
            "INSERT OR IGNORE INTO video_performers(video_id,performer_id) SELECT ?,performer_id FROM local_video_performers WHERE video_id=?",
        ] {
            tx.execute(statement, params![nid, old])?;
        }
    }
    if let Some(still) = c.playback_snapshot.filter(|s| !s.is_empty()) {
        tx.execute(
            "INSERT OR REPLACE INTO thumbnail_cache(source_channel,video_message_id,thumbnail_message_id,mime,width,height,data,source,updated_at) \
             VALUES(?,?,?,?,?,?,?,?,?)",
            params![c.target_id, c.sent_id, c.thumb_message_id, "image/jpeg", 0, 0, still, "playback-snapshot", c.now],
        )?;
    }
    tx.execute("UPDATE channels SET updated_at=? WHERE telegram_id=?", params![c.now, c.target_id])?;
    tx.commit()
}

/// `int(value or 0)`
fn int_of(v: Option<&Value>) -> i64 {
    v.filter(|v| py_truthy(v)).and_then(py_int).unwrap_or(0)
}

/// `float(value or 0)`
fn float_of(v: Option<&Value>) -> f64 {
    v.filter(|v| py_truthy(v)).and_then(py_float).unwrap_or(0.0)
}

/// `str(value or "")`
fn text_of(v: Option<&Value>) -> String {
    v.filter(|v| py_truthy(v)).map(py_str).unwrap_or_default()
}

/// `_record_verified_send_copy(db, source_channel, source_message_id, destination_channel, video_id, thumbnail_id, v, caption)`: what
/// the Library ledger is asked to record for a verified Telegram-to-Telegram copy.
pub fn send_copy_delivery(
    source_channel: &str,
    source_message_id: i64,
    destination_channel: &str,
    destination_video_message_id: i64,
    destination_thumbnail_message_id: Option<i64>,
    v: &VideoFields,
    caption: &str,
) -> Delivery {
    let src = &v.row;
    let identity = ["oshash", "identity_key", "uploaded_oshash"].iter().find_map(|k| src.get(*k).filter(|x| py_truthy(x))).map(py_str).unwrap_or_default();
    let filename = if v.fields.filename.is_empty() { text_of(src.get("filename")) } else { v.fields.filename.clone() };
    let duration = if v.fields.duration != 0.0 { v.fields.duration } else { float_of(src.get("duration")) };
    let height = match int_of(src.get("height")) {
        0 => v.fields.height,
        h => h,
    };
    Delivery {
        destination_channel: destination_channel.to_string(),
        destination_video_message_id,
        destination_thumbnail_message_id: destination_thumbnail_message_id.unwrap_or(0),
        source_channel: source_channel.to_string(),
        source_message_id,
        source_media_id: Some(int_of(src.get("id"))).filter(|&id| id != 0),
        identity_key: py_strip(&identity).to_string(),
        filename,
        file_path: None,
        file_size: int_of(src.get("size")),
        duration,
        width: int_of(src.get("width")),
        height,
        fps: float_of(src.get("fps")),
        bitrate: int_of(src.get("bitrate")),
        codec: text_of(src.get("codec")),
        audio_codec: text_of(src.get("audio_codec")),
        caption: caption.to_string(),
        action: "SEND".into(),
    }
}

/// Why a copy could not be recorded: the database failed, or the ledger refused the record (Python's `ValueError`).
#[derive(Debug)]
pub enum CopyError {
    Db(rusqlite::Error),
    Ledger(String),
}

impl CopyError {
    pub fn class(&self) -> &'static str {
        match self {
            Self::Db(_) => "DatabaseError",
            Self::Ledger(_) => "ValueError",
        }
    }
}

impl std::fmt::Display for CopyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Db(e) => e.fmt(f),
            Self::Ledger(t) => f.write_str(t),
        }
    }
}

impl From<rusqlite::Error> for CopyError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Db(e)
    }
}

/// The ledger's write ([`ax_db::upgrade::record_verified_delivery`] in the app): answers its dict.
pub type RecordFn<'a> = dyn Fn(&Delivery) -> Result<Value, CopyError> + Sync + 'a;

/// `reconcile_existing_send_copy(db, client, source_channel, source_message_id, target_channel)`: the newest logged send of the source
/// to the target is recorded in the Library again, unless the Library already shows it (`already_ready`). `None` when there is
/// nothing to record: no send logged, the copy gone from Telegram (or Telegram failing), or no Library row of the source.
pub async fn reconcile_existing_send_copy<T: TelegramApi>(
    api: &T,
    conn: &Mutex<Connection>,
    source_channel: &str,
    source_message_id: i64,
    target_channel: i64,
    record: &RecordFn<'_>,
) -> Result<Option<Value>, CopyError> {
    let target = target_channel.to_string();
    let (video_id, thumb_id) = {
        let db = conn.lock().unwrap_or_else(|p| p.into_inner());
        let row: Option<(Option<i64>, Option<i64>)> = db
            .query_row(
                "SELECT sent_message_id,thumb_message_id FROM sent_log WHERE source_channel=? AND message_id=? AND target_channel=? \
                 ORDER BY sent_at DESC LIMIT 1",
                params![source_channel, source_message_id, target],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((video, thumb)) = row else { return Ok(None) };
        let video = video.unwrap_or(0);
        if video <= 0 {
            return Ok(None);
        }
        // the Library view may not exist yet: then nothing is ready
        let ready = db
            .query_row("SELECT 1 FROM archive_x_library_media WHERE source_channel=? AND source_message_id=? LIMIT 1", params![target, video], |_| Ok(()))
            .optional()
            .ok()
            .flatten()
            .is_some();
        if ready {
            return Ok(Some(json!({"library_ready": true, "already_ready": true, "library_media_id": null, "filename": ""})));
        }
        (video, thumb.unwrap_or(0))
    };
    if api.channel(target_channel).await.is_err() {
        return Ok(None);
    }
    let Ok(found) = api.messages(target_channel, &[video_id]).await else { return Ok(None) };
    let Some(destination) = first_message(found).filter(|m| m.document.is_some()) else { return Ok(None) };
    let (fields, stored) = {
        let db = conn.lock().unwrap_or_else(|p| p.into_inner());
        let fields = video_fields(&db, source_channel, source_message_id, None)?;
        let stored: Option<Option<String>> = db
            .query_row("SELECT caption FROM media WHERE source_channel=? AND source_message_id=? LIMIT 1", params![target, video_id], |r| r.get(0))
            .optional()?;
        (fields, stored.flatten().unwrap_or_default())
    };
    if fields.row.is_empty() {
        return Ok(None);
    }
    let caption = if stored.is_empty() { destination.text.clone() } else { stored };
    let delivery = send_copy_delivery(source_channel, source_message_id, &target, video_id, Some(thumb_id).filter(|&t| t != 0), &fields, &caption);
    let mut result = record(&delivery)?;
    let ready = result.get("snapshot_state").filter(|v| py_truthy(v)).map(py_str).unwrap_or_default().to_uppercase() == "READY";
    if let Some(m) = result.as_object_mut() {
        m.insert("library_ready".into(), json!(ready));
        m.insert("already_ready".into(), json!(false));
    }
    Ok(Some(result))
}
