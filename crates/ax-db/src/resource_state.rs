//! A video's readiness record (`core/resource_registry.py`: `sync_media_state` and `sync_message_state`): the states of its catalogue,
//! metadata, fingerprint, snapshot, people and provider work in `resource_state`, a `resource_events` entry for each decision with a
//! reason, and the Telegram registry's PREPARED mark once the video is ready.
//!
//! Python's `ensure_resource_tables`, which `sync_media_state` calls first, also adds the missing `resource_state` rows of every other
//! video; that sweep belongs to the opening of the database (`ax_db::upgrade`) and is not repeated here. The row of the video itself is
//! added when it is missing, as Python does.

use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::telegram_registry::{self, R};

/// The states to set (`None`: left as they are), in Python's order.
#[derive(Debug, Clone, Default)]
pub struct States<'a> {
    pub catalogue: Option<&'a str>,
    pub metadata: Option<&'a str>,
    pub fingerprint: Option<&'a str>,
    pub snapshot: Option<&'a str>,
    pub entity: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub reason: Option<&'a str>,
    pub external_access: Option<&'a str>,
    /// both revision counters up by one
    pub bump_revision: bool,
}

/// `sync_media_state(db, media_id, ...)`. `now` is `config.now_iso()`. A failure of the registry's PREPARED mark is not the caller's:
/// Python logs it and carries on, and so is it left here.
pub fn sync_media_state(conn: &Connection, now: &str, media_id: i64, states: &States) -> R<()> {
    let fields = [
        ("catalogue_state", states.catalogue),
        ("metadata_state", states.metadata),
        ("fingerprint_state", states.fingerprint),
        ("snapshot_state", states.snapshot),
        ("entity_state", states.entity),
        ("provider_state", states.provider),
    ];
    let mut sets: Vec<String> = Vec::new();
    let mut vals: Vec<Option<String>> = Vec::new();
    for (column, value) in fields {
        if let Some(v) = value {
            sets.push(format!("{column}=?"));
            vals.push(Some(v.to_string()));
        }
    }
    if states.bump_revision {
        sets.push("content_revision=content_revision + 1".into());
        sets.push("metadata_revision=metadata_revision + 1".into());
    }
    sets.extend(["last_reason=?".into(), "last_external_access=?".into(), "updated_at=?".into()]);
    vals.extend([states.reason.map(str::to_string), states.external_access.map(str::to_string), Some(now.to_string())]);
    let tx = conn.unchecked_transaction()?;
    tx.execute("INSERT OR IGNORE INTO resource_state(media_id,updated_at) VALUES(?,?)", params![media_id, now])?;
    let mut all: Vec<rusqlite::types::Value> = vals.into_iter().map(|v| v.map_or(rusqlite::types::Value::Null, rusqlite::types::Value::Text)).collect();
    all.push(rusqlite::types::Value::Integer(media_id));
    tx.execute(&format!("UPDATE resource_state SET {} WHERE media_id=?", sets.join(", ")), params_from_iter(all))?;
    if let Some(reason) = states.reason.filter(|r| !r.is_empty()) {
        tx.execute(
            "INSERT INTO resource_events(media_id,event_type,reason,detail,created_at) VALUES(?,?,?,?,?)",
            params![media_id, "RESOURCE_DECISION", reason, states.external_access.unwrap_or(""), now],
        )?;
    }
    tx.commit()?;
    // the Telegram registry's PREPARED bit follows the local readiness record (bookkeeping only; never downloads)
    let _ = mark_prepared_when_ready(conn, now, media_id);
    Ok(())
}

fn mark_prepared_when_ready(conn: &Connection, now: &str, media_id: i64) -> R<()> {
    type Media = (Option<String>, Option<i64>, Option<String>, Option<String>);
    let media: Option<Media> = conn
        .query_row("SELECT source_channel,source_message_id,oshash,video_phash FROM media WHERE id=?", [media_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()?;
    let ready = conn
        .query_row(
            "SELECT 1 FROM resource_state rs WHERE rs.media_id=? AND rs.metadata_state='COMPLETE' \
             AND rs.entity_state='COMPLETE' AND rs.snapshot_state='READY' \
             AND EXISTS(SELECT 1 FROM asset_registry ar WHERE ar.media_id=rs.media_id \
             AND ar.asset_type='PLAYBACK_REPRESENTATIVE' AND ar.state='READY') LIMIT 1",
            [media_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    let Some((channel, message, oshash, phash)) = media else { return Ok(()) };
    let channel = channel.unwrap_or_default();
    let digits = channel.trim_start_matches('-');
    let message = message.unwrap_or(0);
    if ready && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) && message > 0 {
        let prepared: Map<String, Value> = json!({"readiness_source": "resource_state", "media_id": media_id}).as_object().cloned().unwrap();
        telegram_registry::mark_prepared(conn, now, &channel, message, Some(&prepared), &oshash.unwrap_or_default(), &phash.unwrap_or_default())?;
    }
    Ok(())
}

/// `sync_message_state(db, channel_id, message_id, ...)`: the same for a catalogued Telegram message (nothing when it is not catalogued).
/// Python logs a failure instead of raising it; here it is the caller's to log.
pub fn sync_message_state(conn: &Connection, now: &str, channel: &str, message: i64, states: &States) -> R<()> {
    let id: Option<i64> = conn.query_row("SELECT id FROM media WHERE source_channel=? AND source_message_id=?", params![channel, message], |r| r.get(0)).optional()?;
    match id {
        Some(id) => sync_media_state(conn, now, id, states),
        None => Ok(()),
    }
}
