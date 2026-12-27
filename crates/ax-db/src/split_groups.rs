//! The registry of split uploads (`split_file_groups`, `split_file_parts`): `store_split_group`, `finalize_split_group` and
//! `load_split_group` of Python's `core/split_files.py`.
//!
//! A group is stored before the Library shows it (`PREPARING`) and marked `VERIFIED` only once its rows hold together: volumes
//! numbered from 001 without a gap, none empty or without a Telegram message, the names of the sequence (raw `Movie.mkv.001` or
//! playable `Movie.part01.mkv`), the total of their sizes, volume 001 as the primary message, and a contact sheet, if any, posted
//! after every volume. Reading a verified group checks the same again.
//!
//! The tables are made with the others when the database is opened (Python's `ensure_resource_tables`); here they must exist.
//! Python leaves a half-written group in its open transaction when a volume's row is refused (another group has that message);
//! here the store is one transaction, and nothing is written.

use std::fmt;

use ax_core::split_names::{is_playable_part_name, path_name, playable_part_name};
use rusqlite::types::ValueRef;
use rusqlite::{params, Connection};
use serde_json::{Map, Value};

/// Why a group was not stored, verified or read.
#[derive(Debug)]
pub enum SplitGroupError {
    /// The rows do not hold together (Python's `SplitFileError`).
    Invalid(String),
    /// A status Python's `ValueError` refuses.
    Value(String),
    Sql(rusqlite::Error),
}

impl SplitGroupError {
    pub fn py_class(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "SplitFileError",
            Self::Value(_) => "ValueError",
            Self::Sql(rusqlite::Error::SqliteFailure(e, _)) if e.code == rusqlite::ErrorCode::ConstraintViolation => "IntegrityError",
            Self::Sql(_) => "OperationalError",
        }
    }
}

impl fmt::Display for SplitGroupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(t) | Self::Value(t) => f.write_str(t),
            Self::Sql(rusqlite::Error::SqliteFailure(_, Some(text))) => f.write_str(text),
            Self::Sql(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SplitGroupError {}

impl From<rusqlite::Error> for SplitGroupError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sql(e)
    }
}

type R<T> = Result<T, SplitGroupError>;

fn invalid<T>(text: impl Into<String>) -> R<T> {
    Err(SplitGroupError::Invalid(text.into()))
}

/// A volume as uploaded. Empty names are the group's name and the raw volume's name.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NewPart {
    pub part_index: i64,
    pub message_id: i64,
    pub size_bytes: i64,
    pub logical_filename: String,
    pub telegram_filename: String,
}

/// What is known of the video (Python's `metadata`); an empty MIME type is `application/octet-stream`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GroupFacts {
    pub mime_type: String,
    pub duration: f64,
    pub width: i64,
    pub height: i64,
    pub fps: f64,
    pub bitrate: i64,
    pub codec: String,
    pub audio_codec: String,
    pub caption: String,
}

/// A group to store. `primary_message_id` must be volume 001's message when given; a thumbnail of 0 is none.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NewGroup {
    pub group_id: String,
    pub destination_channel: String,
    pub logical_filename: String,
    pub primary_message_id: Option<i64>,
    pub thumbnail_message_id: Option<i64>,
    pub total_size: i64,
    pub parts: Vec<NewPart>,
    pub facts: GroupFacts,
    pub identity_key: String,
    /// Empty is `PREPARING`.
    pub status: String,
}

const STORE_STATUSES: [&str; 4] = ["PREPARING", "VERIFIED", "FAILED", "INCOMPLETE"];
const FINAL_STATUSES: [&str; 3] = ["VERIFIED", "FAILED", "INCOMPLETE"];

