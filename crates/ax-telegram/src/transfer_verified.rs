//! What the transfer job records once a copy checked out (`media_manager/mm_vertical_mover.py`: `_record_verified_transfer_location`,
//! `_sync_verified_transfer_destination_registry`).
//!
//! The verified pair goes to the delivery ledger, which also registers the destination in the Library; then the playback assets are
//! registered (a failure there is only logged) and the caption is synced. The destination message is also put in the document
//! registry, and marked prepared when the Library already publishes it.

use ax_config::pyfmt::py_truthy;
use ax_db::rusqlite::types::ValueRef;
use ax_db::rusqlite::{Connection, OptionalExtension};
use ax_db::telegram_registry::{mark_prepared, register_known_message, RegistryError};
use serde_json::{json, Map, Value};

use crate::mover_scan::PyFault;
use crate::router_delivery::py_str;
use crate::router_native::int_value;
use crate::transfer_dedupe::float_value;

/// What the record reads of the source message.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SourceMessage {
    /// `message.id`
    pub id: Value,
    /// `message.message`, the caption Telegram holds.
    pub text: Value,
    /// `message.file.duration`, `message.file.size`
    pub file_duration: Value,
    pub file_size: Value,
    /// `message.video.w`/`.width` and `.h`/`.height`.
    pub video_w: Value,
    pub video_width: Value,
    pub video_h: Value,
    pub video_height: Value,
    /// `safe_video_name(message)`
    pub safe_name: String,
}

/// `_record_verified_transfer_location`'s other arguments.
#[derive(Clone, Debug, Default)]
pub struct VerifiedPair<'a> {
    /// `canonical_peer_id(source)`, `canonical_peer_id(destination)`
    pub source_channel: &'a str,
    pub destination_channel: &'a str,
    pub destination_video_id: &'a Value,
    pub destination_thumb_id: &'a Value,
    /// Whether a client was given (the caption is synced only with one).
    pub has_client: bool,
    pub action: &'a Value,
    /// `None` keeps the caption Telegram holds.
    pub caption: Option<&'a Value>,
    pub video_meta: Option<&'a Value>,
    pub filename: &'a Value,
    pub file_path: &'a Value,
    /// The destination message's id, when the caller has it.
    pub destination_message: Option<i64>,
}

/// What the record asks of the app.
pub trait VerifiedHost {
    /// `record_verified_delivery(db, **arguments)`: the ledger's record.
    fn record_verified_delivery(&self, arguments: &Map<String, Value>) -> Result<Value, PyFault>;
    /// `register_verified_playback_assets(db, client, destination, ...)`
    fn register_playback_assets(&self, arguments: &Map<String, Value>) -> Result<(), PyFault>;
    /// `sync_verified_delivery_caption(db, client, library_media_id)`
    fn sync_caption(&self, library_media_id: i64) -> Result<(), PyFault>;
    /// `db.log(line, level)`
    fn db_log(&self, line: &str, level: &str);
}

fn fault((class, text): (String, String)) -> PyFault {
    PyFault { class, text, seconds: 0 }
}

fn sql_fault(e: ax_db::rusqlite::Error) -> PyFault {
    let text = match &e {
        ax_db::rusqlite::Error::SqliteFailure(_, Some(m)) => m.clone(),
        other => other.to_string(),
    };
    PyFault { class: "OperationalError".into(), text, seconds: 0 }
}

fn registry_fault(e: RegistryError) -> PyFault {
    match e {
        RegistryError::Invalid(text) => PyFault { class: "ValueError".into(), text, seconds: 0 },
        RegistryError::Sql(e) => sql_fault(e),
        other => PyFault { class: "RuntimeError".into(), text: other.to_string(), seconds: 0 },
    }
}

fn cell(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) | ValueRef::Blob(t) => json!(String::from_utf8_lossy(t)),
    }
}

/// `value or default`
fn or<'a>(v: &'a Value, default: &'a Value) -> &'a Value {
    if py_truthy(v) {
        v
    } else {
        default
    }
}

/// `int(value or 0)`
fn int_or0(v: Option<&Value>) -> Result<i64, PyFault> {
    match v.filter(|v| py_truthy(v)) {
        Some(v) => int_value(v).map_err(fault),
        None => Ok(0),
    }
}

/// `float(value or 0)`
fn float_or0(v: Option<&Value>) -> Result<f64, PyFault> {
    match v.filter(|v| py_truthy(v)) {
        Some(v) => float_value(v).map_err(fault),
        None => Ok(0.0),
    }
}

/// `str(value or "")`
fn text_or_empty(v: Option<&Value>) -> String {
    v.filter(|v| py_truthy(v)).map(py_str).unwrap_or_default()
}

