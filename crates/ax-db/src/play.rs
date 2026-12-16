//! Watch progress, favourites and timeline markers: the `watch_history`, `entity_favorites` and `scene_markers` tables, and the heart of a
//! video (the `favorite` column of `media`, whose other columns are still Python's). Rust is their one writer (`Change`): the front door's own routes (`POST /api/play/progress`, `POST /api/entities/{kind}/{id}/favorite`, adding and
//! removing a marker) and Python's same routes and the provider marker import, which hand their writes to `ax-server tool play` whenever
//! the front door runs (the routes still answer the requests the front door declines, such as a number sent as text, and parse them the
//! Python way first). This is a port of `save_play_progress`, `toggle_entity_favorite`, `create_marker` and `delete_marker` in
//! routes_experience.py and of the writes of `sync_media_markers` in metadata/providers.py, replayed against them (`tests/play.rs`).
//!
//! The marker changes also write the marker-sync rows of `provider_sync_state` (`scene_markers:<media id>`), in the same transaction as
//! the markers; the rest of that table (one row per provider call) is still Python's.
//!
//! Two of Python's own operations still move rows of these tables, inside their own transaction over many tables: the channel-id repair
//! (a video's history and markers follow it to its new id) and the performer merge (the merged performer's favourite passes to the
//! survivor). They re-point rows that exist; no user action writes through them. OWNERSHIP.md lists them.

use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{DbError, Writer};

/// The table whose row a favourite points at. A fixed set, so no name from a request reaches the SQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityTable {
    Performers,
    Studios,
}

impl EntityTable {
    fn name(self) -> &'static str {
        match self {
            EntityTable::Performers => "performers",
            EntityTable::Studios => "studios",
        }
    }
}

/// One marker of a provider, as `_tpdb_marker_rows` (and the other providers' readers) shape it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ProviderMarker {
    pub position: f64,
    pub title: String,
    pub note: String,
    pub tag: String,
    pub provider_marker_id: String,
}

/// The status of a marker sync that found nothing to import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum EmptySync {
    /// The scene was found at a provider, which has no markers for it.
    #[serde(rename = "NO_MARKERS")]
    NoMarkers,
    /// No provider knows the scene.
    #[serde(rename = "NO_TPDB_SCENE")]
    NoScene,
}

/// The provider whose name the marker-sync rows are kept under (Python writes them all under this one).
const MARKER_SYNC_PROVIDER: &str = "theporndb";

/// One write to the tables.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Change {
    /// Where the player is in one video (sent every few seconds). `now` is the time stamp written, `datetime.isoformat` to the second.
    Progress { channel: String, message: i64, position: f64, duration: f64, delta: f64, now: String },
    /// Heart or un-heart a performer or studio. `entity_type` is stored as given (Python keeps the text of the route).
    Favorite { entity_type: String, table: EntityTable, entity_id: i64, now: String },
    /// Heart or un-heart one video (`media.favorite`, flipped).
    VideoFavorite { media_id: i64 },
    /// Set the heart of several videos at once; `media_ids` are distinct and positive (the route checks them). `updated_at` is set too.
    VideoFavorites { media_ids: Vec<i64>, favorite: bool, now: String },
    /// A marker the user adds (already trimmed and cut to length, as the route does).
    MarkerAdd { media_id: i64, position: f64, title: String, note: String, tag: String, now: String },
    /// A marker the user removes. Removing a provider's marker is remembered, so the automatic repair of an empty list does not bring it back.
    MarkerRemove { media_id: i64, marker_id: i64, now: String },
    /// Markers a provider has for the video, added beside the user's own (never replacing one), and the sync noted as done.
    ProviderMarkers { media_id: i64, provider: String, markers: Vec<ProviderMarker>, now: String },
    /// A marker sync that found nothing, noted so it is not asked again.
    ProviderMarkersNone { media_id: i64, status: EmptySync, now: String },
}