/// `channel.lstrip("-").isdigit()`, for the digits Python's sources are written with.
fn numeric_channel(channel: &str) -> bool {
    let digits = channel.trim_start_matches('-');
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn raw_name(logical: &str, index: i64) -> String {
    format!("{logical}.{index:03}")
}

/// `store_split_group`: the group and all its volumes, replacing what was stored for that id.
pub fn store_split_group(conn: &Connection, group: &NewGroup, now: &str) -> R<()> {
    let group_id = group.group_id.trim();
    let channel = group.destination_channel.trim();
    let logical = path_name(&group.logical_filename).to_string();
    if group_id.is_empty() || channel.is_empty() || !numeric_channel(channel) {
        return invalid("Split group requires an ID and a numeric Telegram channel ID");
    }
    if logical.is_empty() || group.parts.is_empty() {
        return invalid("Split group requires an original filename and all uploaded parts");
    }
    let status = if group.status.is_empty() { "PREPARING".to_string() } else { group.status.to_uppercase() };
    if !STORE_STATUSES.contains(&status.as_str()) {
        return invalid("Invalid split group status");
    }
    let mut parts = group.parts.clone();
    parts.sort_by_key(|p| p.part_index);
    if parts.iter().enumerate().any(|(i, p)| p.part_index != i as i64 + 1) {
        return invalid("Cannot register an incomplete split group; part indices must be continuous from 001");
    }
    if parts.iter().any(|p| p.message_id <= 0 || p.size_bytes <= 0) {
        return invalid("Cannot register split group with missing Telegram IDs or empty parts");
    }
    for p in &parts {
        let raw = raw_name(&logical, p.part_index);
        let playable = playable_part_name(&logical, p.part_index);
        let row_logical = path_name(if p.logical_filename.is_empty() { &logical } else { &p.logical_filename });
        let telegram = path_name(if p.telegram_filename.is_empty() { &raw } else { &p.telegram_filename });
        if row_logical != logical || (telegram != raw && telegram != playable) {
            return invalid(format!("Cannot register split volume part {}: logical filename or Telegram filename does not match the sequence", p.part_index));
        }
    }
    let computed: i64 = parts.iter().map(|p| p.size_bytes).sum();
    let mut total = group.total_size;
    if total != computed {
        // a playable split cuts at keyframes and adds its own container, so its total is its parts'
        if parts.iter().any(|p| is_playable_part_name(path_name(&p.telegram_filename))) {
            total = computed;
        } else {
            return invalid(format!("Split group size mismatch: source {total} bytes, uploaded parts {computed} bytes"));
        }
    }
    if group.primary_message_id.is_some_and(|m| m != parts[0].message_id) {
        return invalid("Split group primary message must be its first volume");
    }
    let last_volume = parts.iter().map(|p| p.message_id).max().expect("parts");
    let thumbnail = group.thumbnail_message_id.unwrap_or(0);
    if status == "VERIFIED" && thumbnail != 0 && thumbnail <= last_volume {
        return invalid("Cannot register a verified split group unless its contact sheet follows every volume");
    }
    let f = &group.facts;
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO split_file_groups(group_id,destination_channel,logical_filename,primary_message_id,thumbnail_message_id,total_size,part_count,mime_type,duration,width,height,fps,bitrate,codec,audio_codec,caption,identity_key,status,created_at,updated_at) \
         VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) \
         ON CONFLICT(group_id) DO UPDATE SET destination_channel=excluded.destination_channel,logical_filename=excluded.logical_filename,primary_message_id=excluded.primary_message_id,thumbnail_message_id=excluded.thumbnail_message_id,total_size=excluded.total_size,part_count=excluded.part_count,mime_type=excluded.mime_type,duration=excluded.duration,width=excluded.width,height=excluded.height,fps=excluded.fps,bitrate=excluded.bitrate,codec=excluded.codec,audio_codec=excluded.audio_codec,caption=excluded.caption,identity_key=excluded.identity_key,status=excluded.status,updated_at=excluded.updated_at",
        params![
            group_id,
            channel,
            logical,
            group.primary_message_id.filter(|m| *m != 0),
            group.thumbnail_message_id.filter(|m| *m != 0),
            total,
            parts.len() as i64,
            if f.mime_type.is_empty() { "application/octet-stream" } else { f.mime_type.as_str() },
            f.duration,
            f.width,
            f.height,
            f.fps,
            f.bitrate,
            f.codec,
            f.audio_codec,
            f.caption,
            group.identity_key,
            status,
            now,
            now
        ],
    )?;
    tx.execute("DELETE FROM split_file_parts WHERE group_id=?", [group_id])?;
    {
        let mut insert = tx.prepare(
            "INSERT INTO split_file_parts(group_id,part_index,destination_channel,message_id,logical_filename,telegram_filename,size_bytes,created_at) VALUES(?,?,?,?,?,?,?,?)",
        )?;
        for p in &parts {
            let raw = raw_name(&logical, p.part_index);
            let telegram = path_name(if p.telegram_filename.is_empty() { &raw } else { &p.telegram_filename });
            insert.execute(params![group_id, p.part_index, channel, p.message_id, logical, telegram, p.size_bytes, now])?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn json_of(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::from(i),
        ValueRef::Real(f) => serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::String(format!("{b:?}")),
    }
}

/// `dict(row)` of every row of a query.
fn rows(conn: &Connection, sql: &str, args: impl rusqlite::Params) -> R<Vec<Map<String, Value>>> {
    let mut stmt = conn.prepare(sql)?;
    let names: Vec<String> = stmt.column_names().map(str::to_string).collect();
    let mut q = stmt.query(args)?;
    let mut out = Vec::new();
    while let Some(r) = q.next()? {
        let mut m = Map::new();
        for (i, n) in names.iter().enumerate() {
            m.insert(n.clone(), json_of(r.get_ref(i)?));
        }
        out.push(m);
    }
    Ok(out)
}

fn field_int(m: &Map<String, Value>, k: &str) -> i64 {
    match m.get(k) {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)).unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn field_text(m: &Map<String, Value>, k: &str) -> String {
    match m.get(k) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// `finalize_split_group`: the group's status set to `status` (verified only when its rows hold together).
pub fn finalize_split_group(conn: &Connection, group_id: &str, status: &str, now: &str) -> R<()> {
    let status = status.to_uppercase();
    if !FINAL_STATUSES.contains(&status.as_str()) {
        return Err(SplitGroupError::Value("Invalid split group status".into()));
    }
    let tx = conn.unchecked_transaction()?;
    let group = rows(&tx, "SELECT * FROM split_file_groups WHERE group_id=?", [group_id])?.into_iter().next();
    let Some(group) = group else { return invalid(format!("Split group {group_id} was not registered")) };
    let parts = rows(
        &tx,
        "SELECT part_index,size_bytes,message_id,logical_filename,telegram_filename,destination_channel FROM split_file_parts WHERE group_id=? ORDER BY part_index",
        [group_id],
    )?;
    if status == "VERIFIED" {
        let count = field_int(&group, "part_count");
        let indices: Vec<i64> = parts.iter().map(|p| field_int(p, "part_index")).collect();
        if indices != (1..=count).collect::<Vec<_>>() {
            return invalid("Cannot verify split group: part sequence is incomplete");
        }
        if parts.iter().map(|p| field_int(p, "size_bytes")).sum::<i64>() != field_int(&group, "total_size") {
            return invalid("Cannot verify split group: logical byte size does not match its parts");
        }
        if parts.iter().any(|p| field_int(p, "size_bytes") <= 0 || field_int(p, "message_id") <= 0) {
            return invalid("Cannot verify split group: a volume is empty or missing its Telegram message ID");
        }
        let logical = field_text(&group, "logical_filename");
        for p in &parts {
            let idx = field_int(p, "part_index");
            let name = field_text(p, "telegram_filename");
            if field_text(p, "logical_filename") != logical
                || (name != raw_name(&logical, idx) && name != playable_part_name(&logical, idx))
                || field_text(p, "destination_channel") != field_text(&group, "destination_channel")
            {
                return invalid("Cannot verify split group: volume names or channel identity are inconsistent");
            }
        }
        if parts.is_empty() || field_int(&parts[0], "message_id") != field_int(&group, "primary_message_id") {
            return invalid("Cannot verify split group: primary message is not volume 001");
        }
        let thumbnail = field_int(&group, "thumbnail_message_id");
        if thumbnail != 0 && thumbnail <= parts.iter().map(|p| field_int(p, "message_id")).max().unwrap_or(0) {
            return invalid("Cannot verify split group before the contact sheet follows every volume");
        }
    }
    tx.execute("UPDATE split_file_groups SET status=?,updated_at=? WHERE group_id=?", params![status, now, group_id])?;
    tx.commit()?;
    Ok(())
}

/// `load_split_group`: the group holding message `message_id` of `channel` (as volume 001 or any volume), with its volumes as
/// `parts`; None when there is none. A verified group that no longer holds together is an error.
pub fn load_split_group(conn: &Connection, channel: &str, message_id: i64) -> R<Option<Map<String, Value>>> {
    let present: i64 = conn.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('split_file_groups','split_file_parts')", [], |r| r.get(0))?;
    if present != 2 {
        return Ok(None);
    }
    let group = rows(
        conn,
        "SELECT sg.* FROM split_file_groups sg WHERE sg.destination_channel=? AND (sg.primary_message_id=? OR EXISTS (\
         SELECT 1 FROM split_file_parts sp WHERE sp.group_id=sg.group_id AND sp.destination_channel=? AND sp.message_id=?)) LIMIT 1",
        params![channel, message_id, channel, message_id],
    )?
    .into_iter()
    .next();
    let Some(mut group) = group else { return Ok(None) };
    let group_id = field_text(&group, "group_id");
    let parts = rows(
        conn,
        "SELECT part_index,message_id,destination_channel,logical_filename,telegram_filename,size_bytes FROM split_file_parts WHERE group_id=? ORDER BY part_index",
        [&group_id],
    )?;
    if field_text(&group, "status").to_uppercase() == "VERIFIED" {
        let count = field_int(&group, "part_count");
        let indices: Vec<i64> = parts.iter().map(|p| field_int(p, "part_index")).collect();
        let total: i64 = parts.iter().map(|p| field_int(p, "size_bytes")).sum();
        if indices != (1..=count).collect::<Vec<_>>() || total != field_int(&group, "total_size") {
            return invalid("Registered split group is incomplete or has inconsistent sizes");
        }
        if parts.is_empty() || field_int(&parts[0], "message_id") != field_int(&group, "primary_message_id") {
            return invalid("Registered split group primary volume is invalid");
        }
        let logical = field_text(&group, "logical_filename");
        for p in &parts {
            let idx = field_int(p, "part_index");
            let name = field_text(p, "telegram_filename");
            let playable = if logical.is_empty() { String::new() } else { playable_part_name(&logical, idx) };
            if field_int(p, "size_bytes") <= 0
                || field_int(p, "message_id") <= 0
                || field_text(p, "logical_filename") != logical
                || (name != raw_name(&logical, idx) && name != playable)
                || field_text(p, "destination_channel") != channel
            {
                return invalid("Registered split group contains an invalid or mismatched volume");
            }
        }
        let thumbnail = field_int(&group, "thumbnail_message_id");
        if thumbnail != 0 && thumbnail <= parts.iter().map(|p| field_int(p, "message_id")).max().unwrap_or(0) {
            return invalid("Registered split group contact sheet does not follow every volume");
        }
    }
    group.insert("parts".into(), Value::Array(parts.into_iter().map(Value::Object).collect()));
    Ok(Some(group))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_channel_is_digits_after_its_minus_signs() {
        assert!(numeric_channel("-1001"));
        assert!(numeric_channel("--5"));
        assert!(!numeric_channel("-"));
        assert!(!numeric_channel("12-3"));
        // Python's isdigit takes other scripts' digits; channel ids are written with ASCII ones
        assert!(!numeric_channel("١٢"));
    }

    #[test]
    fn a_missing_table_is_no_group() {
        let c = Connection::open_in_memory().unwrap();
        assert!(load_split_group(&c, "-1", 1).unwrap().is_none());
    }
}
