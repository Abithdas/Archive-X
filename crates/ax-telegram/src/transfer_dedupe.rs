//! The transfer's destination duplicate index, from what Archive X saved (`media_manager/mm_vertical_mover.py`:
//! `_transfer_saved_oshashes`, `_transfer_duplicate_index_from_record`, `_transfer_saved_destination_index`,
//! `transfer_destination_duplicate_ids`).
//!
//! A destination already holds a video when its Telegram document id, its OpenSubtitles hash or its metadata signature (plain name,
//! size, width, height, length) is known there. When the destination's inventory is complete, the index comes from the registry and the
//! catalogue alone; otherwise the destination is read from Telegram, and the saved hashes are added to what it shows.

use std::collections::{BTreeMap, HashSet};

use ax_config::pyfmt::{py_float_str, py_repr_str, py_strip, py_truthy, py_type_name};
use ax_db::rusqlite::types::ValueRef;
use ax_db::rusqlite::{Connection, Row};
use serde_json::{json, Map, Value};

use crate::duplicate_scan::canonical_key;
use crate::router_delivery::py_str;
use crate::router_native::int_value;
use crate::thumbnail_capture::PyError;

/// One key of the index: its kind (`oshash`, `document_id`, `signature`) and its value.
pub type DupKey = (&'static str, Value);

/// Destination message ids by key, in the order the keys were first seen.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DupIndex(Map<String, Value>);

fn key_text(key: &DupKey) -> String {
    json!([key.0, key.1]).to_string()
}

impl DupIndex {
    /// `index.setdefault(key, []).append(message_id)`
    pub fn add(&mut self, key: &DupKey, message_id: i64) {
        if let Value::Array(ids) = self.0.entry(key_text(key)).or_insert_with(|| json!([])) {
            ids.push(json!(message_id));
        }
    }

    /// `index.get(key, [])`
    pub fn get(&self, key: &DupKey) -> &[Value] {
        self.0.get(&key_text(key)).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
    }

    /// `len(index)`
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The index `entries` gives back (`[kind, value]` keys and their ids, kept as they are), in order.
    pub fn from_entries(entries: impl IntoIterator<Item = (Value, Value)>) -> Self {
        Self(entries.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    /// The keys (as `[kind, value]`) and their ids, in order.
    pub fn entries(&self) -> Vec<(Value, Value)> {
        self.0.iter().map(|(k, v)| (serde_json::from_str(k).unwrap_or(Value::Null), v.clone())).collect()
    }
}

/// A database value as Python's `sqlite3` gives it.
fn cell(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) | ValueRef::Blob(t) => json!(String::from_utf8_lossy(t)),
    }
}

fn col(row: &Row<'_>, i: usize) -> Result<Value, ax_db::rusqlite::Error> {
    Ok(cell(row.get_ref(i)?))
}

/// `str(value or "").strip().lower()`
fn lower_text(v: Option<&Value>) -> String {
    match v {
        Some(v) if py_truthy(v) => py_strip(&py_str(v)).to_lowercase(),
        _ => String::new(),
    }
}

/// A 16-digit lower-case hex hash, else "".
fn clean_hash(text: &str) -> String {
    if text.chars().count() == 16 && text.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
        text.to_string()
    } else {
        String::new()
    }
}

/// `first_filled(*values)`
fn first_filled(values: &[Option<&Value>]) -> String {
    values.iter().map(|v| lower_text(*v)).find(|t| !t.is_empty()).unwrap_or_default()
}

/// Why a read failed: a database error or a Python one.
enum Failure {
    Db(ax_db::rusqlite::Error),
    Py(PyError),
}

impl From<ax_db::rusqlite::Error> for Failure {
    fn from(e: ax_db::rusqlite::Error) -> Self {
        Failure::Db(e)
    }
}

impl From<PyError> for Failure {
    fn from(e: PyError) -> Self {
        Failure::Py(e)
    }
}

/// The class and text Python's `sqlite3` gives a database error.
fn db_error(e: &ax_db::rusqlite::Error) -> PyError {
    let text = match e {
        ax_db::rusqlite::Error::SqliteFailure(_, Some(m)) => m.clone(),
        other => other.to_string(),
    };
    ("OperationalError".into(), text)
}

impl Failure {
    fn py(&self) -> PyError {
        match self {
            Failure::Db(e) => db_error(e),
            Failure::Py(e) => e.clone(),
        }
    }
}