/// What a change did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Progress was stored; whether the video now counts as watched to the end.
    Stored { completed: bool },
    /// No video has that channel and message id: nothing was stored.
    NoVideo,
    /// The favourite mark is now on (true) or off (false).
    Favorite(bool),
    /// No performer or studio has that id: nothing was marked.
    NoEntity,
    /// The video's heart after a flip.
    VideoFavorite(bool),
    /// The videos of a bulk change that exist (ascending; the others were not there).
    VideoFavorites(Vec<i64>),
    /// The new marker's id.
    Marker(i64),
    /// No video has that id: no marker was added.
    NoMedia,
    /// A marker change or sync note was written (a removal of a marker that is not there included).
    Done,
}

impl Outcome {
    /// The answer as the tool gives it (and as the Python routes read it back).
    pub fn to_json(&self) -> Value {
        match *self {
            Outcome::Stored { completed } => json!({"stored": true, "completed": completed}),
            Outcome::NoVideo => json!({"stored": false}),
            Outcome::Favorite(on) => json!({"found": true, "favorite": on}),
            Outcome::NoEntity => json!({"found": false}),
            Outcome::VideoFavorite(on) => json!({"found": true, "favorite": on}),
            Outcome::VideoFavorites(ref ids) => json!({"media_ids": ids}),
            Outcome::Marker(id) => json!({"found": true, "id": id}),
            Outcome::NoMedia => json!({"found": false}),
            Outcome::Done => json!({"done": true}),
        }
    }
}

