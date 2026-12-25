//! Open an existing Archive X database the way Python's `Database()` does: every table, column, index, trigger and view a newer version
//! added, and the repairs of what older versions wrote (`Database._open_steps` in telegram_archive/core/database.py, in its order).
//!
//! SQLite keeps the text of each CREATE statement and rewrites it for every `ALTER TABLE ... ADD COLUMN`, so the result is Python's only when
//! the same statements run in the same order. The statements are read out of the Python functions into `schema/upgrade.json`
//! (`tools/parity/dump_upgrade_sql.py`, checked in CI); the few built from loop variables are put together here the way Python does.
//! `tools/parity/check_db_upgrade.py` makes old databases (a fresh one with what each step adds taken away, and rows for each repair),
//! upgrades one copy with Python and one with this, and compares the schema, every row and the sealed secrets file.
//!
//! Differences from Python:
//! - everything runs in one transaction, so a failure leaves the file as it was (Python commits step by step);
//! - a step Python wraps in `try`/`except` and logs is an error here, and the caller lets Python open the database instead;
//! - the preview frame folders the channel-id repair moves are moved back when the upgrade fails, and what it deletes is deleted only once
//!   the transaction has committed ([`frames::Files`]).

mod catalogue;
mod channels;
pub mod delivery;
mod frames;
mod identity;
pub mod py;
mod registry;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::OnceLock;

use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::settings::{SettingsError, Stores};

/// What the upgrade needs besides the database.
pub struct Context {
    /// The sealed secrets file and the old provider-keys file (`config.SECRETS_PATH`, `config.METADATA_KEYS_PATH`).
    pub stores: Stores,
    /// `config.PLAYER_CACHE_DIR`: the preview frames of the channel-id repair live under it.
    pub player_cache_dir: PathBuf,
    /// `config.THUMBNAIL_DIR`: the repairs of older data write a delivered video's snapshot there.
    pub thumbnail_dir: PathBuf,
}

#[derive(Debug)]
pub enum UpgradeError {
    Sql(rusqlite::Error),
    Settings(SettingsError),
    /// A value Python's code would fail on, or treat in a way not reproduced here.
    Data(String),
}

impl std::fmt::Display for UpgradeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpgradeError::Sql(e) => write!(f, "database error: {e}"),
            UpgradeError::Settings(e) => write!(f, "{e}"),
            UpgradeError::Data(e) => write!(f, "unexpected data: {e}"),
        }
    }
}

impl std::error::Error for UpgradeError {}

impl From<rusqlite::Error> for UpgradeError {
    fn from(e: rusqlite::Error) -> Self {
        UpgradeError::Sql(e)
    }
}

impl From<SettingsError> for UpgradeError {
    fn from(e: SettingsError) -> Self {
        UpgradeError::Settings(e)
    }
}

pub type R<T> = Result<T, UpgradeError>;

fn spec() -> &'static Value {
    static SPEC: OnceLock<Value> = OnceLock::new();
    SPEC.get_or_init(|| serde_json::from_str(include_str!("../../schema/upgrade.json")).expect("schema/upgrade.json is JSON"))
}

/// A statement read out of the Python function (`<module>.<function>:<verb> <object>`).
pub(crate) fn ddl(key: &str) -> &'static str {
    spec()["ddl"].get(key).and_then(Value::as_str).unwrap_or_else(|| panic!("schema/upgrade.json has no statement {key}"))
}

/// A dictionary of added columns (`{"name": "TYPE"}`), in Python's order.
pub(crate) fn columns_spec(key: &str) -> &'static Map<String, Value> {
    spec()["columns"].get(key).and_then(Value::as_object).unwrap_or_else(|| panic!("schema/upgrade.json has no columns {key}"))
}

pub(crate) fn constant(key: &str) -> &'static Value {
    spec()["constants"].get(key).unwrap_or_else(|| panic!("schema/upgrade.json has no constant {key}"))
}

pub(crate) fn exec(conn: &Connection, key: &str) -> R<()> {
    conn.execute_batch(ddl(key))?;
    Ok(())
}

/// `{r["name"] for r in conn.execute(f"PRAGMA table_info({table})")}`.
pub(crate) fn table_columns(conn: &Connection, table: &str) -> R<Vec<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt.query_map([], |r| r.get::<_, String>(1))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(names)
}

/// The names of the tables (`SELECT name FROM sqlite_master WHERE type='table'`).
pub(crate) fn tables(conn: &Connection) -> R<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type='table'")?;
    let names = stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(names)
}

