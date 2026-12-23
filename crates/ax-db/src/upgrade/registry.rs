//! The resource registry and the Library's ready table (`resource_registry._ensure_resource_schema`, `library_ready`), the change counters
//! (`change_tracking`), the "Unknown" placeholder rule (`placeholders`) and the Telegram document registry (`telegram_registry`).

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Map, Value as Json};

use super::py::{self, rows};
use super::{constant, exec, has_table, now, table_columns, tables, R};
use crate::settings::{self, Stores};

const READY_TABLE: &str = "ax_library_ready";
const READY_MARKER: &str = "ax_library_ready_v1";

/// `library_ready.guard`: triggers left without their table would make every write to a video fail, so the table is made again (empty).
fn library_ready_guard(conn: &Connection) -> R<()> {
    let objects = rows(conn, "SELECT type, name FROM sqlite_master WHERE name=? OR name LIKE 'ax_lr_%'", [READY_TABLE])?;
    let kind = |r: &py::Row| py::text_or_empty(r.get("type")).unwrap_or_default();
    let has_table = objects.iter().any(|r| kind(r) == "table" && matches!(r.get("name"), Value::Text(n) if n == READY_TABLE));
    if has_table || !objects.iter().any(|r| kind(r) == "trigger") {
        return Ok(());
    }
    exec(conn, "library_ready.guard:create ax_library_ready")?;
    if has_table_named(conn, "settings")? {
        conn.execute("DELETE FROM settings WHERE key=?", [READY_MARKER])?;
    }
    Ok(())
}

fn has_table_named(conn: &Connection, name: &str) -> R<bool> {
    Ok(conn.query_row("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?", [name], |_| Ok(())).optional()?.is_some())
}

/// `library_ready.install`: the table, its triggers, and its rows the first time.
fn library_ready_install(conn: &Connection) -> R<()> {
    let have = tables(conn)?;
    if constant("library_ready._NEEDS").as_array().expect("list").iter().any(|t| !have.contains(t.as_str().unwrap_or_default())) {
        return Ok(());
    }
    let columns = table_columns(conn, READY_TABLE)?;
    if !columns.is_empty() && !columns.iter().any(|c| c == "source_channel") {
        exec(conn, "library_ready.install:drop ax_library_ready")?;
        if have.contains("settings") {
            conn.execute("DELETE FROM settings WHERE key=?", [READY_MARKER])?;
        }
    }
    exec(conn, "library_ready.install:create ax_library_ready")?;
    exec(conn, "library_ready.install:create idx_ax_library_ready_channel")?;
    for table in constant("library_ready._RULE_COLUMNS").as_array().expect("list") {
        conn.execute_batch(&format!("DROP TRIGGER IF EXISTS ax_lr_{}_update", table.as_str().unwrap_or_default()))?;
    }
    for sql in constant("library_ready._triggers").as_array().expect("list") {
        conn.execute_batch(sql.as_str().unwrap_or_default())?;
    }
    let done = if have.contains("settings") { conn.query_row("SELECT 1 FROM settings WHERE key=?", [READY_MARKER], |_| Ok(())).optional()?.is_some() } else { false };
    if !done {
        conn.execute_batch(&format!(
            "DELETE FROM {READY_TABLE}; INSERT OR IGNORE INTO {READY_TABLE}(media_id, source_channel) SELECT id, CAST(source_channel AS TEXT) FROM archive_x_library_media_exact;"
        ))?;
        if have.contains("settings") {
            conn.execute("INSERT OR REPLACE INTO settings(key,value) VALUES(?, '1')", [READY_MARKER])?;
        }
    }
    Ok(())
}

