//! The Telegram document registry (`core/telegram_registry.py`): what is known of each Telegram document and where it is.
//!
//! A document's Telegram id is its identity across channels (`doc:<id>`); a message seen without one is kept under its location
//! (`legacy:<channel>:<message>`) until a later look shows the document. Nothing here asks Telegram for bytes. The tables are made by
//! the database's upgrade (`upgrade::registry::ensure_telegram_registry`); these are the reads and writes of the running app:
//! - [`register_known_message`]: a message's inventory, never downgrading what an earlier look or a preparation found;
//! - [`mark_prepared`], once per document; [`document_for_location`];
//! - a channel's scan records and their diagnostics ([`record_channel_scan`], [`recent_channel_scan_diagnostics`],
//!   [`advance_channel_high_water`], which also moves the quick scan's checkpoint setting);
//! - the thumbnail links ([`resolve_linked_thumbnail_message_id`], [`thumbnail_message_is_unshared`], which fails closed);
//! - [`rekey_location`], a location moved with its document; and the rows of the moved sources still to be deleted
//!   ([`due_move_cleanups`] and what becomes of each), which `ax_telegram::move_cleanup` works through.
//!
//! Every write is committed at once (the connection is in autocommit). The time of each write is the caller's `now`
//! (Python's `config.now_iso()`).

use std::fmt;

use ax_config::pyfmt::{py_float_str, py_int_str, py_truthy};
use ax_core::pyjson::dumps_with;
use rusqlite::types::{Value as Sql, ValueRef};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{Map, Value};

use crate::settings::{self, py_str, SettingsError, Stores};

#[derive(Debug)]
pub enum RegistryError {
    /// What Python refuses with a `ValueError`; the text is Python's.
    Invalid(String),
    Sql(rusqlite::Error),
    Settings(SettingsError),
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(text) => f.write_str(text),
            Self::Sql(e) => write!(f, "{e}"),
            Self::Settings(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for RegistryError {}

impl From<rusqlite::Error> for RegistryError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sql(e)
    }
}

impl From<SettingsError> for RegistryError {
    fn from(e: SettingsError) -> Self {
        Self::Settings(e)
    }
}

pub type R<T> = Result<T, RegistryError>;

/// `json.dumps(value, ensure_ascii=False, separators=(",", ":"))`.
fn compact(value: &Value) -> String {
    dumps_with(value, false, (",", ":"))
}

/// `int(value)` of a JSON value: an integer, a float cut to its whole part, a bool, or text Python reads as an integer.
pub fn py_int(value: &Value) -> R<i64> {
    match value {
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::Number(n) => Ok(n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0).trunc() as i64)),
        Value::String(s) => py_int_str(s).map_err(|e| RegistryError::Invalid(e.to_string())),
        other => Err(RegistryError::Invalid(format!("int() argument must be a string or a real number, not {}", ax_config::pyfmt::py_type_name(other)))),
    }
}

/// `float(value)` of a JSON value.
fn py_float(value: &Value) -> R<f64> {
    match value {
        Value::Bool(b) => Ok(f64::from(u8::from(*b))),
        Value::Number(n) => Ok(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => py_float_str(s).map_err(|e| RegistryError::Invalid(e.to_string())),
        other => Err(RegistryError::Invalid(format!("float() argument must be a string or a real number, not '{}'", ax_config::pyfmt::py_type_name(other)))),
    }
}

/// `record.get(a) or record.get(b) or …`: the first truthy value, or none.
fn first<'a>(record: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().filter_map(|k| record.get(*k)).find(|v| py_truthy(v))
}

/// `str(record.get(a) or … or "")`.
fn text(record: &Map<String, Value>, keys: &[&str]) -> String {
    first(record, keys).map(py_str).unwrap_or_default()
}

/// `int(record.get(a) or … or 0)`.
fn int(record: &Map<String, Value>, keys: &[&str]) -> R<i64> {
    first(record, keys).map(py_int).unwrap_or(Ok(0))
}

/// `str.isdigit()` for the digits Python's sources are written with.
fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())
}