pub(crate) fn has_table(conn: &Connection, name: &str) -> R<bool> {
    Ok(conn.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?", [name], |r| r.get::<_, i64>(0))? > 0)
}

/// `for col, typ in cols.items(): if col not in have: ALTER TABLE {table} ADD COLUMN {col} {typ}`.
pub(crate) fn add_missing_columns(conn: &Connection, table: &str, cols: &Map<String, Value>) -> R<()> {
    let have = table_columns(conn, table)?;
    for (col, typ) in cols {
        if !have.iter().any(|h| h == col) {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col} {}", typ.as_str().unwrap_or_default()))?;
        }
    }
    Ok(())
}

/// `Database.log(message, level)` of a line the opening writes when it repaired something: a row of the event log.
pub(crate) fn log_event(conn: &Connection, level: &str, message: &str) -> R<()> {
    conn.execute("INSERT INTO events(level,message,created_at) VALUES(?,?,?)", rusqlite::params![level, message, now()])?;
    Ok(())
}

/// `config.now_iso()`: the time in UTC to the second, with `+00:00`.
pub(crate) fn now() -> String {
    crate::jobs::now_iso()
}

/// Open `conn`'s database as Python's `Database()` would. On an error the database and the player cache are left as they were.
/// `preview_prefetch.preview_frames_path(channel, message)`: a video's snapshot folder under the player cache (`None` when the channel is not
/// a whole number, where Python's `int(channel)` raises).
pub fn preview_frames_path(player_cache: &std::path::Path, channel: &str, message_id: i64) -> Option<std::path::PathBuf> {
    frames::frames_path(player_cache, channel, message_id).ok()
}

pub fn upgrade(conn: &Connection, ctx: &Context) -> R<()> {
    // db_maintenance.make_new_database_incremental: only possible before the first table exists
    let objects: i64 = conn.query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get(0))?;
    if objects == 0 {
        conn.execute_batch("PRAGMA auto_vacuum=2")?;
    }
    let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
    conn.execute_batch("PRAGMA synchronous=NORMAL")?;
    in_transaction(conn, |files| steps(conn, ctx, files))
}

/// Run `Database.run_legacy_repairs` on `conn`'s database, which Python's `Database()` (or [`upgrade`]) opened: the repairs of delivery
/// history older versions wrote ([`delivery`]). On an error the database, the player cache and the thumbnails are left as they were.
pub fn legacy_repairs(conn: &Connection, ctx: &Context) -> R<()> {
    in_transaction(conn, |files| delivery::run(conn, ctx, files))
}

/// A verified Telegram post recorded in the Library (`delivery_ledger.record_verified_delivery`), for the senders and uploaders once
/// the video and its cover are verified on Telegram. The database must have been opened ([`upgrade`]), which made the ledger's,
/// the resource and the registry tables; a missing state row of any video is added first, as `ensure_resource_tables`' full sweep does.
///
/// It is one transaction: the Library row, its state, relationships, snapshot asset and copied frames, and the two history rows are all
/// written or, on an error, none of them (Python commits once at the end too, but leaves what came before an exception in its open
/// transaction). `Ok(Err(..))` is the exception Python raises for the data: no destination, or no Library row could be made.
pub fn record_verified_delivery(conn: &Connection, ctx: &Context, delivery: &delivery::Delivery) -> R<Result<delivery::Recorded, String>> {
    in_transaction(conn, |files| {
        exec(conn, "delivery_ledger.ensure_delivery_ledger_schema:script")?;
        let mut run = delivery::Run { conn, ctx, files, synced_max: 0 };
        run.record_verified_delivery(delivery)
    })
}

/// `delivery_ledger.mark_verified_transfer_source_hidden`: once a transfer's destination is verified, its source is hidden from the
/// Library and its Telegram location retired (`source_deleted`: Telegram confirmed the source message is gone; otherwise its deletion
/// is queued when the document is known). The database must have been opened ([`upgrade`]). One transaction.
pub fn mark_verified_transfer_source_hidden(
    conn: &Connection,
    ctx: &Context,
    source_channel: &str,
    source_message_id: i64,
    destination_channel: &str,
    destination_message_id: i64,
    source_deleted: bool,
) -> R<delivery::Hidden> {
    in_transaction(conn, |files| {
        let mut run = delivery::Run { conn, ctx, files, synced_max: 0 };
        run.mark_transfer_source_hidden(source_channel, source_message_id, destination_channel, destination_message_id, source_deleted)
    })
}

