//! Watch progress and favourites: the `watch_history` and `entity_favorites` tables. Rust is their one writer (`Change`): the front door's
//! own routes (`POST /api/play/progress`, `POST /api/entities/{kind}/{id}/favorite`) and Python's same routes, which hand their writes to
//! `ax-server tool play` whenever the front door runs (they still answer the requests the front door declines, such as a number sent as
//! text, and parse them the Python way first). This is a port of `save_play_progress` and `toggle_entity_favorite` in
//! routes_experience.py, replayed against them (`tests/play.rs`).
//!
//! Two of Python's own operations still move rows of these tables, inside their own transaction over many tables: the channel-id repair
//! (a video's history follows it to its new id) and the performer merge (the merged performer's favourite passes to the survivor). They
//! re-point rows that exist; no user action writes through them. OWNERSHIP.md lists them.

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

/// One write to the two tables.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Change {
    /// Where the player is in one video (sent every few seconds). `now` is the time stamp written, `datetime.isoformat` to the second.
    Progress { channel: String, message: i64, position: f64, duration: f64, delta: f64, now: String },
    /// Heart or un-heart a performer or studio. `entity_type` is stored as given (Python keeps the text of the route).
    Favorite { entity_type: String, table: EntityTable, entity_id: i64, now: String },
}

/// What a change did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Progress was stored; whether the video now counts as watched to the end.
    Stored { completed: bool },
    /// No video has that channel and message id: nothing was stored.
    NoVideo,
    /// The favourite mark is now on (true) or off (false).
    Favorite(bool),
    /// No performer or studio has that id: nothing was marked.
    NoEntity,
}

impl Outcome {
    /// The answer as the tool gives it (and as the Python routes read it back).
    pub fn to_json(self) -> Value {
        match self {
            Outcome::Stored { completed } => json!({"stored": true, "completed": completed}),
            Outcome::NoVideo => json!({"stored": false}),
            Outcome::Favorite(on) => json!({"found": true, "favorite": on}),
            Outcome::NoEntity => json!({"found": false}),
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

impl Change {
    /// Apply it inside the caller's transaction.
    pub fn apply(&self, c: &Connection) -> rusqlite::Result<Outcome> {
        match self {
            Change::Progress { channel, message, position, duration, delta, now } => progress(c, channel, *message, *position, *duration, *delta, now),
            Change::Favorite { entity_type, table, entity_id, now } => favorite(c, entity_type, *table, *entity_id, now),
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