/// `_transfer_saved_oshashes(db, channel_id)`: the saved hash of each of the channel's messages, the registry's first, then the
/// catalogue's. A read that fails part way keeps what it had and gives the line Python logs (as a warning).
pub fn saved_oshashes(conn: Option<&Connection>, channel_id: &str) -> (BTreeMap<i64, String>, Option<String>) {
    let mut result = BTreeMap::new();
    let Some(conn) = conn else { return (result, None) };
    let run = |result: &mut BTreeMap<i64, String>| -> Result<(), Failure> {
        let mut media_by_message: Vec<(i64, String)> = vec![];
        let mut seen = HashSet::new();
        let mut stmt = conn.prepare("SELECT source_message_id AS message_id, uploaded_oshash, oshash FROM media WHERE source_channel=?")?;
        let mut rows = stmt.query([channel_id])?;
        while let Some(row) = rows.next()? {
            let Ok(mid) = int_value(&col(row, 0)?) else { continue };
            if seen.insert(mid) {
                media_by_message.push((mid, first_filled(&[Some(&col(row, 1)?), Some(&col(row, 2)?)])));
            }
        }
        let by_message: BTreeMap<i64, Value> = media_by_message.iter().map(|(k, v)| (*k, json!(v))).collect();
        let mut stmt = conn.prepare(
            "SELECT l.message_id AS message_id, r.oshash AS oshash FROM telegram_document_locations l \
             LEFT JOIN telegram_document_registry r ON r.registry_key=l.registry_key \
             WHERE l.channel_id=? AND l.location_state='PRESENT'",
        )?;
        let mut rows = stmt.query([channel_id])?;
        while let Some(row) = rows.next()? {
            let mid = int_value(&col(row, 0)?)?;
            let fingerprint = clean_hash(&first_filled(&[Some(&col(row, 1)?), by_message.get(&mid)]));
            if !fingerprint.is_empty() {
                result.insert(mid, fingerprint);
            }
        }
        for (mid, value) in &media_by_message {
            let fingerprint = clean_hash(value);
            if !fingerprint.is_empty() {
                result.entry(*mid).or_insert(fingerprint);
            }
        }
        Ok(())
    };
    match run(&mut result) {
        Ok(()) => (result, None),
        Err(e) => {
            let (class, text) = e.py();
            (result, Some(format!("Transfer duplicate OSHASH lookup failed for channel {channel_id}: {class}: {text}")))
        }
    }
}

/// `float(value)`, failing as Python's does.
/// `float(value)`, failing as Python does.
pub fn float_value(v: &Value) -> Result<f64, PyError> {
    match v {
        Value::Number(n) => Ok(n.as_f64().unwrap_or(0.0)),
        Value::Bool(b) => Ok(f64::from(u8::from(*b))),
        Value::String(s) => py_float_str(s).map_err(|_| ("ValueError".into(), format!("could not convert string to float: {}", py_repr_str(s)))),
        other => Err(("TypeError".into(), format!("float() argument must be a string or a real number, not '{}'", py_type_name(other)))),
    }
}

/// `round(x, 2)`: the nearest double to `x` rounded half to even at its exact value, as Python's `round` does.
pub fn round2(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{x:.2}").parse().unwrap_or(x)
}

/// `row.get(a) or row.get(b) or 0`
fn first_truthy<'a>(row: &'a Map<String, Value>, a: &str, b: &str) -> Option<&'a Value> {
    [row.get(a), row.get(b)].into_iter().flatten().find(|v| py_truthy(v))
}

/// `_transfer_duplicate_index_from_record(row)`: a saved registry row's keys (hash, document id, then signature), without Telegram.
pub fn duplicate_index_from_record(row: &Map<String, Value>) -> Result<Vec<DupKey>, PyError> {
    let text = |k: &str| row.get(k).filter(|v| py_truthy(v)).map(py_str).unwrap_or_default();
    let mut keys = vec![];
    let registry_key = text("registry_key");
    let mut document_id = py_strip(&text("document_id")).to_string();
    if document_id.is_empty() {
        if let Some(rest) = registry_key.strip_prefix("doc:") {
            document_id = rest.to_string();
        }
    }
    if !document_id.is_empty() && document_id != "0" {
        keys.push(("document_id", json!(document_id)));
    }
    let fingerprint = py_strip(&text("oshash")).to_lowercase();
    if !clean_hash(&fingerprint).is_empty() {
        keys.insert(0, ("oshash", json!(fingerprint)));
    }
    let filename = first_truthy(row, "filename", "media_filename").map(|v| py_strip(&py_str(v)).to_string()).unwrap_or_default();
    let int_of = |a: &str, b: &str| first_truthy(row, a, b).map(int_value).transpose().map(Option::unwrap_or_default);
    let size = int_of("size_bytes", "media_size")?;
    let width = int_of("width", "media_width")?;
    let height = int_of("height", "media_height")?;
    let duration = round2(first_truthy(row, "duration", "media_duration").map(float_value).transpose()?.unwrap_or(0.0));
    keys.push(("signature", json!([canonical_key(&filename), size, width, height, duration])));
    Ok(keys)
}