/// A column's value as JSON, as Python's `dict(row)` then `json.dumps` gives it.
fn json_of(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::from(i),
        ValueRef::Real(f) => serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::String(format!("{b:?}")),
    }
}

fn row_map(row: &rusqlite::Row<'_>) -> rusqlite::Result<Map<String, Value>> {
    let stmt = row.as_ref();
    let mut out = Map::new();
    for i in 0..stmt.column_count() {
        out.insert(stmt.column_name(i)?.to_string(), json_of(row.get_ref(i)?));
    }
    Ok(out)
}

/// What [`register_known_message`] answers: the document's key, its Telegram id when known, and which kind of identity it is.
#[derive(Clone, Debug, PartialEq)]
pub struct Registered {
    pub registry_key: String,
    pub document_id: Option<String>,
    pub identity_kind: &'static str,
}

impl Registered {
    pub fn to_json(&self) -> Value {
        serde_json::json!({"registry_key": self.registry_key, "document_id": self.document_id, "identity_kind": self.identity_kind})
    }
}

/// `register_known_message`: the inventory of one message (`record` is the scan's dict: `document_id`, `access_hash`,
/// `file_reference_b64`, `name`/`filename`, `size`/`size_bytes`, `duration`, `width`, `height`, `mime`/`mime_type`, `caption`,
/// `date`/`message_date`, `grouped_id`, `companion_message_ids`, `oshash`, `phash`/`video_phash`). A value it lacks keeps the one
/// saved; a refresh without the document keeps the document identity seen before; preparation is never undone. A legacy key left
/// with no location after the message showed its document is removed.
pub fn register_known_message(
    conn: &Connection,
    now: &str,
    channel: &str,
    message: i64,
    record: &Map<String, Value>,
    media_id: Option<i64>,
    thumbnail_message_id: Option<i64>,
) -> R<Registered> {
    if channel.is_empty() || message <= 0 {
        return Err(RegistryError::Invalid("channel_id and a positive message_id are required".into()));
    }
    if !is_digits(channel.trim_start_matches('-')) {
        return Err(RegistryError::Invalid(format!("not a Telegram channel id: {channel}")));
    }
    let mut document_id = match record.get("document_id") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) if s.is_empty() || s == "0" => String::new(),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => String::new(),
        Some(Value::Bool(false)) => String::new(),
        Some(other) => py_str(other),
    };
    let mut key = if document_id.is_empty() { format!("legacy:{channel}:{message}") } else { format!("doc:{document_id}") };
    let reference = text(record, &["file_reference_b64"]);
    let access_hash = text(record, &["access_hash"]);
    let date = text(record, &["date", "message_date"]);
    let caption = text(record, &["caption"]);
    let mut companions: Vec<Value> = match first(record, &["companion_message_ids"]) {
        Some(Value::Array(items)) => items.clone(),
        Some(Value::String(s)) => s.chars().map(|c| Value::String(c.to_string())).collect(),
        Some(Value::Object(o)) => o.keys().map(|k| Value::String(k.clone())).collect(),
        Some(other) => return Err(RegistryError::Invalid(format!("'{}' object is not iterable", ax_config::pyfmt::py_type_name(other)))),
        None => Vec::new(),
    };
    if let Some(thumb) = thumbnail_message_id.filter(|t| *t != 0) {
        let mut linked = Vec::new();
        for item in &companions {
            if is_digits(&py_str(item)) {
                linked.push(py_int(item)?);
            }
        }
        if !linked.contains(&thumb) {
            companions.push(Value::from(thumb));
        }
    }
    let filename = text(record, &["name", "filename"]);
    let size = int(record, &["size", "size_bytes"])?.max(0);
    let duration = first(record, &["duration"]).map(py_float).unwrap_or(Ok(0.0))?.max(0.0);
    let width = int(record, &["width"])?.max(0);
    let height = int(record, &["height"])?.max(0);
    let mime = text(record, &["mime", "mime_type"]);
    let grouped = text(record, &["grouped_id"]);
    let oshash = text(record, &["oshash"]);
    let phash = text(record, &["phash", "video_phash"]);
    let media_id = media_id.filter(|m| *m != 0);
    let thumbnail = thumbnail_message_id.filter(|t| *t != 0);

    let prior_key: String = conn
        .query_row("SELECT registry_key FROM telegram_document_locations WHERE channel_id=? AND message_id=?", params![channel, message], |r| {
            r.get::<_, Option<String>>(0)
        })
        .optional()?
        .flatten()
        .unwrap_or_default();
    // a refresh without the document object does not downgrade an identity seen before to a location-only key
    if document_id.is_empty() {
        if let Some(seen) = prior_key.strip_prefix("doc:") {
            document_id = seen.to_string();
            key = prior_key.clone();
        }
    }
    let kind = if document_id.is_empty() { "LEGACY_MESSAGE" } else { "TELEGRAM_DOCUMENT" };
    conn.execute(
        "INSERT INTO telegram_document_registry(registry_key,document_id,identity_kind,access_hash,filename,size_bytes,duration,width,height,mime_type,caption,message_date,grouped_id,companion_message_ids_json,known_state,prepared_state,prepared_json,oshash,phash,media_id,created_at,updated_at) \
         VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,'KNOWN','PENDING','{}',?,?,?, ?,?) \
         ON CONFLICT(registry_key) DO UPDATE SET \
         access_hash=CASE WHEN excluded.access_hash<>'' THEN excluded.access_hash ELSE telegram_document_registry.access_hash END, \
         filename=CASE WHEN excluded.filename<>'' THEN excluded.filename ELSE telegram_document_registry.filename END, \
         size_bytes=CASE WHEN excluded.size_bytes>0 THEN excluded.size_bytes ELSE telegram_document_registry.size_bytes END, \
         duration=CASE WHEN excluded.duration>0 THEN excluded.duration ELSE telegram_document_registry.duration END, \
         width=CASE WHEN excluded.width>0 THEN excluded.width ELSE telegram_document_registry.width END, \
         height=CASE WHEN excluded.height>0 THEN excluded.height ELSE telegram_document_registry.height END, \
         mime_type=CASE WHEN excluded.mime_type<>'' THEN excluded.mime_type ELSE telegram_document_registry.mime_type END, \
         caption=CASE WHEN excluded.caption<>'' THEN excluded.caption ELSE telegram_document_registry.caption END, \
         message_date=CASE WHEN excluded.message_date<>'' THEN excluded.message_date ELSE telegram_document_registry.message_date END, \
         grouped_id=CASE WHEN excluded.grouped_id<>'' THEN excluded.grouped_id ELSE telegram_document_registry.grouped_id END, \
         companion_message_ids_json=CASE WHEN excluded.companion_message_ids_json<>'[]' THEN excluded.companion_message_ids_json ELSE telegram_document_registry.companion_message_ids_json END, \
         oshash=CASE WHEN excluded.oshash<>'' THEN excluded.oshash ELSE telegram_document_registry.oshash END, \
         phash=CASE WHEN excluded.phash<>'' THEN excluded.phash ELSE telegram_document_registry.phash END, \
         media_id=COALESCE(excluded.media_id,telegram_document_registry.media_id), updated_at=excluded.updated_at",
        params![
            key,
            (!document_id.is_empty()).then_some(document_id.as_str()),
            kind,
            access_hash,
            filename,
            size,
            duration,
            width,
            height,
            mime,
            caption,
            date,
            grouped,
            compact(&Value::Array(companions)),
            oshash,
            phash,
            media_id,
            now,
            now
        ],
    )?;
    conn.execute(
        "INSERT INTO telegram_document_locations(channel_id,message_id,registry_key,access_hash,file_reference_b64,thumbnail_message_id,message_date,caption,location_state,last_seen_at) \
         VALUES(?,?,?,?,?,?,?,?, 'PRESENT',?) ON CONFLICT(channel_id,message_id) DO UPDATE SET \
         registry_key=excluded.registry_key,access_hash=CASE WHEN excluded.access_hash<>'' THEN excluded.access_hash ELSE telegram_document_locations.access_hash END, \
         file_reference_b64=CASE WHEN excluded.file_reference_b64<>'' THEN excluded.file_reference_b64 ELSE telegram_document_locations.file_reference_b64 END, \
         thumbnail_message_id=COALESCE(excluded.thumbnail_message_id,telegram_document_locations.thumbnail_message_id), \
         message_date=CASE WHEN excluded.message_date<>'' THEN excluded.message_date ELSE telegram_document_locations.message_date END, \
         caption=CASE WHEN excluded.caption<>'' THEN excluded.caption ELSE telegram_document_locations.caption END, \
         location_state='PRESENT',last_seen_at=excluded.last_seen_at",
        params![channel, message, key, access_hash, reference, thumbnail, date, caption, now],
    )?;
    if !prior_key.is_empty() && prior_key != key {
        conn.execute(
            "DELETE FROM telegram_document_registry WHERE registry_key=? AND identity_kind='LEGACY_MESSAGE' \
             AND NOT EXISTS(SELECT 1 FROM telegram_document_locations WHERE registry_key=?)",
            params![prior_key, prior_key],
        )?;
    }
    let identity_kind = if key.starts_with("doc:") { "TELEGRAM_DOCUMENT" } else { "LEGACY_MESSAGE" };
    Ok(Registered { registry_key: key, document_id: (!document_id.is_empty()).then_some(document_id), identity_kind })
}

