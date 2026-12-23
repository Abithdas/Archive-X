//! `Database._repair_legacy_catalogue_ids` and `Database._migrate_secret_settings`.
//!
//! Early builds keyed some rows on a channel's raw positive id (`1234`) instead of the id the library uses (`-1001234`): the two repairs
//! that move them are in [`super::channels`]; this runs them the way the opening does, with the "done" marker of the channel set.

use std::collections::BTreeSet;

use ax_config::constants::SECRET_KEYS;
use ax_config::pyfmt::py_strip;
use rusqlite::types::Value;
use rusqlite::{params_from_iter, Connection};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};

use super::channels::{self, Stats};
use super::frames::Files;
use super::py::{self, rows};
use super::{has_table, log_event, table_columns, Context, UpgradeError, R};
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
        let id = py_strip(&py::text_or_empty(row.get("telegram_id"))?).to_string();
        channels::check_ascii_digits(&id)?;
        out.insert(id);
    }
    Ok(out.into_iter().collect())
}

const REKEY_MARKER: &str = "legacy_channel_rekey_clean_v1";

/// `Database._repair_legacy_catalogue_ids`: the peer-id repair (every opening), then the rekey of each `-100` channel when the channel set
/// changed since the last clean pass or a video is still under a raw id, then the removal of the pictures early scans took for videos
/// (`*.jpg.mp4`).
pub fn repair_legacy_catalogue_ids(conn: &Connection, ctx: &Context, files: &mut Files) -> R<()> {
    channels::repair_peer_ids(conn, &ctx.player_cache_dir, files)?;
    let ids = channel_ids(conn)?;
    let raws: Vec<&str> = ids.iter().filter_map(|c| c.strip_prefix("-100").filter(|r| digits(r))).collect();
    let marker = format!("{:x}", Sha256::digest(ids.join(",").as_bytes()));
    let legacy_present = !raws.is_empty()
        && conn
            .prepare(&format!("SELECT 1 FROM media WHERE source_channel IN ({}) LIMIT 1", vec!["?"; raws.len()].join(",")))?
            .exists(params_from_iter(&raws))?;
    let skip = raws.is_empty() || (!legacy_present && py::json_text_or_empty(&settings::get(conn, &ctx.stores, REKEY_MARKER, Json::Null)?) == marker);
    if !skip && !ids.is_empty() {
        for canonical in &ids {
            let Some(raw) = canonical.strip_prefix("-100").filter(|r| digits(r)) else { continue };
            let mut stats = Stats::default();
            channels::rekey_legacy_channel_rows(conn, raw, canonical, &ctx.player_cache_dir, files, &mut stats)?;
            stats.add("cache_paths_rekeyed", rewrite_cache_paths(conn, &ctx.stores, raw, canonical)?);
            if stats.changed() {
                log_event(conn, "INFO", &channels::log_line(raw, canonical, &stats))?;
            }
        }
        settings::set(conn, &ctx.stores, REKEY_MARKER, &Json::String(marker))?;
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

/// `telegram_identity_migration._rewrite_cache_paths` (the last part of `rekey_legacy_channel_rows`): stored preview and asset paths with
/// the raw id as a folder name get the marked id instead, once per channel. Returns the number of paths rewritten.
fn rewrite_cache_paths(conn: &Connection, stores: &Stores, raw: &str, marked: &str) -> R<i64> {
    let done_key = format!("cache_paths_rewritten_v1_{raw}_{marked}");
    if py::json_text_or_empty(&settings::get(conn, stores, &done_key, Json::Null)?) == "1" {
        return Ok(0);
    }
    let mut rewritten = 0;
    let (a, b) = ((format!("/{raw}/"), format!("/{marked}/")), (format!("\\{raw}\\"), format!("\\{marked}\\")));
    for table in ["timeline_preview_cache", "asset_registry"] {
        if !has_table(conn, table)? {
            continue;
        }
        let have = table_columns(conn, table)?;
        for column in ["path", "frames_path"].into_iter().filter(|c| have.iter().any(|h| h == c)) {
            rewritten += conn.execute(
                &format!("UPDATE \"{table}\" SET \"{column}\"=REPLACE(REPLACE(\"{column}\", ?, ?), ?, ?) WHERE \"{column}\" LIKE ? OR \"{column}\" LIKE ?"),
                rusqlite::params![a.0, a.1, b.0, b.1, format!("%{}%", a.0), format!("%{}%", b.0)],
            )?;
        }
    }
    settings::set(conn, stores, &done_key, &Json::String("1".into()))?;
    Ok(rewritten as i64)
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