/// `resource_registry._ensure_resource_schema` (the first `ensure_resource_tables` of a connection). Returns how many tracked tables the
/// change counters were installed for.
pub fn ensure_resource_schema(conn: &Connection) -> R<i64> {
    let f = "resource_registry._ensure_resource_schema";
    library_ready_guard(conn)?;
    exec(conn, &format!("{f}:script"))?;
    let at = now();
    conn.execute("INSERT OR IGNORE INTO resource_state(media_id,updated_at) SELECT id,? FROM media", [&at])?;
    exec(conn, &format!("{f}:create idx_resource_state_catalogue_open"))?;
    exec(conn, &format!("{f}:create idx_resource_state_metadata_open"))?;
    conn.execute(
        "UPDATE resource_state SET catalogue_state='COMPLETE', updated_at=? WHERE catalogue_state='UNKNOWN' AND media_id IN (SELECT id FROM media)",
        [&at],
    )?;
    conn.execute(
        "UPDATE resource_state SET metadata_state='COMPLETE', provider_state=CASE WHEN provider_state='UNKNOWN' THEN 'COMPLETE' ELSE provider_state END, \
         last_reason='SUGGESTION_PENDING_REVIEW', updated_at=? WHERE metadata_state='UNKNOWN' AND media_id IN (SELECT id FROM media WHERE metadata_source='suggested')",
        [&at],
    )?;
    conn.execute(
        "UPDATE resource_state SET metadata_state='COMPLETE', provider_state=CASE WHEN provider_state IN ('UNKNOWN','STALE') THEN 'COMPLETE' ELSE provider_state END, \
         last_reason='METADATA_ALREADY_APPLIED', updated_at=? WHERE metadata_state IN ('UNKNOWN','STALE') \
         AND media_id IN (SELECT id FROM media WHERE identification_state IN ('MATCHED','VERIFIED'))",
        [&at],
    )?;
    for key in [
        "drop archive_x_published_media",
        "create archive_x_published_media",
        "drop archive_x_catalogued_media",
        "create archive_x_catalogued_media",
        "drop archive_x_library_media",
        "drop archive_x_library_media_exact",
        "create archive_x_library_media_exact",
    ] {
        exec(conn, &format!("{f}:{key}"))?;
    }
    library_ready_install(conn)?;
    exec(conn, "library_ready.create_view:drop archive_x_library_media")?;
    exec(conn, "library_ready.create_view:create archive_x_library_media")?;
    change_tracking_ensure(conn, None)
}

/// The tables the change counters watch that exist (`change_tracking.ensure` installs again when the number changes).
fn tracked_tables(conn: &Connection) -> R<i64> {
    let have = tables(conn)?;
    let mut n = 0;
    for scope in constant("change_tracking.triggers").as_object().expect("scopes").values() {
        n += scope.as_object().expect("tables").keys().filter(|t| have.contains(t.as_str())).count() as i64;
    }
    Ok(n)
}

/// `change_tracking.ensure`: the counter table and its triggers, unless they were installed for the same tables already (`installed`).
pub fn change_tracking_ensure(conn: &Connection, installed: Option<i64>) -> R<i64> {
    let count = tracked_tables(conn)?;
    if installed == Some(count) {
        return Ok(count);
    }
    exec(conn, "change_tracking.install:create data_versions")?;
    let triggers = constant("change_tracking.triggers").as_object().expect("scopes");
    for scope in triggers.keys() {
        conn.execute("INSERT OR IGNORE INTO data_versions(scope, version) VALUES(?, 0)", [scope])?;
    }
    let have = tables(conn)?;
    for by_table in triggers.values() {
        for (table, events) in by_table.as_object().expect("tables") {
            if !have.contains(table) {
                continue;
            }
            for event in ["INSERT", "UPDATE", "DELETE"] {
                conn.execute_batch(events[event].as_str().unwrap_or_default())?;
            }
        }
    }
    Ok(count)
}