/// `mark_prepared`: the location's document is PREPARED, once: the first time and what was prepared are kept when it is marked
/// again (after a crash). Hashes given replace the saved ones. False when the location is not known.
pub fn mark_prepared(conn: &Connection, now: &str, channel: &str, message: i64, prepared: Option<&Map<String, Value>>, oshash: &str, phash: &str) -> R<bool> {
    let key: Option<Option<String>> = conn
        .query_row("SELECT registry_key FROM telegram_document_locations WHERE channel_id=? AND message_id=?", params![channel, message], |r| r.get(0))
        .optional()?;
    let Some(key) = key else { return Ok(false) };
    let prepared = compact(&Value::Object(prepared.cloned().unwrap_or_default()));
    let changed = conn.execute(
        "UPDATE telegram_document_registry SET prepared_state='PREPARED',prepared_at=COALESCE(prepared_at,?), \
         prepared_json=CASE WHEN prepared_state='PREPARED' AND prepared_json<>'{}' THEN prepared_json ELSE ? END, \
         oshash=CASE WHEN ?<>'' THEN ? ELSE oshash END,phash=CASE WHEN ?<>'' THEN ? ELSE phash END,updated_at=? \
         WHERE registry_key=?",
        params![now, prepared, oshash, oshash, phash, phash, now, key.unwrap_or_else(|| "None".into())],
    )?;
    Ok(changed > 0)
}