fn record_inner<H: VerifiedHost>(host: &H, conn: &Connection, message: &SourceMessage, pair: &VerifiedPair<'_>) -> Result<(), PyFault> {
    let source_channel = pair.source_channel;
    let source_message_id = int_or0(Some(&message.id))?;
    let row = conn
        .query_row(
            "SELECT identity_key,id FROM media WHERE source_channel=? AND source_message_id=? LIMIT 1",
            ax_db::rusqlite::params![source_channel, source_message_id],
            |r| Ok((cell(r.get_ref(0)?), cell(r.get_ref(1)?))),
        )
        .optional()
        .map_err(sql_fault)?;
    let (identity_key, source_media_id) = match row {
        Some((key, id)) => (text_or_empty(Some(&key)), json!(int_value(&id).map_err(fault)?)),
        None => (String::new(), Value::Null),
    };
    let mut meta: Map<String, Value> = match pair.video_meta.filter(|m| py_truthy(m)) {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    let zero = json!(0);
    meta.entry("duration").or_insert_with(|| or(&message.file_duration, &zero).clone());
    meta.entry("width").or_insert_with(|| or(or(&message.video_w, &message.video_width), &zero).clone());
    meta.entry("height").or_insert_with(|| or(or(&message.video_h, &message.video_height), &zero).clone());
    meta.entry("codec").or_insert_with(|| json!(""));
    let caption = match pair.caption {
        Some(c) => py_str(c),
        None => text_or_empty(Some(&message.text)),
    };
    let codec = text_or_empty(meta.get("video_codec").filter(|v| py_truthy(v)).or(meta.get("codec")));
    let mut arguments = Map::new();
    let mut put = |k: &str, v: Value| {
        arguments.insert(k.to_string(), v);
    };
    put("destination_channel", json!(pair.destination_channel));
    put("destination_video_message_id", json!(int_value(pair.destination_video_id).map_err(fault)?));
    put("destination_thumbnail_message_id", json!(int_or0(Some(pair.destination_thumb_id))?));
    put("source_channel", json!(source_channel));
    put("source_message_id", json!(source_message_id));
    put("source_media_id", source_media_id);
    put("identity_key", json!(identity_key));
    put("filename", json!(if py_truthy(pair.filename) { py_str(pair.filename) } else { message.safe_name.clone() }));
    put("file_path", pair.file_path.clone());
    put("file_size", json!(int_or0(Some(&message.file_size))?));
    put("duration", json!(float_or0(meta.get("duration"))?));
    put("width", json!(int_or0(meta.get("width"))?));
    put("height", json!(int_or0(meta.get("height"))?));
    put("fps", json!(float_or0(meta.get("fps"))?));
    put("bitrate", json!(int_or0(meta.get("bitrate"))?));
    put("codec", json!(codec));
    put("audio_codec", json!(text_or_empty(meta.get("audio_codec"))));
    put("caption", json!(caption));
    put("action", json!(if py_truthy(pair.action) { py_str(pair.action) } else { "TRANSFER".to_string() }));
    let record = host.record_verified_delivery(&arguments)?;
    let library_media_id = int_or0(record.get("library_media_id"))?;
    let assets = (|| {
        let channel = record.get("destination_channel").filter(|v| py_truthy(v)).cloned().unwrap_or_else(|| json!(pair.destination_channel));
        let mut a = Map::new();
        a.insert("destination_channel".into(), channel);
        a.insert("destination_video_id".into(), json!(int_value(pair.destination_video_id).map_err(fault)?));
        a.insert("source_channel".into(), json!(source_channel));
        a.insert("source_message_id".into(), json!(source_message_id));
        a.insert("file_path".into(), pair.file_path.clone());
        a.insert("original_oshash".into(), json!(identity_key));
        a.insert("video_meta".into(), Value::Object(meta.clone()));
        a.insert("destination_message".into(), json!(pair.destination_message));
        host.register_playback_assets(&a)
    })();
    if let Err(e) = assets {
        host.db_log(&format!("Verified Telegram transfer playback-cache registration incomplete: {}: {}", e.class, e.text), "WARN");
    }
    if library_media_id != 0 && pair.has_client {
        host.sync_caption(library_media_id)?;
    }
    Ok(())
}

/// `_record_verified_transfer_location(db, source, message, destination, video_id, thumb_id, ...)`: nothing without a database; a
/// failure is logged as an error and raised.
pub fn record_verified_transfer_location<H: VerifiedHost>(host: &H, conn: Option<&Connection>, message: &SourceMessage, pair: &VerifiedPair<'_>) -> Result<(), PyFault> {
    let Some(conn) = conn else { return Ok(()) };
    record_inner(host, conn, message, pair).inspect_err(|e| {
        host.db_log(&format!("Telegram Transfer Manager: destination delivery ledger/Library update failed: {}: {}", e.class, e.text), "ERROR");
    })
}

/// A destination message as the registry sync reads it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DestinationMessage {
    /// `message.id`
    pub id: Value,
    /// `stream_server.make_record(message)`
    pub record: Option<Value>,
    /// `message.file.name`, `message.file.size`
    pub file_name: Value,
    pub file_size: Value,
}