/// Python's query, with plain comparisons where it casts the columns it joins on: the casts kept SQLite from using `media`'s channel
/// and message index, so every location read the whole table (the same slowness Python's own `_transfer_saved_oshashes` describes and
/// avoids). The columns hold what their affinity makes of them (a channel as text, a message id as a number), so the rows are the same;
/// only a message id saved as text that is no number differs, and its row is left out either way (an id of 0). The catalogue's rows
/// come in the order Python's whole-table read gave them, by row id, so a key's ids keep their order.
const SAVED_INDEX_SQL: &str = "SELECT l.message_id AS message_id,l.registry_key,r.document_id,\
COALESCE(NULLIF(LOWER(TRIM(r.oshash)),''),NULLIF(LOWER(TRIM(m.uploaded_oshash)),''),\
NULLIF(LOWER(TRIM(m.oshash)),''),'') AS oshash,\
COALESCE(NULLIF(r.filename,''),m.filename,'') AS filename,\
COALESCE(NULLIF(r.size_bytes,0),m.size,0) AS size_bytes,\
COALESCE(NULLIF(r.duration,0),m.duration,0) AS duration,\
COALESCE(NULLIF(r.width,0),m.width,0) AS width,\
COALESCE(NULLIF(r.height,0),m.height,0) AS height \
FROM telegram_document_locations l \
LEFT JOIN telegram_document_registry r ON r.registry_key=l.registry_key \
LEFT JOIN media m ON m.source_channel=l.channel_id \
AND m.source_message_id=l.message_id \
WHERE l.channel_id=? AND l.location_state='PRESENT' \
UNION ALL \
SELECT * FROM (SELECT CAST(m.source_message_id AS INTEGER) AS message_id,'' AS registry_key,'' AS document_id,\
COALESCE(NULLIF(LOWER(TRIM(m.uploaded_oshash)),''),NULLIF(LOWER(TRIM(m.oshash)),''),'') AS oshash,\
COALESCE(m.filename,''),COALESCE(m.size,0),COALESCE(m.duration,0),COALESCE(m.width,0),COALESCE(m.height,0) \
FROM media m WHERE m.source_channel=? \
AND NOT EXISTS(SELECT 1 FROM telegram_document_locations l WHERE l.channel_id=? \
AND l.message_id=m.source_message_id) \
AND COALESCE(m.status,'')<>'SOURCE_DELETED' ORDER BY m.id)";

/// The column names Python's `dict(row)` gives the saved index's rows (the first `SELECT`'s).
const SAVED_INDEX_COLUMNS: [&str; 9] = ["message_id", "registry_key", "document_id", "oshash", "filename", "size_bytes", "duration", "width", "height"];

/// `_transfer_saved_destination_index(db, channel_id)`: the index from the registry and the catalogue, with the number of rows read,
/// when the channel's last inventory completed; `None` otherwise. A read that fails gives `None` and the line Python logs.
pub fn saved_destination_index(conn: Option<&Connection>, channel_id: &str) -> (Option<(DupIndex, usize)>, Option<String>) {
    let Some(conn) = conn else { return (None, None) };
    let run = || -> Result<Option<(DupIndex, usize)>, Failure> {
        let mut stmt = conn.prepare("SELECT last_scan_status FROM telegram_channel_registry_state WHERE channel_id=? LIMIT 1")?;
        let mut rows = stmt.query([channel_id])?;
        let complete = match rows.next()? {
            Some(row) => {
                let status = col(row, 0)?;
                py_truthy(&status) && py_str(&status).to_uppercase() == "COMPLETE"
            }
            None => false,
        };
        if !complete {
            return Ok(None);
        }
        let mut stmt = conn.prepare(SAVED_INDEX_SQL)?;
        let mut rows = stmt.query([channel_id, channel_id, channel_id])?;
        let mut records = vec![];
        while let Some(row) = rows.next()? {
            let mut record = Map::new();
            for (i, name) in SAVED_INDEX_COLUMNS.iter().enumerate() {
                record.insert(name.to_string(), col(row, i)?);
            }
            records.push(record);
        }
        let mut index = DupIndex::default();
        for record in &records {
            let message_id = match record.get("message_id").filter(|v| py_truthy(v)) {
                Some(v) => int_value(v)?,
                None => 0,
            };
            if message_id <= 0 {
                continue;
            }
            for key in duplicate_index_from_record(record)? {
                index.add(&key, message_id);
            }
        }
        Ok(Some((index, records.len())))
    };
    match run() {
        Ok(found) => (found, None),
        Err(e) => {
            let (class, text) = e.py();
            (None, Some(format!("Transfer destination registry index failed for channel {channel_id}: {class}: {text}")))
        }
    }
}

/// `transfer_destination_duplicate_ids(index, message, oshash)`, from the message's keys: the destination ids any key matches, each
/// once, in order.
pub fn destination_duplicate_ids(index: &DupIndex, keys: &[DupKey]) -> Vec<i64> {
    let mut matches = vec![];
    let mut seen = HashSet::new();
    for key in keys {
        for id in index.get(key) {
            let Ok(value) = int_value(id) else { continue };
            if seen.insert(value) {
                matches.push(value);
            }
        }
    }
    matches
}
