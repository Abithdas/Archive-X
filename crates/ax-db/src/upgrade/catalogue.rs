//! `Database._repair_legacy_catalogue_ids` and `Database._migrate_secret_settings`.
//!
//! Early builds keyed some rows on a channel's raw positive id (`1234`) instead of the id the library uses (`-1001234`).
//! `repair_legacy_channel_peer_ids` and `rekey_legacy_channel_rows` move such rows, and the preview frames on disk, to the right id. Those two
//! are not ported yet: [`refuse_unported`] finds a database (or cache folder) that still holds such a row before anything is written, and
//! the upgrade is then left to Python. A database without one gets what those repairs leave behind on it: only the "done" marker.

use std::collections::BTreeSet;

use ax_config::constants::SECRET_KEYS;
use ax_config::pyfmt::py_strip;
use rusqlite::types::Value;
use rusqlite::{params_from_iter, Connection};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};

use super::py::{self, rows};
use super::{has_table, table_columns, UpgradeError, Context, R};
use crate::settings::{self, Stores};

fn digits(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())
}

/// The channel ids the library knows (`SELECT DISTINCT telegram_id FROM channels ...`, each `str(...).strip()`), sorted.
fn channel_ids(conn: &Connection) -> R<Vec<String>> {
    if !has_table(conn, "channels")? || !table_columns(conn, "channels")?.iter().any(|c| c == "telegram_id") {
        return Ok(Vec::new());
    }
    let mut out = BTreeSet::new();
    for row in rows(conn, "SELECT DISTINCT telegram_id FROM channels WHERE COALESCE(telegram_id,'')<>''", [])? {
        out.insert(py_strip(&py::text_or_empty(row.get("telegram_id"))?).to_string());
    }
    Ok(out.into_iter().collect())
}

/// The raw ids the two repairs look for: `1234` for `-1001234` (both) and for `-1234` (the peer-id repair).
fn raw_ids(ids: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for id in ids {
        let raw = match id.strip_prefix("-100").filter(|r| digits(r)) {
            Some(r) => r,
            None => match id.strip_prefix('-').filter(|r| digits(r)) {
                Some(r) => r,
                None => continue,
            },
        };
        if !out.iter().any(|o| o == raw) {
            out.push(raw.to_string());
        }
    }
    out
}

/// Whether `table.column` holds `value` (as text), when both exist.
fn holds(conn: &Connection, table: &str, column: &str, value: &str) -> R<bool> {
    if !has_table(conn, table)? || !table_columns(conn, table)?.iter().any(|c| c == column) {
        return Ok(false);
    }
    let found: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM (SELECT 1 FROM \"{table}\" WHERE CAST(\"{column}\" AS TEXT)=? LIMIT 1)"), [value], |r| r.get(0))?;
    Ok(found > 0)
}

fn holds_prefix(conn: &Connection, table: &str, column: &str, prefix: &str) -> R<bool> {
    if !has_table(conn, table)? || !table_columns(conn, table)?.iter().any(|c| c == column) {
        return Ok(false);
    }
    let found: i64 =
        conn.query_row(&format!("SELECT COUNT(*) FROM (SELECT 1 FROM \"{table}\" WHERE substr(CAST(\"{column}\" AS TEXT),1,?)=? LIMIT 1)"), rusqlite::params![prefix.chars().count() as i64, prefix], |r| r.get(0))?;
    Ok(found > 0)
}

/// Refuse a database that one of the raw-id repairs would change: a row keyed on a raw channel id, or its preview frames folder.
pub fn refuse_unported(conn: &Connection, ctx: &Context) -> R<()> {
    for raw in raw_ids(&channel_ids(conn)?) {
        let keyed = [
            ("media", "source_channel"),
            ("thumbnail_cache", "source_channel"),
            ("timeline_preview_cache", "source_channel"),
            ("media_probe", "source_channel"),
            ("telegram_document_locations", "channel_id"),
            ("telegram_channel_registry_state", "channel_id"),
            ("scan_checkpoints", "channel_id"),
            ("channels", "telegram_id"),
            ("archive_x_deliveries", "destination_channel"),
            ("transfer_locations", "destination_channel"),
            ("automation_delivery_fingerprints", "destination_channel"),
            ("automation_items", "destination_channel"),
            ("settings", "key"),
        ];
        let mut found = false;
        for (table, column) in keyed {
            let value = if table == "settings" { format!("inventory_highwater_v1_{raw}") } else { raw.clone() };
            found = found || holds(conn, table, column, &value)?;
        }
        found = found
            || holds_prefix(conn, "asset_registry", "entity_id", &format!("{raw}:"))?
            || holds_prefix(conn, "telegram_document_registry", "registry_key", &format!("legacy:{raw}:"))?
            || ctx.player_cache_dir.join("preview_frames").join(&raw).exists();
        if found {
            return Err(UpgradeError::NotPorted(format!("rows or preview frames keyed on the raw channel id {raw}")));
        }
    }
    Ok(())
}

const REKEY_MARKER: &str = "legacy_channel_rekey_clean_v1";