/// `placeholders.install`: a real performer or studio added to a video takes its "Unknown" placeholder away; the placeholders videos carry
/// next to a real name now are removed.
pub fn install_placeholders(conn: &Connection) -> R<()> {
    let have = tables(conn)?;
    let performer_tables: Vec<&str> = ["video_performers", "local_video_performers"].into_iter().filter(|t| have.contains(*t)).collect();
    let studios = have.contains("studios") && have.contains("video_studios");
    if have.contains("performers") && !performer_tables.is_empty() {
        let set = &constant("placeholders.performer_triggers")[performer_tables.join(",")];
        for t in &performer_tables {
            conn.execute_batch(set[*t].as_str().unwrap_or_default())?;
        }
    }
    if studios {
        conn.execute_batch(constant("placeholders.studio_trigger").as_str().unwrap_or_default())?;
    }
    if have.contains("performers") {
        for t in &performer_tables {
            conn.execute(
                &format!(
                    "DELETE FROM {t} WHERE performer_id IN (SELECT id FROM performers WHERE lower(trim(name))='unknown performer') \
                     AND video_id IN (SELECT video_id FROM {t} x WHERE x.performer_id NOT IN (SELECT id FROM performers WHERE lower(trim(name))='unknown performer'))"
                ),
                [],
            )?;
        }
    }
    if studios {
        conn.execute(
            "DELETE FROM video_studios WHERE studio_id IN (SELECT id FROM studios WHERE lower(trim(name))='unknown studio') \
             AND video_id IN (SELECT video_id FROM video_studios x WHERE x.studio_id NOT IN (SELECT id FROM studios WHERE lower(trim(name))='unknown studio'))",
            [],
        )?;
    }
    Ok(())
}

const STALE_ROWS_DONE: &str = "telegram_registry_stale_rows_removed_v1";
const READINESS_MEDIA: [&str; 21] = [
    "title",
    "filename",
    "size",
    "duration",
    "width",
    "height",
    "fps",
    "bitrate",
    "codec",
    "audio_codec",
    "orientation",
    "resolution_category",
    "streamable",
    "caption",
    "identity_key",
    "oshash",
    "video_phash",
    "favorite",
    "status",
    "upload_date",
    "release_date",
];

/// `telegram_registry._json`: compact JSON, or the default when a value cannot be written.
pub(super) fn compact_json(pairs: Option<Json>) -> String {
    match pairs {
        Some(v) => ax_core::pyjson::dumps_compact(&v, false),
        None => "{}".into(),
    }
}

fn row_json(row: &py::Row) -> Option<Json> {
    let mut m = Map::new();
    for (k, v) in &row.0 {
        m.insert(k.clone(), py::json(v)?);
    }
    Some(Json::Object(m))
}