/// `work` in one transaction, with its file moves undone when it fails and what it deleted removed once it has committed.
fn in_transaction<T>(conn: &Connection, work: impl FnOnce(&mut frames::Files) -> R<T>) -> R<T> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let mut files = frames::Files::default();
    match work(&mut files).and_then(|v| Ok((v, conn.execute_batch("COMMIT")?))) {
        Ok((v, ())) => {
            files.finish();
            Ok(v)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            match files.undo() {
                Ok(()) => Err(e),
                Err(undo) => Err(UpgradeError::Data(format!("{e}; and a file could not be put back: {undo}"))),
            }
        }
    }
}

fn steps(conn: &Connection, ctx: &Context, files: &mut frames::Files) -> R<()> {
    // init_schema
    exec(conn, "ai_persistence.ensure_schema:script")?;
    exec(conn, "database.init_schema:script")?;
    for fts in ["media_fts", "performer_fts", "tag_fts", "studio_fts"] {
        exec(conn, &format!("database.init_schema:create {fts}"))?;
    }
    migrate_columns(conn)?;
    ai_migrate_legacy_schema(conn)?;
    identity::migrate_entity_identity(conn)?;
    identity::repair_unsafe_title_references(conn)?;
    identity::repair_ambiguous_title_mappings(conn)?;
    identity::rebuild_search_indexes(conn, &ctx.stores)?;
    identity::install_search_triggers(conn)?;
    for index in [
        "idx_media_metadata_source",
        "idx_media_identification_state",
        "idx_media_thumbnail_status_id",
        "idx_media_thumbnail_updated",
        "idx_performers_image_state",
        "idx_studios_image_state",
        "idx_studios_name_id",
        "idx_tags_name_id",
    ] {
        exec(conn, &format!("database.init_schema:create {index}"))?;
    }
    let tracked = registry::ensure_resource_schema(conn)?;
    registry::ensure_telegram_registry(conn, &ctx.stores)?;
    migrate_job_orchestration(conn)?;
    migrate_job_journal(conn)?;
    catalogue::repair_legacy_catalogue_ids(conn, ctx, files)?;
    crate::settings::load_persistent_metadata_keys(conn, &ctx.stores)?;
    backfill_identification_state(conn)?;
    exec(conn, "delivery_ledger.ensure_delivery_ledger_schema:script")?;
    // the steps after init_schema
    exec(conn, "database._create_v6_indexes:script")?;
    catalogue::migrate_secret_settings(conn, &ctx.stores)?;
    registry::change_tracking_ensure(conn, Some(tracked))?;
    registry::install_placeholders(conn)?;
    Ok(())
}

/// `Database._migrate_columns`.
fn migrate_columns(conn: &Connection) -> R<()> {
    let f = "database._migrate_columns";
    for key in ["entity_metadata", "idx_entity_metadata_lookup", "idx_entity_metadata_provider_id"] {
        exec(conn, &format!("{f}:create {key}"))?;
    }
    for key in ["transfer_locations", "idx_transfer_locations_identity", "idx_transfer_locations_source", "idx_transfer_locations_destination"] {
        exec(conn, &format!("{f}:create {key}"))?;
    }
    exec(conn, &format!("{f}:create metadata_mapping_locks"))?;
    exec(conn, &format!("{f}:create metadata_mapping_history"))?;
    for (table, cols) in columns_spec(&format!("{f}:wanted")) {
        add_missing_columns(conn, table, cols.as_object().expect("columns"))?;
    }
    for key in ["local_sources", "local_video_files", "screen_titles", "screen_episodes", "media_screen"] {
        exec(conn, &format!("{f}:create {key}"))?;
    }
    if !table_columns(conn, "media_screen")?.iter().any(|c| c == "parser") {
        exec(conn, &format!("{f}:alter media_screen.parser"))?;
    }
    exec(conn, &format!("{f}:create idx_media_screen_title"))?;
    exec(conn, &format!("{f}:create idx_photo_library_local_path"))?;
    for (table, cols) in constant("content_mode.VISIBILITY_COLUMNS").as_object().expect("columns") {
        add_missing_columns(conn, table, cols.as_object().expect("columns"))?;
    }
    for key in ["uq_scene_markers_provider", "idx_media_video_phash", "idx_photo_library_cached"] {
        exec(conn, &format!("{f}:create {key}"))?;
    }
    Ok(())
}