fn progress(c: &Connection, channel: &str, message: i64, position: f64, duration: f64, delta: f64, now: &str) -> rusqlite::Result<Outcome> {
    let Some(media_id) = c
        .query_row("SELECT id FROM media WHERE source_channel=? AND source_message_id=?", params![channel, message], |r| r.get::<_, i64>(0))
        .optional()?
    else {
        return Ok(Outcome::NoVideo);
    };
    let existing: Option<(i64, f64)> = c
        .query_row("SELECT COALESCE(play_count,0), COALESCE(total_watch_seconds,0) FROM watch_history WHERE media_id=?", [media_id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    let (mut play_count, mut total) = existing.unwrap_or((0, 0.0));
    // A small delta is supplied every few seconds; large jumps are ignored so a seek does not inflate the watch time.
    if delta <= 20.0 {
        total += delta;
    }
    let completed = duration != 0.0 && position >= (duration - 10.0).max(0.0);
    if existing.is_none() {
        play_count = 1;
    } else if position < 5.0 && delta > 0.0 {
        play_count += 1;
    }
    c.execute(
        "INSERT INTO watch_history(media_id,position,duration,play_count,total_watch_seconds,last_played_at,completed,updated_at) VALUES(?,?,?,?,?,?,?,?) \
         ON CONFLICT(media_id) DO UPDATE SET position=excluded.position,duration=excluded.duration,play_count=excluded.play_count,\
         total_watch_seconds=excluded.total_watch_seconds,last_played_at=excluded.last_played_at,completed=excluded.completed,updated_at=excluded.updated_at",
        params![media_id, position, duration, play_count, total, now, i64::from(completed), now],
    )?;
    Ok(Outcome::Stored { completed })
}

fn favorite(c: &Connection, entity_type: &str, table: EntityTable, id: i64, now: &str) -> rusqlite::Result<Outcome> {
    let exists = c
        .query_row("SELECT 1 FROM entity_favorites WHERE entity_type=? AND entity_id=?", params![entity_type, id], |_| Ok(()))
        .optional()?
        .is_some();
    if exists {
        c.execute("DELETE FROM entity_favorites WHERE entity_type=? AND entity_id=?", params![entity_type, id])?;
        return Ok(Outcome::Favorite(false));
    }
    if c.query_row(&format!("SELECT 1 FROM {} WHERE id=?", table.name()), [id], |_| Ok(())).optional()?.is_none() {
        return Ok(Outcome::NoEntity);
    }
    c.execute("INSERT INTO entity_favorites(entity_type,entity_id,created_at) VALUES(?,?,?)", params![entity_type, id, now])?;
    Ok(Outcome::Favorite(true))
}

fn video_favorite(c: &Connection, media_id: i64) -> rusqlite::Result<Outcome> {
    let flipped = c
        .query_row("UPDATE media SET favorite = CASE WHEN favorite THEN 0 ELSE 1 END WHERE id=? RETURNING favorite", [media_id], |r| r.get::<_, Option<i64>>(0))
        .optional()?;
    Ok(match flipped {
        Some(v) => Outcome::VideoFavorite(v.unwrap_or(0) != 0),
        None => Outcome::NoMedia,
    })
}

fn video_favorites(c: &Connection, ids: &[i64], favorite: bool, now: &str) -> rusqlite::Result<Outcome> {
    if ids.is_empty() {
        return Ok(Outcome::VideoFavorites(Vec::new()));
    }
    let marks = vec!["?"; ids.len()].join(",");
    let mut valid: Vec<i64> = {
        let mut stmt = c.prepare(&format!("SELECT id FROM media WHERE id IN ({marks})"))?;
        let rows = stmt.query_map(rusqlite::params_from_iter(ids.iter()), |r| r.get::<_, i64>(0))?;
        rows.collect::<Result<_, _>>()?
    };
    // SQLite walks an IN list in key order, so Python lists the found ids ascending
    valid.sort_unstable();
    if !valid.is_empty() {
        let marks = vec!["?"; valid.len()].join(",");
        let mut args: Vec<rusqlite::types::Value> = vec![i64::from(favorite).into(), now.to_string().into()];
        args.extend(valid.iter().map(|v| (*v).into()));
        c.execute(&format!("UPDATE media SET favorite=?, updated_at=? WHERE id IN ({marks})"), rusqlite::params_from_iter(args))?;
    }
    Ok(Outcome::VideoFavorites(valid))
}

fn marker_add(c: &Connection, media_id: i64, position: f64, title: &str, note: &str, tag: &str, now: &str) -> rusqlite::Result<Outcome> {
    if c.query_row("SELECT 1 FROM media WHERE id=?", [media_id], |_| Ok(())).optional()?.is_none() {
        return Ok(Outcome::NoMedia);
    }
    c.execute(
        "INSERT INTO scene_markers(media_id,position,title,note,tag,created_at,updated_at) VALUES(?,?,?,?,?,?,?)",
        params![media_id, position, title, note, tag, now, now],
    )?;
    Ok(Outcome::Marker(c.last_insert_rowid()))
}

fn marker_remove(c: &Connection, media_id: i64, marker_id: i64, now: &str) -> rusqlite::Result<Outcome> {
    let source: Option<Option<String>> = c.query_row("SELECT source FROM scene_markers WHERE id=? AND media_id=?", params![marker_id, media_id], |r| r.get(0)).optional()?;
    c.execute("DELETE FROM scene_markers WHERE id=? AND media_id=?", params![marker_id, media_id])?;
    // str(source or 'local').casefold() == 'provider'
    if let Some(source) = source {
        if source.as_deref().filter(|s| !s.is_empty()).unwrap_or("local").to_lowercase() == "provider" {
            c.execute(
                "INSERT INTO provider_sync_state(provider,entity_type,last_sync_at,status,error,request_count,updated_at) VALUES(?,?,?,?,?,?,?) \
                 ON CONFLICT(provider,entity_type) DO UPDATE SET status=excluded.status,error=excluded.error,updated_at=excluded.updated_at",
                params![
                    MARKER_SYNC_PROVIDER,
                    format!("scene_markers:{media_id}"),
                    now,
                    "USER_MODIFIED",
                    "Provider markers were manually removed; use explicit refresh to re-import them.",
                    0,
                    now
                ],
            )?;
        }
    }
    Ok(Outcome::Done)
}

fn sync_noted(c: &Connection, media_id: i64, status: &str, now: &str) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO provider_sync_state(provider,entity_type,last_sync_at,status,error,request_count,updated_at) VALUES(?,?,?,?,?,?,?) \
         ON CONFLICT(provider,entity_type) DO UPDATE SET last_sync_at=excluded.last_sync_at,status=excluded.status,error=excluded.error,\
         request_count=provider_sync_state.request_count+1,updated_at=excluded.updated_at",
        params![MARKER_SYNC_PROVIDER, format!("scene_markers:{media_id}"), now, status, "", 1, now],
    )?;
    Ok(())
}