/// `telegram_registry.ensure_telegram_registry`: the registry tables, the removal (once) of the local staging rows an old version listed as
/// channels, and a registry row for every Telegram video the catalogue knows that has none yet.
pub fn ensure_telegram_registry(conn: &Connection, stores: &Stores) -> R<()> {
    let at = now();
    exec(conn, "telegram_registry.ensure_telegram_registry:script")?;
    let done = settings::get(conn, stores, STALE_ROWS_DONE, Json::String(String::new()))?;
    let stale_done = py::json_truthy(&done);
    if !stale_done {
        let stale: Vec<Value> = {
            let mut stmt = conn.prepare("SELECT registry_key FROM telegram_document_locations WHERE channel_id GLOB '*[^0-9-]*'")?;
            let keys = stmt.query_map([], |r| r.get::<_, Value>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            keys
        };
        if !stale.is_empty() {
            conn.execute("DELETE FROM telegram_document_locations WHERE channel_id GLOB '*[^0-9-]*'", [])?;
            for key in &stale {
                conn.execute(
                    "DELETE FROM telegram_document_registry WHERE registry_key=? AND NOT EXISTS(SELECT 1 FROM telegram_document_locations l WHERE l.registry_key=?)",
                    [key, key],
                )?;
            }
        }
        conn.execute("DELETE FROM telegram_channel_registry_state WHERE channel_id GLOB '*[^0-9-]*'", [])?;
        settings::set(conn, stores, STALE_ROWS_DONE, &Json::String("1".into()))?;
    }
    let media = rows(
        conn,
        "SELECT m.* FROM media m WHERE COALESCE(m.source_channel,'')<>'' AND COALESCE(m.source_message_id,0)>0 \
         AND CAST(m.source_channel AS TEXT) NOT GLOB '*[^0-9-]*' \
         AND NOT EXISTS(SELECT 1 FROM telegram_document_locations l WHERE l.channel_id=m.source_channel AND l.message_id=CAST(m.source_message_id AS INTEGER))",
        [],
    )?;
    let state_table = has_table(conn, "resource_state")?;
    let asset_table = has_table(conn, "asset_registry")?;
    for r in media {
        let channel = py::text_or_empty(r.get("source_channel"))?;
        let message = py::int_or_zero(r.get("source_message_id"))?;
        let existing = conn
            .query_row("SELECT registry_key FROM telegram_document_locations WHERE channel_id=? AND message_id=?", rusqlite::params![channel, message], |_| Ok(()))
            .optional()?;
        if existing.is_some() {
            continue;
        }
        let id = py::int(r.get("id"))?;
        let key = format!("legacy:{channel}:{message}");
        let mut prepared = false;
        let mut readiness = Some(Map::new());
        let mut media_part = Some(Map::new());
        for k in READINESS_MEDIA {
            match (py::json(r.get(k)), media_part.as_mut()) {
                (Some(v), Some(m)) => {
                    m.insert(k.to_string(), v);
                }
                _ => media_part = None,
            }
        }
        if let Some(m) = readiness.as_mut() {
            m.insert("source".into(), Json::String("legacy_sqlite_migration".into()));
        }
        match (media_part, readiness.as_mut()) {
            (Some(part), Some(m)) => {
                m.insert("media".into(), Json::Object(part));
            }
            _ => readiness = None,
        }
        if state_table {
            if let Some(rs) = rows(conn, "SELECT * FROM resource_state WHERE media_id=?", [id])?.into_iter().next() {
                match (row_json(&rs), readiness.as_mut()) {
                    (Some(v), Some(m)) => {
                        m.insert("resource_state".into(), v);
                    }
                    _ => readiness = None,
                }
                let up = |name: &str| py::text_or_empty(rs.get(name)).map(|s| s.to_uppercase());
                prepared = up("metadata_state")? == "COMPLETE" && up("entity_state")? == "COMPLETE" && up("snapshot_state")? == "READY";
            }
        }
        if prepared && asset_table {
            prepared = conn
                .query_row("SELECT 1 FROM asset_registry WHERE media_id=? AND asset_type='PLAYBACK_REPRESENTATIVE' AND state='READY' LIMIT 1", [id], |_| Ok(()))
                .optional()?
                .is_some();
        }
        let name = if py::truthy(r.get("filename")) { r.get("filename") } else { r.get("title") };
        conn.execute(
            "INSERT OR IGNORE INTO telegram_document_registry(registry_key,identity_kind,filename,size_bytes,duration,width,height,caption,known_state,prepared_state,prepared_at,prepared_json,oshash,phash,media_id,created_at,updated_at) \
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            rusqlite::params![
                key,
                "LEGACY_MESSAGE",
                py::text_or_empty(name)?,
                py::int_or_zero(r.get("size"))?,
                py::float_or_zero(r.get("duration"))?,
                py::int_or_zero(r.get("width"))?,
                py::int_or_zero(r.get("height"))?,
                py::text_or_empty(r.get("caption"))?,
                "KNOWN",
                if prepared { "PREPARED" } else { "PENDING" },
                prepared.then(|| at.clone()),
                compact_json(readiness.map(Json::Object)),
                py::text_or_empty(r.get("oshash"))?,
                py::text_or_empty(r.get("video_phash"))?,
                id,
                at,
                at,
            ],
        )?;
        let thumb = py::int_or_zero(r.get("thumbnail_message_id"))?;
        conn.execute(
            "INSERT OR IGNORE INTO telegram_document_locations(channel_id,message_id,registry_key,thumbnail_message_id,caption,location_state,last_seen_at) VALUES(?,?,?,?,?,'PRESENT',?)",
            rusqlite::params![channel, message, key, (thumb != 0).then_some(thumb), py::text_or_empty(r.get("caption"))?, at],
        )?;
    }
    Ok(())
}