/// `Database._repair_legacy_catalogue_ids` on a database [`refuse_unported`] let through: the raw-id repairs find nothing, so what is left
/// is the "done" marker of the channel set, and the removal of the pictures early scans took for videos (`*.jpg.mp4`).
pub fn repair_legacy_catalogue_ids(conn: &Connection, stores: &Stores) -> R<()> {
    let ids = channel_ids(conn)?;
    let raws: Vec<&str> = ids.iter().filter_map(|c| c.strip_prefix("-100").filter(|r| digits(r))).collect();
    let marker = format!("{:x}", Sha256::digest(ids.join(",").as_bytes()));
    if !raws.is_empty() {
        let stored = settings::get(conn, stores, REKEY_MARKER, Json::Null)?;
        let stored = py::json_text_or_empty(&stored);
        if stored != marker && !ids.is_empty() {
            for canonical in &ids {
                if let Some(raw) = canonical.strip_prefix("-100").filter(|r| digits(r)) {
                    rewrite_cache_paths(conn, stores, raw, canonical)?;
                }
            }
            settings::set(conn, stores, REKEY_MARKER, &Json::String(marker))?;
        }
    }
    let bad: Vec<i64> = rows(
        conn,
        "SELECT id,source_channel,source_message_id FROM media WHERE lower(filename) LIKE '%.jpg.mp4' OR lower(filename) LIKE '%.jpeg.mp4' \
         OR lower(filename) LIKE '%.png.mp4' OR lower(filename) LIKE '%.webp.mp4'",
        [],
    )?
    .iter()
    .map(|r| py::int(r.get("id")))
    .collect::<R<_>>()?;
    for chunk in bad.chunks(500) {
        let ph = vec!["?"; chunk.len()].join(",");
        for table in ["video_performers", "video_studios", "video_tags"] {
            conn.execute(&format!("DELETE FROM {table} WHERE video_id IN ({ph})"), params_from_iter(chunk))?;
        }
        conn.execute(&format!("DELETE FROM media WHERE id IN ({ph})"), params_from_iter(chunk))?;
    }
    Ok(())
}

/// `telegram_identity_migration._rewrite_cache_paths` (the last part of `rekey_legacy_channel_rows`, which runs whatever the database holds):
/// stored preview and asset paths with the raw id as a folder name get the marked id instead, once per channel.
fn rewrite_cache_paths(conn: &Connection, stores: &Stores, raw: &str, marked: &str) -> R<()> {
    let done_key = format!("cache_paths_rewritten_v1_{raw}_{marked}");
    if py::json_text_or_empty(&settings::get(conn, stores, &done_key, Json::Null)?) == "1" {
        return Ok(());
    }
    let (a, b) = ((format!("/{raw}/"), format!("/{marked}/")), (format!("\\{raw}\\"), format!("\\{marked}\\")));
    for table in ["timeline_preview_cache", "asset_registry"] {
        if !has_table(conn, table)? {
            continue;
        }
        let have = table_columns(conn, table)?;
        for column in ["path", "frames_path"].into_iter().filter(|c| have.iter().any(|h| h == c)) {
            conn.execute(
                &format!("UPDATE \"{table}\" SET \"{column}\"=REPLACE(REPLACE(\"{column}\", ?, ?), ?, ?) WHERE \"{column}\" LIKE ? OR \"{column}\" LIKE ?"),
                rusqlite::params![a.0, a.1, b.0, b.1, format!("%{}%", a.0), format!("%{}%", b.0)],
            )?;
        }
    }
    settings::set(conn, stores, &done_key, &Json::String("1".into()))?;
    Ok(())
}

/// `Database._migrate_secret_settings`: secret settings an old version kept in the table move to the sealed secrets file (unless it holds
/// one already), and their rows are removed.
pub fn migrate_secret_settings(conn: &Connection, stores: &Stores) -> R<()> {
    let mut keys: Vec<&str> = SECRET_KEYS.to_vec();
    keys.sort_unstable();
    let found = rows(conn, &format!("SELECT key,value FROM settings WHERE key IN ({})", vec!["?"; keys.len()].join(",")), params_from_iter(&keys))?;
    if found.is_empty() {
        return Ok(());
    }
    for row in &found {
        let key = py::text(row.get("key"))?;
        let value = match row.get("value") {
            Value::Text(s) => serde_json::from_str::<Json>(s).unwrap_or_else(|_| Json::String(s.clone())),
            Value::Blob(_) => return Err(UpgradeError::Data("a secret setting holds binary data".into())),
            other => py::json(other).ok_or_else(|| UpgradeError::Data("a secret setting holds a number JSON cannot write".into()))?,
        };
        let empty = |v: &Json| v.is_null() || v.as_str() == Some("");
        if !empty(&value) && empty(&stores.secrets.get(&key, Json::Null).map_err(settings::SettingsError::from)?) {
            stores.secrets.set(&key, value).map_err(settings::SettingsError::from)?;
        }
    }
    for row in &found {
        conn.execute("DELETE FROM settings WHERE key=?", [row.get("key")])?;
    }
    Ok(())
}