fn provider_markers(c: &Connection, media_id: i64, provider: &str, markers: &[ProviderMarker], now: &str) -> rusqlite::Result<Outcome> {
    // Additive and idempotent: a marker already imported (the same provider id) is left as it is, and the user's own are never touched.
    for m in markers {
        c.execute(
            "INSERT OR IGNORE INTO scene_markers(media_id,position,title,note,tag,source,provider,provider_marker_id,created_at,updated_at) \
             VALUES(?,?,?,?,?,?,?,?,?,?)",
            params![media_id, m.position, m.title, m.note, m.tag, "provider", provider, m.provider_marker_id, now, now],
        )?;
    }
    sync_noted(c, media_id, "SYNCED", now)?;
    Ok(Outcome::Done)
}

impl Change {
    /// Apply it inside the caller's transaction.
    pub fn apply(&self, c: &Connection) -> rusqlite::Result<Outcome> {
        match self {
            Change::Progress { channel, message, position, duration, delta, now } => progress(c, channel, *message, *position, *duration, *delta, now),
            Change::Favorite { entity_type, table, entity_id, now } => favorite(c, entity_type, *table, *entity_id, now),
            Change::VideoFavorite { media_id } => video_favorite(c, *media_id),
            Change::VideoFavorites { media_ids, favorite, now } => video_favorites(c, media_ids, *favorite, now),
            Change::MarkerAdd { media_id, position, title, note, tag, now } => marker_add(c, *media_id, *position, title, note, tag, now),
            Change::MarkerRemove { media_id, marker_id, now } => marker_remove(c, *media_id, *marker_id, now),
            Change::ProviderMarkers { media_id, provider, markers, now } => provider_markers(c, *media_id, provider, markers, now),
            Change::ProviderMarkersNone { media_id, status, now } => {
                let status = match status {
                    EmptySync::NoMarkers => "NO_MARKERS",
                    EmptySync::NoScene => "NO_TPDB_SCENE",
                };
                sync_noted(c, *media_id, status, now)?;
                Ok(Outcome::Done)
            }
        }
    }

    /// Apply it on its own connection, in one `BEGIN IMMEDIATE` transaction (for `ax-server tool play`, which has no runtime).
    pub fn apply_to(&self, db: &std::path::Path) -> Result<Outcome, DbError> {
        let mut c = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)
            .map_err(|e| DbError::Open(format!("{}: {e}", db.display())))?;
        c.busy_timeout(crate::BUSY_TIMEOUT)?;
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let out = self.apply(&tx)?;
        tx.commit()?;
        Ok(out)
    }
}

impl Writer {
    /// Apply one change through the app's write connection.
    pub async fn play(&self, change: Change) -> Result<Outcome, DbError> {
        self.write(move |c| change.apply(c)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_reads_the_way_python_sends_it() {
        let c: Change = serde_json::from_value(json!({"op": "favorite", "entity_type": "Performer", "table": "performers", "entity_id": 3, "now": "t"})).unwrap();
        assert_eq!(c, Change::Favorite { entity_type: "Performer".into(), table: EntityTable::Performers, entity_id: 3, now: "t".into() });
        // A table outside the fixed set is refused before any SQL is built.
        assert!(serde_json::from_value::<Change>(json!({"op": "favorite", "entity_type": "x", "table": "media; --", "entity_id": 3, "now": "t"})).is_err());
    }
}