/// `document_for_location`: the document's row with the location's `location_access_hash`, `file_reference_b64`,
/// `thumbnail_message_id` and `location_state`.
pub fn document_for_location(conn: &Connection, channel: &str, message: i64) -> R<Option<Map<String, Value>>> {
    Ok(conn
        .query_row(
            "SELECT r.*,l.access_hash AS location_access_hash,l.file_reference_b64,l.thumbnail_message_id,l.location_state \
             FROM telegram_document_locations l JOIN telegram_document_registry r ON r.registry_key=l.registry_key \
             WHERE l.channel_id=? AND l.message_id=? LIMIT 1",
            params![channel, message],
            row_map,
        )
        .optional()?)
}

/// `record_channel_scan`: a channel's scan ended (`status`, empty meaning COMPLETE, and what it found). The high-water mark only rises.
pub fn record_channel_scan(conn: &Connection, now: &str, channel: &str, high_water_mark: i64, status: &str, detail: Option<&Map<String, Value>>) -> R<()> {
    let status = if status.is_empty() { "COMPLETE" } else { status };
    conn.execute(
        "INSERT INTO telegram_channel_registry_state(channel_id,high_water_mark,last_scan_at,last_scan_status,last_scan_detail,updated_at) \
         VALUES(?,?,?,?,?,?) ON CONFLICT(channel_id) DO UPDATE SET \
         high_water_mark=MAX(telegram_channel_registry_state.high_water_mark,excluded.high_water_mark), \
         last_scan_at=excluded.last_scan_at,last_scan_status=excluded.last_scan_status, \
         last_scan_detail=excluded.last_scan_detail,updated_at=excluded.updated_at",
        params![channel, high_water_mark.max(0), now, status, compact(&Value::Object(detail.cloned().unwrap_or_default())), now],
    )?;
    Ok(())
}