/// What the registry sync asks of the app.
pub trait RegistrySyncHost {
    /// Whether a client was given.
    fn has_client(&self) -> bool;
    /// `client.get_messages(destination, ids=message_id)` (the first message of a list).
    fn get_message(&self, message_id: i64) -> Result<Option<DestinationMessage>, PyFault>;
    /// `db.log(line, level)`
    fn db_log(&self, line: &str, level: &str);
}

fn sync_inner<H: RegistrySyncHost>(
    host: &H,
    conn: &Connection,
    now: &str,
    channel: &str,
    video_id: &Value,
    thumb_id: &Value,
    given: Option<&DestinationMessage>,
) -> Result<Option<bool>, PyFault> {
    let message_id = int_or0(Some(video_id))?;
    let mut message = match given {
        Some(m) if int_or0(Some(&m.id))? == message_id => Some(m.clone()),
        _ => None,
    };
    if message.is_none() && host.has_client() && message_id > 0 {
        message = host.get_message(message_id)?;
    }
    let Some(message) = message.filter(|_| !channel.is_empty() && message_id > 0) else { return Ok(None) };
    let record = match message.record.filter(py_truthy) {
        Some(Value::Object(r)) => r,
        _ => {
            let mut r = Map::new();
            r.insert("id".into(), json!(message_id));
            r.insert("name".into(), json!(text_or_empty(Some(&message.file_name))));
            r.insert("size".into(), json!(int_or0(Some(&message.file_size))?));
            r
        }
    };
    let media = conn
        .query_row(
            "SELECT id,oshash,video_phash FROM media WHERE source_channel=? AND source_message_id=? LIMIT 1",
            ax_db::rusqlite::params![channel, message_id],
            |r| Ok((cell(r.get_ref(0)?), cell(r.get_ref(1)?), cell(r.get_ref(2)?))),
        )
        .optional()
        .map_err(sql_fault)?;
    let media_id = match &media {
        Some((id, _, _)) => Some(int_value(id).map_err(fault)?),
        None => None,
    };
    let thumbnail = Some(int_or0(Some(thumb_id))?).filter(|t| *t != 0);
    register_known_message(conn, now, channel, message_id, &record, media_id, thumbnail).map_err(registry_fault)?;
    let ready = match media_id.filter(|id| *id != 0) {
        Some(id) => conn.query_row("SELECT 1 FROM archive_x_published_media WHERE id=? LIMIT 1", [id], |_| Ok(())).optional().map_err(sql_fault)?.is_some(),
        None => false,
    };
    if !ready {
        return Ok(Some(false));
    }
    let (_, oshash, phash) = media.unwrap_or_default();
    let mut prepared = Map::new();
    prepared.insert("source".into(), json!("verified_transfer_reused_assets"));
    prepared.insert("media_id".into(), json!(media_id));
    mark_prepared(conn, now, channel, message_id, Some(&prepared), &text_or_empty(Some(&oshash)), &text_or_empty(Some(&phash)))
        .map(Some)
        .map_err(registry_fault)
}

/// `_sync_verified_transfer_destination_registry(db, client, destination, video_id, thumb_id, destination_message=)`:
/// `{"registered", "prepared"}`, with `"error"` (and a logged warning) when it failed. `now` is the registry's clock.
pub fn sync_verified_destination_registry<H: RegistrySyncHost>(
    host: &H,
    conn: Option<&Connection>,
    now: &str,
    channel: &str,
    video_id: &Value,
    thumb_id: &Value,
    destination_message: Option<&DestinationMessage>,
) -> Value {
    let Some(conn) = conn else { return json!({"registered": false, "prepared": false}) };
    match sync_inner(host, conn, now, channel, video_id, thumb_id, destination_message) {
        Ok(Some(prepared)) => json!({"registered": true, "prepared": prepared}),
        Ok(None) => json!({"registered": false, "prepared": false}),
        Err(e) => {
            host.db_log(&format!("Verified transfer destination registry sync deferred for {}: {}: {}", py_str(video_id), e.class, e.text), "WARN");
            json!({"registered": false, "prepared": false, "error": format!("{}: {}", e.class, e.text)})
        }
    }
}