/// `AIPersistence.migrate_legacy_schema`.
fn ai_migrate_legacy_schema(conn: &Connection) -> R<()> {
    let columns = table_columns(conn, "ai_investigations")?;
    if !columns.iter().any(|c| c == "local_session_id") {
        exec(conn, "ai_persistence.migrate_legacy_schema:alter ai_investigations.local_session_id")?;
        if columns.iter().any(|c| c == "openai_conversation_id") {
            conn.execute("UPDATE ai_investigations SET local_session_id=COALESCE(NULLIF(openai_conversation_id,''),'')", [])?;
        }
    }
    conn.execute("DELETE FROM settings WHERE key IN ('ai_openai_conversation_id','openai_model')", [])?;
    Ok(())
}

/// `Database._migrate_job_orchestration_schema_locked`, with the lane and lease migrations it runs.
fn migrate_job_orchestration(conn: &Connection) -> R<()> {
    let f = "database._migrate_job_orchestration_schema_locked";
    add_missing_columns(conn, "jobs", columns_spec(&format!("{f}:additions")))?;
    for key in [
        "idx_jobs_admission",
        "idx_jobs_admission_reason",
        "idx_jobs_execution_lease",
        "idx_jobs_retry",
        "idx_jobs_deadline",
        "job_dependencies",
        "idx_job_dependencies_parent",
        "job_executions",
        "idx_job_executions_job",
        "idx_job_executions_lease",
    ] {
        exec(conn, &format!("{f}:create {key}"))?;
    }
    let lanes = "database._migrate_execution_lane_schema_locked";
    for key in ["execution_lane_slots", "idx_lane_slots_lane_state", "idx_lane_slots_execution", "idx_lane_slots_expiry"] {
        exec(conn, &format!("{lanes}:create {key}"))?;
    }
    let leases = "database._migrate_resource_lease_schema_locked";
    exec(conn, &format!("{leases}:create resource_leases"))?;
    add_missing_columns(conn, "resource_leases", columns_spec(&format!("{leases}:additions")))?;
    conn.execute(
        "UPDATE resource_leases SET created_at=COALESCE(created_at, acquired_at), last_heartbeat=COALESCE(last_heartbeat, updated_at), state=COALESCE(NULLIF(state,''),'RESERVED'), resource_type=COALESCE(NULLIF(resource_type,''),resource_key)",
        [],
    )?;
    for key in ["idx_resource_leases_lease_id", "idx_resource_leases_execution", "idx_resource_leases_expiry", "idx_resource_leases_job_state"] {
        exec(conn, &format!("{leases}:create {key}"))?;
    }
    exec(conn, &format!("{f}:create idx_jobs_admission_updated_blank"))?;
    conn.execute("UPDATE jobs SET admission_state='READY' WHERE admission_state=''", [])?;
    conn.execute("UPDATE jobs SET admission_updated_at=COALESCE(admission_updated_at, updated_at) WHERE admission_updated_at IS NULL", [])?;
    Ok(())
}

/// `Database._migrate_job_journal_schema_locked`.
fn migrate_job_journal(conn: &Connection) -> R<()> {
    let f = "database._migrate_job_journal_schema_locked";
    add_missing_columns(conn, "job_journal", columns_spec(&format!("{f}:items")))?;
    for key in ["idx_job_journal_job", "idx_job_journal_event", "idx_job_journal_event_id"] {
        exec(conn, &format!("{f}:create {key}"))?;
    }
    Ok(())
}

/// `Database._backfill_identification_state`.
fn backfill_identification_state(conn: &Connection) -> R<()> {
    for sql in [
        "UPDATE media SET identification_state='VERIFIED' WHERE identification_state IS NULL AND metadata_source IS NOT NULL \
         AND metadata_source NOT IN ('', 'none', 'suggested') AND id IN (SELECT video_id FROM metadata_suggestions WHERE status='CONFIRMED')",
        "UPDATE media SET identification_state='MATCHED' WHERE identification_state IS NULL AND metadata_source IS NOT NULL \
         AND metadata_source NOT IN ('', 'none', 'suggested')",
        "UPDATE media SET identification_state='PARTIAL' WHERE identification_state IS NULL AND metadata_source='suggested'",
        "UPDATE media SET identification_state='UNIDENTIFIED' WHERE identification_state IS NULL",
    ] {
        conn.execute(sql, [])?;
    }
    Ok(())
}