/// One channel's last scan, as the diagnostics show it.
#[derive(Clone, Debug, PartialEq)]
pub struct ScanDiagnostic {
    pub channel_id: String,
    pub last_scan_at: String,
    pub status: String,
    pub high_water_mark: i64,
    pub messages_scanned: i64,
    pub new_videos_found: i64,
    pub floodwaits: i64,
    pub full_history: bool,
}

impl ScanDiagnostic {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "channel_id": self.channel_id, "last_scan_at": self.last_scan_at, "status": self.status,
            "high_water_mark": self.high_water_mark, "messages_scanned": self.messages_scanned,
            "new_videos_found": self.new_videos_found, "floodwaits": self.floodwaits, "full_history": self.full_history,
        })
    }
}

/// A row of `telegram_channel_registry_state` as the diagnostics read it.
type ScanRow = (Sql, Option<String>, Option<String>, Option<i64>, Option<String>);

/// `recent_channel_scan_diagnostics`: the last scans, newest first, `limit` held to 1..=50.
pub fn recent_channel_scan_diagnostics(conn: &Connection, limit: i64) -> R<Vec<ScanDiagnostic>> {
    let mut stmt = conn.prepare(
        "SELECT channel_id,last_scan_at,last_scan_status,high_water_mark,last_scan_detail \
         FROM telegram_channel_registry_state WHERE last_scan_at<>'' ORDER BY last_scan_at DESC LIMIT ?",
    )?;
    let rows: Vec<ScanRow> = stmt.query_map([limit.clamp(1, 50)], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    for (channel, at, status, high, detail) in rows {
        let detail = match serde_json::from_str::<Value>(detail.as_deref().filter(|d| !d.is_empty()).unwrap_or("{}")) {
            Ok(Value::Object(map)) => map,
            _ => Map::new(),
        };
        out.push(ScanDiagnostic {
            channel_id: match channel {
                Sql::Text(t) => t,
                Sql::Integer(i) => i.to_string(),
                Sql::Null => "None".into(),
                other => format!("{other:?}"),
            },
            last_scan_at: at.unwrap_or_default(),
            status: status.filter(|s| !s.is_empty()).unwrap_or_else(|| "UNKNOWN".into()),
            high_water_mark: high.unwrap_or(0),
            messages_scanned: int(&detail, &["messages"])?,
            new_videos_found: int(&detail, &["new_videos_found"])?,
            floodwaits: int(&detail, &["floodwaits"])?,
            full_history: detail.get("full_history").is_some_and(py_truthy),
        });
    }
    Ok(out)
}

/// `resolve_linked_thumbnail_message_id`: the thumbnail message linked to a video, from the media row, then the registry's location,
/// then the newest of the playback thumbnail cache; 0 when none is linked. Never guessed from neighbouring messages or titles, and
/// never the video itself.
pub fn resolve_linked_thumbnail_message_id(conn: &Connection, channel: &str, video: i64, media_thumbnail: Option<i64>, location: Option<&Map<String, Value>>) -> i64 {
    let from_media = media_thumbnail.unwrap_or(0);
    let from_location = location.and_then(|l| l.get("thumbnail_message_id")).filter(|v| py_truthy(v)).map(|v| py_int(v).unwrap_or(0)).unwrap_or(0);
    for value in [from_media, from_location] {
        if value > 0 && value != video {
            return value;
        }
    }
    let cached = || -> R<i64> {
        if !has_table(conn, "thumbnail_cache")? {
            return Ok(0);
        }
        let row: Option<Option<i64>> = conn
            .query_row(
                "SELECT thumbnail_message_id FROM thumbnail_cache WHERE source_channel=? AND video_message_id=? \
                 AND COALESCE(thumbnail_message_id,0)>0 ORDER BY updated_at DESC LIMIT 1",
                params![channel, video],
                |r| r.get(0),
            )
            .optional()?;
        Ok(row.flatten().unwrap_or(0))
    };
    // an absent or older cache table does not stop a move: the media row and the location were looked at already
    match cached() {
        Ok(value) if value > 0 && value != video => value,
        _ => 0,
    }
}

fn has_table(conn: &Connection, name: &str) -> R<bool> {
    Ok(conn.query_row("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?", [name], |_| Ok(())).optional()?.is_some())
}

const ACTIVE: &str = "UPPER(COALESCE(status,'')) NOT IN ('SOURCE_DELETED','DELETED_BY_ARCHIVE_X')";

/// `thumbnail_message_is_unshared`: whether a thumbnail linked to a video has no other owner, so it may be deleted with the video.
/// Another owner is an active video that is that message or uses it, a playback-cache row of another video (not one deleted), or
/// another registry location that was not deleted. False when it cannot be told (fails closed).
///
/// Python compared `CAST(source_channel AS TEXT)`, which reads the whole media table at every move; the channel columns hold text
/// (TEXT affinity turns a number written there into text), so comparing them as they are is the same test, through the channel index.
pub fn thumbnail_message_is_unshared(conn: &Connection, channel: &str, video: i64, thumbnail: i64) -> bool {
    if channel.is_empty() || video <= 0 || thumbnail <= 0 || thumbnail == video {
        return false;
    }
    let check = || -> R<bool> {
        let exists = |sql: &str, args: &[&dyn rusqlite::ToSql]| -> R<bool> { Ok(conn.query_row(sql, args, |_| Ok(())).optional()?.is_some()) };
        if !has_table(conn, "media")? {
            return Ok(false);
        }
        let owns = format!("SELECT 1 FROM media WHERE source_channel=? AND CAST(source_message_id AS INTEGER)=? AND {ACTIVE} LIMIT 1");
        let uses = format!(
            "SELECT 1 FROM media WHERE source_channel=? AND CAST(thumbnail_message_id AS INTEGER)=? \
             AND CAST(source_message_id AS INTEGER)<>? AND {ACTIVE} LIMIT 1"
        );
        if exists(&owns, &[&channel, &thumbnail])? || exists(&uses, &[&channel, &thumbnail, &video])? {
            return Ok(false);
        }
        if has_table(conn, "thumbnail_cache")? {
            let cached = format!(
                "SELECT 1 FROM thumbnail_cache AS tc \
                 LEFT JOIN media AS m ON CAST(m.source_channel AS TEXT)=CAST(tc.source_channel AS TEXT) \
                 AND CAST(m.source_message_id AS INTEGER)=CAST(tc.video_message_id AS INTEGER) \
                 WHERE CAST(tc.source_channel AS TEXT)=? AND CAST(tc.thumbnail_message_id AS INTEGER)=? \
                 AND CAST(tc.video_message_id AS INTEGER)<>? AND (m.id IS NULL OR {}) LIMIT 1",
                ACTIVE.replace("status", "m.status")
            );
            if exists(&cached, &[&channel, &thumbnail, &video])? {
                return Ok(false);
            }
        }
        if has_table(conn, "telegram_document_locations")? {
            let located = "SELECT 1 FROM telegram_document_locations WHERE channel_id=? \
                 AND CAST(thumbnail_message_id AS INTEGER)=? AND CAST(message_id AS INTEGER)<>? \
                 AND UPPER(COALESCE(location_state,'')) NOT IN ('DELETED_BY_ARCHIVE_X','DELETED_BY_CHANNEL_MAINTENANCE') LIMIT 1";
            if exists(located, &[&channel, &thumbnail, &video])? {
                return Ok(false);
            }
        }
        Ok(true)
    };
    check().unwrap_or(false)
}

/// `rekey_location`: a message moved to `new_channel`/`new_message` with its document (so its preparation stays). The new
/// location takes the old one's values, then the destination message's (`file_reference_b64`, `date`, `caption`) where it has
/// them, and `thumbnail` when given; the old location is marked MOVED_BY_ARCHIVE_X. Nothing when the old location is not known.
pub fn rekey_location(conn: &Connection, now: &str, old: (&str, i64), new: (&str, i64), thumbnail: Option<i64>, destination: Option<&Map<String, Value>>) -> R<()> {
    let row = conn.query_row("SELECT * FROM telegram_document_locations WHERE channel_id=? AND message_id=?", params![old.0, old.1], row_map).optional()?;
    let Some(rec) = row else { return Ok(()) };
    let empty = Map::new();
    let dest = destination.unwrap_or(&empty);
    let either = |dest_key: &str, rec_key: &str| -> String {
        dest.get(dest_key).filter(|v| py_truthy(v)).or_else(|| rec.get(rec_key).filter(|v| py_truthy(v))).map(py_str).unwrap_or_default()
    };
    let thumb = match thumbnail.filter(|t| *t != 0) {
        Some(t) => t,
        None => rec.get("thumbnail_message_id").filter(|v| py_truthy(v)).map(py_int).transpose()?.unwrap_or(0),
    };
    let as_sql = |v: Option<&Value>| -> Sql {
        match v {
            Some(Value::String(s)) => Sql::Text(s.clone()),
            Some(Value::Number(n)) if n.is_i64() => Sql::Integer(n.as_i64().unwrap_or(0)),
            Some(Value::Number(n)) => Sql::Real(n.as_f64().unwrap_or(0.0)),
            _ => Sql::Null,
        }
    };
    conn.execute(
        "INSERT INTO telegram_document_locations(channel_id,message_id,registry_key,access_hash,file_reference_b64,thumbnail_message_id,message_date,caption,location_state,last_seen_at) \
         VALUES(?,?,?,?,?,?,?,?, 'PRESENT',?) ON CONFLICT(channel_id,message_id) DO UPDATE SET \
         registry_key=excluded.registry_key,access_hash=excluded.access_hash,file_reference_b64=excluded.file_reference_b64, \
         thumbnail_message_id=COALESCE(excluded.thumbnail_message_id,telegram_document_locations.thumbnail_message_id), \
         message_date=excluded.message_date,caption=excluded.caption,location_state='PRESENT',last_seen_at=excluded.last_seen_at",
        params![
            new.0,
            new.1,
            as_sql(rec.get("registry_key")),
            as_sql(rec.get("access_hash")),
            either("file_reference_b64", "file_reference_b64"),
            (thumb != 0).then_some(thumb),
            either("date", "message_date"),
            either("caption", "caption"),
            now
        ],
    )?;
    conn.execute(
        "UPDATE telegram_document_locations SET location_state='MOVED_BY_ARCHIVE_X',last_seen_at=? WHERE channel_id=? AND message_id=?",
        params![now, old.0, old.1],
    )?;
    Ok(())
}

/// `advance_channel_high_water`: a message registered straight away (a verified move or upload) without a scan. The high-water mark
/// only rises; the last scan's time stays. The quick scan's checkpoint (`inventory_highwater_v1_<channel>`) rises with it, so a later
/// scan does not prepare the message again. Answers the mark.
pub fn advance_channel_high_water(conn: &Connection, stores: &Stores, now: &str, channel: &str, message: i64, status: &str) -> R<i64> {
    let message = message.max(0);
    let row: Option<(Option<i64>, Option<String>)> = conn
        .query_row("SELECT high_water_mark,last_scan_at FROM telegram_channel_registry_state WHERE channel_id=?", [channel], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let high = match &row {
        Some((mark, _)) => message.max(mark.unwrap_or(0)),
        None => message,
    };
    let detail = compact(&serde_json::json!({"source": "direct_message_registration", "message_id": message}));
    conn.execute(
        "INSERT INTO telegram_channel_registry_state(channel_id,high_water_mark,last_scan_at,last_scan_status,last_scan_detail,updated_at) \
         VALUES(?,?,?,?,?,?) ON CONFLICT(channel_id) DO UPDATE SET \
         high_water_mark=MAX(telegram_channel_registry_state.high_water_mark,excluded.high_water_mark), \
         last_scan_status=excluded.last_scan_status,last_scan_detail=excluded.last_scan_detail,updated_at=excluded.updated_at",
        params![channel, high, row.as_ref().map(|(_, at)| at.clone().unwrap_or_default()), status, detail, now],
    )?;
    // a channel id or a saved checkpoint that is not a number leaves the checkpoint alone, as Python's ValueError did
    let Ok(peer) = py_int_str(channel) else { return Ok(high) };
    let key = format!("inventory_highwater_v1_{peer}");
    let prior = settings::get(conn, stores, &key, Value::Null)?;
    let prior = if py_truthy(&prior) {
        match py_int(&prior) {
            Ok(v) => v.max(0),
            Err(_) => return Ok(high),
        }
    } else {
        0
    };
    if high > prior {
        settings::set(conn, stores, &key, &Value::from(high))?;
    }
    Ok(high)
}

/// A moved source still to be deleted from its channel (a row of `telegram_move_cleanup`).
#[derive(Clone, Debug, PartialEq)]
pub struct MoveCleanup {
    pub source_channel: String,
    pub source_message_id: i64,
    /// The document's Telegram id, or `photo:<id>` for a photo; empty when none was saved.
    pub document_id: String,
    pub retry_count: i64,
}

/// The pending cleanups due now (SQLite's clock), oldest first, `limit` held to 1..=100.
pub fn due_move_cleanups(conn: &Connection, limit: i64) -> R<Vec<MoveCleanup>> {
    let mut stmt = conn.prepare(
        "SELECT source_channel,source_message_id,document_id,retry_count FROM telegram_move_cleanup WHERE status='PENDING' \
         AND (next_attempt_at IS NULL OR next_attempt_at<=datetime('now')) ORDER BY created_at LIMIT ?",
    )?;
    let rows = stmt.query_map([limit.clamp(1, 100)], |r| {
        Ok(MoveCleanup {
            source_channel: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
            source_message_id: r.get::<_, Option<i64>>(1)?.unwrap_or(0),
            document_id: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            retry_count: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The cleanup is left to a person: `error` says why.
pub fn cleanup_needs_review(conn: &Connection, now: &str, row: &MoveCleanup, error: &str) -> R<()> {
    conn.execute(
        "UPDATE telegram_move_cleanup SET status='NEEDS_REVIEW',last_error=?,updated_at=? WHERE source_channel=? AND source_message_id=?",
        params![error, now, row.source_channel, row.source_message_id],
    )?;
    Ok(())
}

/// The source is gone from its channel: the cleanup is done and the old location is marked moved.
pub fn cleanup_done(conn: &Connection, now: &str, row: &MoveCleanup) -> R<()> {
    conn.execute(
        "UPDATE telegram_move_cleanup SET status='DONE',last_error='',updated_at=? WHERE source_channel=? AND source_message_id=?",
        params![now, row.source_channel, row.source_message_id],
    )?;
    conn.execute(
        "UPDATE telegram_document_locations SET location_state='MOVED_BY_ARCHIVE_X',last_seen_at=? WHERE channel_id=? AND message_id=?",
        params![now, row.source_channel, row.source_message_id],
    )?;
    Ok(())
}

/// The cleanup failed this time: tried again 2^tries minutes on (at most 2^8; SQLite's clock), with the error (cut to 500 characters).
/// Answers the delay in minutes.
pub fn cleanup_deferred(conn: &Connection, now: &str, row: &MoveCleanup, error: &str) -> R<i64> {
    let tries = row.retry_count + 1;
    let delay = 2_i64.pow(tries.clamp(0, 8) as u32).clamp(1, 360);
    let error: String = error.chars().take(500).collect();
    conn.execute(
        "UPDATE telegram_move_cleanup SET retry_count=?,last_error=?,next_attempt_at=datetime('now',?),updated_at=? WHERE source_channel=? AND source_message_id=?",
        params![tries, error, format!("+{delay} minutes"), now, row.source_channel, row.source_message_id],
    )?;
    Ok(delay)
}
