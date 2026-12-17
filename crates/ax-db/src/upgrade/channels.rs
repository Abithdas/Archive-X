//! The repairs of rows keyed on a channel's raw positive id (`1234`) instead of the id the library uses (`-1001234`, or `-1234` for a group):
//! `delivery_ledger.repair_legacy_channel_peer_ids` and `telegram_identity_migration.rekey_legacy_channel_rows`, with the preview frame
//! folders they move under the player cache.
//!
//! Python swallows a failure of one folder move and carries on. Here a failure stops the upgrade, every move is undone ([`Files`]) and the
//! caller lets Python open the database.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection};

use super::frames::{self, Files, Quality};
use super::py::{self, rows};
use super::{has_table, now, table_columns, UpgradeError, R};

fn io(what: &str, e: std::io::Error) -> UpgradeError {
    UpgradeError::Data(format!("{what}: {e}"))
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// A channel id with a digit Python's `isdigit` takes and this does not (`"١٢"`) is not handled here.
pub fn check_ascii_digits(id: &str) -> R<()> {
    if id.chars().any(|c| c.is_numeric() && !c.is_ascii_digit()) {
        return Err(UpgradeError::Data(format!("a channel id with non-ASCII digits: {id:?}")));
    }
    Ok(())
}

fn columns(conn: &Connection, table: &str) -> R<Vec<String>> {
    if !has_table(conn, table)? {
        return Ok(Vec::new());
    }
    table_columns(conn, table)
}

fn exists(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> R<bool> {
    let mut stmt = conn.prepare(sql)?;
    Ok(stmt.exists(params)?)
}

/// `str(x or "").upper()` where only the result's membership in a few state names matters: a number or bytes is never one of them.
fn state_name(v: &Value) -> String {
    match v {
        _ if !py::truthy(v) => String::new(),
        Value::Text(s) => s.to_uppercase(),
        _ => "#".into(),
    }
}

/// `int(x or 0)` inside `try: ... except (TypeError, ValueError): 0`.
fn int_or_zero_caught(v: &Value) -> R<i64> {
    match v {
        Value::Blob(_) => Err(UpgradeError::Data("a high-water mark holds binary data".into())),
        Value::Real(f) if !f.is_finite() => Err(UpgradeError::Data("a high-water mark that is not finite".into())),
        Value::Text(s) => match py::int_or_zero(v) {
            Ok(n) => Ok(n),
            // a whole number too large for 64 bits is still one to Python
            Err(_) if s.trim().trim_start_matches(['-', '+']).bytes().all(|b| b.is_ascii_digit() || b == b'_') && !s.trim().is_empty() => {
                Err(UpgradeError::Data(format!("a high-water mark too large: {s:?}")))
            }
            Err(_) => Ok(0),
        },
        _ => py::int_or_zero(v),
    }
}

// -------------------------------------------------------------------------------------------------------------------------------------
// repair_legacy_channel_peer_ids
// -------------------------------------------------------------------------------------------------------------------------------------

/// `_copy_relationships(db, source, target, now)`.
pub(super) fn copy_relationships(conn: &Connection, source: i64, target: i64) -> R<()> {
    if source == 0 || source == target {
        return Ok(());
    }
    for (table, target_cols, select_cols) in [
        ("video_performers", "video_id,performer_id,confidence", "?,performer_id,confidence"),
        ("video_studios", "video_id,studio_id,confidence", "?,studio_id,confidence"),
        ("video_tags", "video_id,tag_id,confidence", "?,tag_id,confidence"),
    ] {
        if has_table(conn, table)? {
            conn.execute(&format!("INSERT OR IGNORE INTO {table}({target_cols}) SELECT {select_cols} FROM {table} WHERE video_id=?"), params![target, source])?;
        }
    }
    if has_table(conn, "local_video_performers")? {
        conn.execute(
            "INSERT OR IGNORE INTO local_video_performers(video_id,performer_id,created_at) SELECT ?,performer_id,created_at FROM local_video_performers WHERE video_id=?",
            params![target, source],
        )?;
    }
    Ok(())
}

/// Move (or, when the channel has its own, drop) the thumbnail and preview rows of one message, and its video asset.
fn move_cache_keys(conn: &Connection, raw: &str, canonical: &str, message_id: i64) -> R<()> {
    for table in ["thumbnail_cache", "timeline_preview_cache"] {
        if !has_table(conn, table)? {
            continue;
        }
        if exists(conn, &format!("SELECT 1 FROM {table} WHERE source_channel=? AND video_message_id=? LIMIT 1"), params![canonical, message_id])? {
            conn.execute(&format!("DELETE FROM {table} WHERE source_channel=? AND video_message_id=?"), params![raw, message_id])?;
        } else {
            conn.execute(&format!("UPDATE {table} SET source_channel=? WHERE source_channel=? AND video_message_id=?"), params![canonical, raw, message_id])?;
        }
    }
    let (old_asset, new_asset) = (format!("{raw}:{message_id}"), format!("{canonical}:{message_id}"));
    if has_table(conn, "asset_registry")? {
        if exists(conn, "SELECT 1 FROM asset_registry WHERE entity_type='telegram_video' AND entity_id=? LIMIT 1", [&new_asset])? {
            conn.execute("DELETE FROM asset_registry WHERE entity_type='telegram_video' AND entity_id=?", [&old_asset])?;
        } else {
            conn.execute(
                "UPDATE asset_registry SET entity_id=?,updated_at=? WHERE entity_type='telegram_video' AND entity_id=?",
                params![new_asset, now(), old_asset],
            )?;
        }
    }
    Ok(())
}

fn ready_words(q: Quality) -> (&'static str, &'static str) {
    if q.ready {
        ("READY", "")
    } else {
        ("PENDING", "Frames need repair after channel-ID migration")
    }
}

fn snapshot_state(conn: &Connection, canonical: &str, message_id: i64, q: Quality) -> R<()> {
    conn.execute(
        "UPDATE resource_state SET snapshot_state=?,updated_at=? WHERE media_id IN (SELECT id FROM media WHERE source_channel=? AND source_message_id=?)",
        params![ready_words(q).0, now(), canonical, message_id],
    )?;
    Ok(())
}

/// What `repair_legacy_channel_peer_ids` returns: the channels mapped, the videos moved and the duplicates marked deleted.
#[derive(Debug, Default, Clone, Copy)]
pub struct PeerCounts {
    pub channels: i64,
    pub media_rows: i64,
    pub duplicates: i64,
}

/// `repair_legacy_channel_peer_ids(db)`, which runs at every opening (and again in the repairs of older data).
pub fn repair_peer_ids(conn: &Connection, player_cache: &Path, files: &mut Files) -> R<PeerCounts> {
    let mut counts = PeerCounts::default();
    // ensure_resource_tables(db) ran already on this connection: a second call only adds state rows for new videos, of which there are none
    if !has_table(conn, "channels")? {
        return Ok(counts);
    }
    let mut mapping: Vec<(String, String)> = Vec::new();
    for row in rows(conn, "SELECT telegram_id FROM channels WHERE COALESCE(telegram_id,'')<>''", [])? {
        let canonical = ax_config::pyfmt::py_strip(&py::text_or_empty(row.get("telegram_id"))?).to_string();
        check_ascii_digits(&canonical)?;
        let (raw, overwrite) = match canonical.strip_prefix("-100").filter(|r| digits(r)) {
            Some(r) => (r.to_string(), true),
            None => match canonical.strip_prefix('-').filter(|r| digits(r)) {
                Some(r) => (r.to_string(), false),
                None => continue,
            },
        };
        match mapping.iter_mut().find(|(r, _)| *r == raw) {
            Some(entry) if overwrite => entry.1 = canonical,
            Some(_) => {}
            None => mapping.push((raw, canonical)),
        }
    }
    counts.channels = mapping.len() as i64;
    for (raw, canonical) in &mapping {
        for row in rows(conn, "SELECT id,source_message_id FROM media WHERE source_channel=? ORDER BY id", [raw])? {
            let message_id = py::int_or_zero(row.get("source_message_id"))?;
            let media_id = py::int_or_zero(row.get("id"))?;
            if media_id == 0 || message_id <= 0 {
                continue;
            }
            let target: Option<i64> = rows(conn, "SELECT id FROM media WHERE source_channel=? AND source_message_id=? LIMIT 1", params![canonical, message_id])?
                .first()
                .map(|r| py::int(r.get("id")))
                .transpose()?;
            match target {
                None => {
                    conn.execute("UPDATE media SET source_channel=?,updated_at=? WHERE id=? AND source_channel=?", params![canonical, now(), media_id, raw])?;
                    counts.media_rows += 1;
                }
                Some(target_id) => {
                    copy_relationships(conn, media_id, target_id)?;
                    conn.execute("UPDATE media SET status='SOURCE_DELETED',updated_at=? WHERE id=?", params![now(), media_id])?;
                    counts.duplicates += 1;
                }
            }
            move_cache_keys(conn, raw, canonical, message_id)?;
            let old_frames = frames::frames_path(player_cache, raw, message_id)?;
            let new_frames = frames::frames_path(player_cache, canonical, message_id)?;
            if old_frames.is_dir() && !new_frames.exists() {
                if let Some(parent) = new_frames.parent() {
                    files.make_dirs(parent).map_err(|e| io("making a preview folder", e))?;
                }
                files.rename(&old_frames, &new_frames).map_err(|e| io("moving a preview folder", e))?;
            }
            if has_table(conn, "timeline_preview_cache")?
                && exists(conn, "SELECT status FROM timeline_preview_cache WHERE source_channel=? AND video_message_id=?", params![canonical, message_id])?
            {
                let q = frames::quality(&new_frames);
                let (status, error) = ready_words(q);
                conn.execute(
                    "UPDATE timeline_preview_cache SET path=?,frames_path=?,frame_count=?,status=?,version=?,error=?,updated_at=? WHERE source_channel=? AND video_message_id=?",
                    params![
                        frames::path_text(&frames::representative_path(player_cache, canonical, message_id)?)?,
                        frames::path_text(&new_frames)?,
                        q.frame_count,
                        status,
                        6,
                        error,
                        now(),
                        canonical,
                        message_id
                    ],
                )?;
                snapshot_state(conn, canonical, message_id, q)?;
            }
        }

        // what an older repair that moved only the videos left under the raw id
        let mut stranded: BTreeSet<i64> = BTreeSet::new();
        for table in ["thumbnail_cache", "timeline_preview_cache"] {
            if has_table(conn, table)? {
                for item in rows(conn, &format!("SELECT DISTINCT video_message_id AS mid FROM {table} WHERE source_channel=?"), [raw])? {
                    if let Ok(mid) = py::int(item.get("mid")) {
                        stranded.insert(mid);
                    }
                }
            }
        }
        if has_table(conn, "asset_registry")? {
            for item in rows(
                conn,
                "SELECT entity_id FROM asset_registry WHERE entity_type='telegram_video' AND entity_id>=? AND entity_id<?",
                params![format!("{raw}:"), format!("{raw};")],
            )? {
                let id = py::text(item.get("entity_id"))?;
                if let Some((_, mid)) = id.split_once(':') {
                    if let Ok(mid) = py::int(&Value::Text(mid.to_string())) {
                        stranded.insert(mid);
                    }
                }
            }
        }
        let legacy_root = player_cache.join("preview_frames").join(raw);
        if legacy_root.is_dir() {
            for entry in std::fs::read_dir(&legacy_root).map_err(|e| io("reading a preview folder", e))? {
                let name = entry.map_err(|e| io("reading a preview folder", e))?.file_name().to_string_lossy().into_owned();
                let matches = if cfg!(windows) { name.to_ascii_lowercase().ends_with("_v6.frames") } else { name.ends_with("_v6.frames") };
                if matches {
                    let head = name.split_once("_v").map_or(name.as_str(), |(h, _)| h);
                    if let Ok(mid) = py::int(&Value::Text(head.to_string())) {
                        stranded.insert(mid);
                    }
                }
            }
        }
        for message_id in stranded.into_iter().filter(|m| *m > 0) {
            move_cache_keys(conn, raw, canonical, message_id)?;
            let old_frames = frames::frames_path(player_cache, raw, message_id)?;
            let new_frames = frames::frames_path(player_cache, canonical, message_id)?;
            if old_frames.is_dir() && (!new_frames.is_dir() || !frames::quality(&new_frames).ready) {
                let name = new_frames.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let backup = new_frames.with_file_name(format!("{name}.legacy-backup"));
                if let Some(parent) = new_frames.parent() {
                    files.make_dirs(parent).map_err(|e| io("making a preview folder", e))?;
                }
                files.remove_dir(&backup).map_err(|e| io("setting an old preview backup aside", e))?;
                if new_frames.exists() {
                    files.rename(&new_frames, &backup).map_err(|e| io("keeping a preview folder aside", e))?;
                }
                files.rename(&old_frames, &new_frames).map_err(|e| io("moving a preview folder", e))?;
                files.remove_dir(&backup).map_err(|e| io("setting a preview backup aside", e))?;
            }
            let q = frames::quality(&new_frames);
            let have = columns(conn, "timeline_preview_cache")?;
            if !have.is_empty() && exists(conn, "SELECT 1 FROM timeline_preview_cache WHERE source_channel=? AND video_message_id=? LIMIT 1", params![canonical, message_id])? {
                let (status, error) = ready_words(q);
                let updates: [(&str, Value); 7] = [
                    ("path", Value::Text(frames::path_text(&frames::representative_path(player_cache, canonical, message_id)?)?)),
                    ("frames_path", Value::Text(frames::path_text(&new_frames)?)),
                    ("frame_count", Value::Integer(q.frame_count)),
                    ("status", Value::Text(status.into())),
                    ("version", Value::Integer(6)),
                    ("error", Value::Text(error.into())),
                    ("updated_at", Value::Text(now())),
                ];
                let (mut assignments, mut values) = (Vec::new(), Vec::new());
                for (col, value) in updates {
                    if have.iter().any(|h| h == col) {
                        assignments.push(format!("{col}=?"));
                        values.push(value);
                    }
                }
                if !assignments.is_empty() {
                    values.push(Value::Text(canonical.clone()));
                    values.push(Value::Integer(message_id));
                    conn.execute(
                        &format!("UPDATE timeline_preview_cache SET {} WHERE source_channel=? AND video_message_id=?", assignments.join(",")),
                        params_from_iter(values),
                    )?;
                }
            }
            snapshot_state(conn, canonical, message_id, q)?;
        }

        // the delivery history keeps its rows, under the channel's id
        for (table, channel_col, message_col) in [
            ("archive_x_deliveries", "destination_channel", "destination_video_message_id"),
            ("transfer_locations", "destination_channel", "destination_message_id"),
            ("automation_delivery_fingerprints", "destination_channel", "destination_video_id"),
            ("automation_items", "destination_channel", "destination_video_id"),
        ] {
            let cols = columns(conn, table)?;
            if !cols.iter().any(|c| c == channel_col) {
                continue;
            }
            if cols.iter().any(|c| c == message_col) && matches!(table, "archive_x_deliveries" | "automation_delivery_fingerprints") {
                for item in rows(conn, &format!("SELECT rowid AS rid,{message_col} AS mid FROM {table} WHERE {channel_col}=?"), [raw])? {
                    let mid = py::int_or_zero(item.get("mid"))?;
                    let rid = py::int(item.get("rid"))?;
                    if exists(conn, &format!("SELECT rowid FROM {table} WHERE {channel_col}=? AND {message_col}=? LIMIT 1"), params![canonical, mid])? {
                        conn.execute(&format!("DELETE FROM {table} WHERE rowid=?"), [rid])?;
                    } else {
                        conn.execute(&format!("UPDATE {table} SET {channel_col}=? WHERE rowid=?"), params![canonical, rid])?;
                    }
                }
            } else {
                conn.execute(&format!("UPDATE {table} SET {channel_col}=? WHERE {channel_col}=?"), params![canonical, raw])?;
            }
        }
    }
    Ok(counts)
}

// -------------------------------------------------------------------------------------------------------------------------------------
// rekey_legacy_channel_rows
// -------------------------------------------------------------------------------------------------------------------------------------

/// The counters `rekey_legacy_channel_rows` returns; the opening logs a line when any but `cache_files_shadowed` moved.
#[derive(Default)]
pub struct Stats(BTreeMap<String, i64>);

impl Stats {
    pub fn add(&mut self, key: &str, n: i64) {
        *self.0.entry(key.to_string()).or_insert(0) += n;
    }

    pub fn get(&self, key: &str) -> i64 {
        self.0.get(key).copied().unwrap_or(0)
    }

    pub fn changed(&self) -> bool {
        self.0.iter().any(|(k, v)| k != "cache_files_shadowed" && *v != 0)
    }
}

/// `value is None or value == "" or (isinstance(value, (int, float)) and value == 0)`.
fn empty_cell(v: &Value) -> bool {
    matches!(v, Value::Null | Value::Integer(0)) || matches!(v, Value::Text(s) if s.is_empty()) || matches!(v, Value::Real(f) if *f == 0.0)
}

/// `value not in (None, "") and value != 0`.
fn filled_cell(v: &Value) -> bool {
    !(matches!(v, Value::Null | Value::Integer(0)) || matches!(v, Value::Text(s) if s.is_empty()) || matches!(v, Value::Real(f) if *f == 0.0))
}

fn quoted(cols: &[String]) -> Vec<String> {
    cols.iter().map(|c| format!("\"{c}\"")).collect()
}

/// `_merge_media_rows`: a video under the raw id moves to the channel's id, or is merged into the channel's own copy of that message.
fn merge_media_rows(conn: &Connection, raw: &str, marked: &str, stats: &mut Stats) -> R<()> {
    let media_cols = columns(conn, "media")?;
    if !["id", "source_channel", "source_message_id"].iter().all(|c| media_cols.iter().any(|m| m == c)) {
        return Ok(());
    }
    for src in rows(conn, "SELECT * FROM media WHERE source_channel=?", [raw])? {
        let src_id = py::int(src.get("id"))?;
        let mid = py::int_or_zero(src.get("source_message_id"))?;
        let target = rows(conn, "SELECT * FROM media WHERE source_channel=? AND source_message_id=? LIMIT 1", params![marked, mid])?.into_iter().next();
        let Some(target) = target else {
            conn.execute("UPDATE media SET source_channel=? WHERE id=?", params![marked, src_id])?;
            stats.add("media_rekeyed", 1);
            continue;
        };
        let target_id = py::int(target.get("id"))?;
        // the channel's own row wins: only its empty cells are filled
        let (mut sets, mut vals) = (Vec::new(), Vec::new());
        for col in media_cols.iter().filter(|c| !matches!(c.as_str(), "id" | "source_channel" | "source_message_id")) {
            if empty_cell(target.get(col)) && filled_cell(src.get(col)) {
                sets.push(format!("\"{col}\"=?"));
                vals.push(src.get(col).clone());
            }
        }
        if !sets.is_empty() {
            vals.push(Value::Integer(target_id));
            conn.execute(&format!("UPDATE media SET {} WHERE id=?", sets.join(",")), params_from_iter(vals))?;
        }
        for table in ["video_performers", "video_studios", "video_tags", "local_video_performers"] {
            let cols = columns(conn, table)?;
            if !cols.iter().any(|c| c == "video_id") {
                continue;
            }
            let mut payload: Vec<String> = cols.iter().filter(|c| *c != "video_id").cloned().collect();
            payload.sort();
            let insert: Vec<String> = std::iter::once("video_id".to_string()).chain(payload.iter().cloned()).collect();
            let select: Vec<String> = std::iter::once("?".to_string()).chain(quoted(&payload)).collect();
            conn.execute(
                &format!("INSERT OR IGNORE INTO \"{table}\"({}) SELECT {} FROM \"{table}\" WHERE video_id=?", insert.join(","), select.join(",")),
                params![target_id, src_id],
            )?;
        }
        if has_table(conn, "resource_state")? {
            let legacy = rows(conn, "SELECT * FROM resource_state WHERE media_id=?", [src_id])?.into_iter().next();
            let current = rows(conn, "SELECT * FROM resource_state WHERE media_id=?", [target_id])?.into_iter().next();
            if let Some(legacy) = legacy {
                match current {
                    None => {
                        conn.execute("UPDATE resource_state SET media_id=? WHERE media_id=?", params![target_id, src_id])?;
                    }
                    Some(current) => {
                        let open = |s: &str| matches!(s, "" | "UNKNOWN" | "PENDING" | "MISSING");
                        let (mut sets, mut vals) = (Vec::new(), Vec::new());
                        for field in columns(conn, "resource_state")?.iter().filter(|f| !matches!(f.as_str(), "media_id" | "updated_at")) {
                            let (value, old) = (current.get(field), legacy.get(field));
                            if open(&state_name(value)) && !open(&state_name(old)) {
                                sets.push(format!("\"{field}\"=?"));
                                vals.push(old.clone());
                            } else if matches!(field.as_str(), "content_revision" | "metadata_revision") {
                                sets.push(format!("\"{field}\"=MAX(COALESCE(\"{field}\",0),?)"));
                                vals.push(Value::Integer(py::int_or_zero(old)?));
                            }
                        }
                        if !sets.is_empty() {
                            vals.push(Value::Integer(target_id));
                            conn.execute(&format!("UPDATE resource_state SET {},updated_at=CURRENT_TIMESTAMP WHERE media_id=?", sets.join(",")), params_from_iter(vals))?;
                        }
                        conn.execute("DELETE FROM resource_state WHERE media_id=?", [src_id])?;
                    }
                }
            }
        }
        if has_table(conn, "asset_registry")? {
            for asset in rows(conn, "SELECT * FROM asset_registry WHERE media_id=?", [src_id])? {
                let new_entity = py::text_or_empty(asset.get("entity_id"))?.replacen(&format!("{raw}:"), &format!("{marked}:"), 1);
                let asset_id = py::int(asset.get("asset_id"))?;
                if exists(
                    conn,
                    "SELECT asset_id FROM asset_registry WHERE entity_type=? AND entity_id=? AND asset_type=? LIMIT 1",
                    params![asset.get("entity_type"), new_entity, asset.get("asset_type")],
                )? {
                    conn.execute("DELETE FROM asset_registry WHERE asset_id=?", [asset_id])?;
                } else {
                    conn.execute("UPDATE asset_registry SET media_id=?,entity_id=? WHERE asset_id=?", params![target_id, new_entity, asset_id])?;
                }
            }
        }
        for (table, column, needs_column) in [
            ("telegram_document_registry", "media_id", true),
            ("resource_events", "media_id", false),
            ("work_registry", "media_id", false),
            ("pending_actions", "media_id", true),
            ("automation_items", "media_id", true),
        ] {
            if has_table(conn, table)? && (!needs_column || columns(conn, table)?.iter().any(|c| c == column)) {
                conn.execute(&format!("UPDATE {table} SET {column}=? WHERE {column}=?"), params![target_id, src_id])?;
            }
        }
        if has_table(conn, "archive_x_deliveries")? {
            let cols = columns(conn, "archive_x_deliveries")?;
            for column in ["source_media_id", "library_media_id"] {
                if cols.iter().any(|c| c == column) {
                    conn.execute(&format!("UPDATE archive_x_deliveries SET {column}=? WHERE {column}=?"), params![target_id, src_id])?;
                }
            }
        }
        if has_table(conn, "watch_history")? {
            merge_watch_history(conn, src_id, target_id)?;
        }
        for table in ["metadata_suggestions", "scene_markers", "metadata_mapping_history", "provider_field_sources", "metadata_mapping_locks"] {
            if !has_table(conn, table)? {
                continue;
            }
            let cols = columns(conn, table)?;
            let key = if cols.iter().any(|c| c == "video_id") {
                "video_id"
            } else if cols.iter().any(|c| c == "media_id") {
                "media_id"
            } else {
                continue;
            };
            let found = rows(conn, &format!("SELECT * FROM \"{table}\" WHERE \"{key}\"=?"), [src_id])?;
            let mut insert: Vec<String> = cols.iter().filter(|c| *c != "id" && *c != key).cloned().collect();
            insert.sort();
            let all: Vec<String> = std::iter::once(key.to_string()).chain(insert.iter().cloned()).collect();
            let sql = format!("INSERT OR IGNORE INTO \"{table}\"({}) VALUES({})", all.join(","), vec!["?"; all.len()].join(","));
            for rec in &found {
                let vals: Vec<Value> = std::iter::once(Value::Integer(target_id)).chain(insert.iter().map(|c| rec.get(c).clone())).collect();
                conn.execute(&sql, params_from_iter(vals))?;
            }
            conn.execute(&format!("DELETE FROM \"{table}\" WHERE \"{key}\"=?"), [src_id])?;
        }
        conn.execute("DELETE FROM media WHERE id=?", [src_id])?;
        stats.add("media_merged", 1);
    }
    Ok(())
}

fn merge_watch_history(conn: &Connection, src_id: i64, target_id: i64) -> R<()> {
    let old = rows(conn, "SELECT * FROM watch_history WHERE media_id=?", [src_id])?.into_iter().next();
    let new = rows(conn, "SELECT * FROM watch_history WHERE media_id=?", [target_id])?.into_iter().next();
    match (old, new) {
        (Some(_), None) => {
            conn.execute("UPDATE watch_history SET media_id=? WHERE media_id=?", params![target_id, src_id])?;
        }
        (Some(old), Some(new)) => {
            let or_zero = |v: &Value| if py::truthy(v) { v.clone() } else { Value::Integer(0) };
            let (mut sets, mut vals): (Vec<String>, Vec<Value>) = (Vec::new(), Vec::new());
            for column in ["position", "duration", "play_count", "total_watch_seconds"] {
                if old.has(column) && new.has(column) {
                    sets.push(format!("\"{column}\"=MAX(COALESCE(\"{column}\",0),?)"));
                    vals.push(or_zero(old.get(column)));
                }
            }
            if old.has("last_played_at") && new.has("last_played_at") && py::truthy(old.get("last_played_at")) {
                sets.push("\"last_played_at\"=CASE WHEN COALESCE(\"last_played_at\",'')<? THEN ? ELSE \"last_played_at\" END".into());
                vals.extend([old.get("last_played_at").clone(), old.get("last_played_at").clone()]);
            }
            if old.has("completed") && new.has("completed") {
                sets.push("\"completed\"=MAX(COALESCE(\"completed\",0),?)".into());
                vals.push(or_zero(old.get("completed")));
            }
            if old.has("updated_at") && py::truthy(old.get("updated_at")) {
                sets.push("\"updated_at\"=CASE WHEN COALESCE(\"updated_at\",'')<? THEN ? ELSE \"updated_at\" END".into());
                vals.extend([old.get("updated_at").clone(), old.get("updated_at").clone()]);
            }
            if !sets.is_empty() {
                vals.push(Value::Integer(target_id));
                conn.execute(&format!("UPDATE watch_history SET {} WHERE media_id=?", sets.join(",")), params_from_iter(vals))?;
            }
            conn.execute("DELETE FROM watch_history WHERE media_id=?", [src_id])?;
        }
        _ => {}
    }
    Ok(())
}

/// `_rekey_asset_registry_ids`.
fn rekey_asset_registry_ids(conn: &Connection, raw: &str, marked: &str, stats: &mut Stats) -> R<()> {
    if !has_table(conn, "asset_registry")? {
        return Ok(());
    }
    for rec in rows(conn, "SELECT * FROM asset_registry WHERE entity_id LIKE ?", [format!("{raw}:%")])? {
        let new_id = py::text_or_empty(rec.get("entity_id"))?.replacen(&format!("{raw}:"), &format!("{marked}:"), 1);
        let asset_id = py::int(rec.get("asset_id"))?;
        let duplicate = rows(
            conn,
            "SELECT * FROM asset_registry WHERE entity_type=? AND entity_id=? AND asset_type=? LIMIT 1",
            params![rec.get("entity_type"), new_id, rec.get("asset_type")],
        )?
        .into_iter()
        .next();
        match duplicate {
            Some(target) => {
                let target_id = py::int(target.get("asset_id"))?;
                if !py::truthy(target.get("media_id")) && py::truthy(rec.get("media_id")) {
                    conn.execute("UPDATE asset_registry SET media_id=? WHERE asset_id=?", params![py::int(rec.get("media_id"))?, target_id])?;
                }
                if py::int_or_zero(target.get("size_bytes"))? == 0 && py::int_or_zero(rec.get("size_bytes"))? != 0 {
                    conn.execute("UPDATE asset_registry SET size_bytes=? WHERE asset_id=?", params![py::int(rec.get("size_bytes"))?, target_id])?;
                }
                conn.execute("DELETE FROM asset_registry WHERE asset_id=?", [asset_id])?;
            }
            None => {
                conn.execute("UPDATE asset_registry SET entity_id=? WHERE asset_id=?", params![new_id, asset_id])?;
                stats.add("asset_registry_rekeyed", 1);
            }
        }
    }
    Ok(())
}

/// `_rekey_pair_table`: rows keyed on (channel, message).
fn rekey_pair_table(conn: &Connection, table: &str, channel_col: &str, message_col: &str, raw: &str, marked: &str, stats: &mut Stats) -> R<()> {
    let cols = columns(conn, table)?;
    if ![channel_col, message_col].iter().all(|c| cols.iter().any(|h| h == c)) {
        return Ok(());
    }
    for rec in rows(conn, &format!("SELECT * FROM \"{table}\" WHERE \"{channel_col}\"=?"), [raw])? {
        let mid = py::int_or_zero(rec.get(message_col))?;
        if exists(conn, &format!("SELECT 1 FROM \"{table}\" WHERE \"{channel_col}\"=? AND \"{message_col}\"=? LIMIT 1"), params![marked, mid])? {
            conn.execute(&format!("DELETE FROM \"{table}\" WHERE \"{channel_col}\"=? AND \"{message_col}\"=?"), params![raw, mid])?;
            stats.add(&format!("{table}_duplicates_removed"), 1);
        } else {
            conn.execute(&format!("UPDATE \"{table}\" SET \"{channel_col}\"=? WHERE \"{channel_col}\"=? AND \"{message_col}\"=?"), params![marked, raw, mid])?;
            stats.add(&format!("{table}_rekeyed"), 1);
        }
    }
    Ok(())
}

/// `_rekey_document_locations_and_registry`.
fn rekey_document_locations_and_registry(conn: &Connection, raw: &str, marked: &str, stats: &mut Stats) -> R<()> {
    let cols = columns(conn, "telegram_document_locations")?;
    if !["channel_id", "message_id", "registry_key"].iter().all(|c| cols.iter().any(|h| h == c)) {
        return Ok(());
    }
    let (old_prefix, new_prefix) = (format!("legacy:{raw}:"), format!("legacy:{marked}:"));
    for rec in rows(conn, "SELECT * FROM telegram_document_locations WHERE CAST(channel_id AS TEXT)=?", [raw])? {
        let mid = py::int_or_zero(rec.get("message_id"))?;
        let new_key = py::text_or_empty(rec.get("registry_key"))?.replacen(&old_prefix, &new_prefix, 1);
        if exists(conn, "SELECT 1 FROM telegram_document_locations WHERE channel_id=? AND message_id=? LIMIT 1", params![marked, mid])? {
            conn.execute("DELETE FROM telegram_document_locations WHERE channel_id=? AND message_id=?", params![raw, mid])?;
            stats.add("telegram_document_locations_duplicates_removed", 1);
        } else {
            conn.execute("UPDATE telegram_document_locations SET channel_id=?,registry_key=? WHERE channel_id=? AND message_id=?", params![marked, new_key, raw, mid])?;
            stats.add("telegram_document_locations_rekeyed", 1);
        }
    }
    if !columns(conn, "telegram_document_registry")?.iter().any(|c| c == "registry_key") {
        return Ok(());
    }
    for rec in rows(conn, "SELECT * FROM telegram_document_registry WHERE registry_key LIKE ?", [format!("{old_prefix}%")])? {
        let old_key = py::text(rec.get("registry_key"))?;
        let new_key = old_key.replacen(&old_prefix, &new_prefix, 1);
        let dest = rows(conn, "SELECT * FROM telegram_document_registry WHERE registry_key=? LIMIT 1", [&new_key])?.into_iter().next();
        match dest {
            Some(dest) => {
                if state_name(dest.get("prepared_state")) != "PREPARED" && state_name(rec.get("prepared_state")) == "PREPARED" {
                    let prepared = if py::truthy(rec.get("prepared_json")) { rec.get("prepared_json").clone() } else { Value::Text("{}".into()) };
                    conn.execute(
                        "UPDATE telegram_document_registry SET prepared_state='PREPARED',prepared_at=COALESCE(prepared_at,?),prepared_json=CASE WHEN prepared_json='{}' THEN ? ELSE prepared_json END,oshash=COALESCE(NULLIF(oshash,''),?),phash=COALESCE(NULLIF(phash,''),?) WHERE registry_key=?",
                        params![rec.get("prepared_at"), prepared, rec.get("oshash"), rec.get("phash"), new_key],
                    )?;
                }
                conn.execute("UPDATE telegram_document_locations SET registry_key=? WHERE registry_key=?", params![new_key, old_key])?;
                conn.execute("DELETE FROM telegram_document_registry WHERE registry_key=?", [&old_key])?;
                stats.add("telegram_document_registry_duplicates_merged", 1);
            }
            None => {
                conn.execute("UPDATE telegram_document_registry SET registry_key=? WHERE registry_key=?", params![new_key, old_key])?;
                conn.execute("UPDATE telegram_document_locations SET registry_key=? WHERE registry_key=?", params![new_key, old_key])?;
                stats.add("telegram_document_registry_rekeyed", 1);
            }
        }
    }
    conn.execute(
        "DELETE FROM telegram_document_registry WHERE registry_key LIKE ? AND NOT EXISTS (SELECT 1 FROM telegram_document_locations l WHERE l.registry_key=telegram_document_registry.registry_key)",
        [format!("{old_prefix}%")],
    )?;
    Ok(())
}

/// `_rekey_channel_state`: one row per channel; the channel's own row keeps the higher marks.
fn rekey_channel_state(conn: &Connection, table: &str, column: &str, raw: &str, marked: &str, stats: &mut Stats) -> R<()> {
    let cols = columns(conn, table)?;
    if !cols.iter().any(|c| c == column) {
        return Ok(());
    }
    let pick = format!("SELECT * FROM \"{table}\" WHERE CAST(\"{column}\" AS TEXT)=? LIMIT 1");
    let Some(source) = rows(conn, &pick, [raw])?.into_iter().next() else {
        return Ok(());
    };
    let Some(target) = rows(conn, &pick, [marked])?.into_iter().next() else {
        conn.execute(&format!("UPDATE \"{table}\" SET \"{column}\"=? WHERE CAST(\"{column}\" AS TEXT)=?"), params![marked, raw])?;
        stats.add(&format!("{table}_rekeyed"), 1);
        return Ok(());
    };
    let has = |c: &str| cols.iter().any(|h| h == c);
    let (mut sets, mut vals): (Vec<String>, Vec<Value>) = (Vec::new(), Vec::new());
    for mark in ["high_water_mark", "last_message_id"] {
        if has(mark) {
            sets.push(format!("\"{mark}\"=MAX(COALESCE(\"{mark}\",0),?)"));
            vals.push(Value::Integer(py::int_or_zero(source.get(mark))?));
        }
    }
    if has("last_scan_status") && state_name(target.get("last_scan_status")) != "COMPLETE" && state_name(source.get("last_scan_status")) == "COMPLETE" {
        sets.push("\"last_scan_status\"=?".into());
        vals.push(source.get("last_scan_status").clone());
    }
    if has("last_scan_at") && !py::truthy(target.get("last_scan_at")) && py::truthy(source.get("last_scan_at")) {
        sets.push("\"last_scan_at\"=?".into());
        vals.push(source.get("last_scan_at").clone());
    }
    if !sets.is_empty() {
        vals.push(Value::Text(marked.into()));
        conn.execute(&format!("UPDATE \"{table}\" SET {} WHERE CAST(\"{column}\" AS TEXT)=?", sets.join(", ")), params_from_iter(vals))?;
    }
    conn.execute(&format!("DELETE FROM \"{table}\" WHERE CAST(\"{column}\" AS TEXT)=?"), [raw])?;
    stats.add(&format!("{table}_merged"), 1);
    Ok(())
}

/// The database part of `rekey_legacy_channel_rows` (Python runs it in a savepoint and commits).
fn rekey_rows(conn: &Connection, raw: &str, marked: &str, stats: &mut Stats) -> R<()> {
    merge_media_rows(conn, raw, marked, stats)?;
    rekey_asset_registry_ids(conn, raw, marked, stats)?;
    rekey_pair_table(conn, "thumbnail_cache", "source_channel", "video_message_id", raw, marked, stats)?;
    rekey_pair_table(conn, "timeline_preview_cache", "source_channel", "video_message_id", raw, marked, stats)?;
    rekey_pair_table(conn, "media_probe", "source_channel", "message_id", raw, marked, stats)?;
    rekey_document_locations_and_registry(conn, raw, marked, stats)?;
    rekey_channel_state(conn, "telegram_channel_registry_state", "channel_id", raw, marked, stats)?;
    rekey_channel_state(conn, "scan_checkpoints", "channel_id", raw, marked, stats)?;
    if has_table(conn, "settings")? {
        let (raw_key, marked_key) = (format!("inventory_highwater_v1_{raw}"), format!("inventory_highwater_v1_{marked}"));
        let value = |key: &str| -> R<Option<Value>> { Ok(rows(conn, "SELECT value FROM settings WHERE key=?", [key])?.into_iter().next().map(|r| r.get("value").clone())) };
        let (old, new) = (value(&raw_key)?, value(&marked_key)?);
        if let Some(old) = old {
            let old_value = int_or_zero_caught(&old)?;
            match new {
                Some(new) => {
                    let new_value = int_or_zero_caught(&new)?;
                    conn.execute("UPDATE settings SET value=? WHERE key=?", params![old_value.max(new_value).to_string(), marked_key])?;
                    conn.execute("DELETE FROM settings WHERE key=?", [&raw_key])?;
                }
                None => {
                    conn.execute("UPDATE settings SET key=? WHERE key=?", params![marked_key, raw_key])?;
                }
            }
        }
    }
    if columns(conn, "channels")?.iter().any(|c| c == "telegram_id") {
        let pick = "SELECT * FROM channels WHERE CAST(telegram_id AS TEXT)=? LIMIT 1";
        if let Some(source) = rows(conn, pick, [raw])?.into_iter().next() {
            let source_id = py::int(source.get("id"))?;
            match rows(conn, pick, [marked])?.into_iter().next() {
                Some(target) => {
                    if !py::truthy(target.get("title")) && py::truthy(source.get("title")) {
                        conn.execute("UPDATE channels SET title=? WHERE id=?", params![source.get("title"), py::int(target.get("id"))?])?;
                    }
                    conn.execute("DELETE FROM channels WHERE id=?", [source_id])?;
                }
                None => {
                    conn.execute("UPDATE channels SET telegram_id=? WHERE id=?", params![marked, source_id])?;
                }
            }
        }
    }
    Ok(())
}

/// `_merge_cache_directories(raw, marked, [root])`: the raw id's folder becomes the channel's, or its files join the channel's folder
/// (the channel's own files win) and the rest is removed.
fn merge_cache_directories(raw: &str, marked: &str, root: &Path, files: &mut Files, stats: &mut Stats) -> R<()> {
    let (source, target) = (root.join(raw), root.join(marked));
    if !source.is_dir() {
        return Ok(());
    }
    if !target.exists() {
        if let Some(parent) = target.parent() {
            files.make_dirs(parent).map_err(|e| io("making a preview folder", e))?;
        }
        files.rename(&source, &target).map_err(|e| io("moving a preview folder", e))?;
        stats.add("cache_directories_rekeyed", 1);
        return Ok(());
    }
    let mut found = Vec::new();
    walk_files(&source, &mut found).map_err(|e| io("reading a preview folder", e))?;
    for item in found {
        let rel = item.strip_prefix(&source).expect("under the folder");
        let dest = target.join(rel);
        if let Some(parent) = dest.parent() {
            files.make_dirs(parent).map_err(|e| io("making a preview folder", e))?;
        }
        if !dest.exists() {
            files.rename(&item, &dest).map_err(|e| io("moving a preview file", e))?;
            stats.add("cache_files_rekeyed", 1);
        } else {
            stats.add("cache_files_shadowed", 1);
        }
    }
    files.remove_dir(&source).map_err(|e| io("setting a merged preview folder aside", e))?;
    Ok(())
}

/// `Path.rglob("*")`, files only.
fn walk_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            walk_files(&path, out)?;
        } else if path.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

/// `rekey_legacy_channel_rows(db, raw, marked, cache_roots=[<player cache>/preview_frames])`, without its final path rewrite (the caller
/// runs that: it does not depend on the rows).
pub fn rekey_legacy_channel_rows(conn: &Connection, raw: &str, marked: &str, player_cache: &Path, files: &mut Files, stats: &mut Stats) -> R<()> {
    let (raw, marked) = (ax_config::pyfmt::py_strip(raw), ax_config::pyfmt::py_strip(marked));
    if raw.is_empty() || marked.is_empty() || raw == marked || !digits(raw.trim_start_matches('-')) || !digits(marked.trim_start_matches('-')) {
        return Ok(());
    }
    rekey_rows(conn, raw, marked, stats)?;
    merge_cache_directories(raw, marked, &player_cache.join("preview_frames"), files, stats)
}

/// The line `_repair_legacy_catalogue_ids` logs when a channel's rows moved.
pub fn log_line(raw: &str, marked: &str, stats: &Stats) -> String {
    format!(
        "Startup channel-ID repair {raw} -> {marked}: media_rekeyed={}, media_merged={}, scan_checkpoints_merged={}, preview_duplicates_removed={}",
        stats.get("media_rekeyed"),
        stats.get("media_merged"),
        stats.get("scan_checkpoints_merged"),
        stats.get("timeline_preview_cache_duplicates_removed")
    )
}
