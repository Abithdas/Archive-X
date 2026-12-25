//! Uploading the videos of a local folder to a Telegram channel without doing their work again (`engines/local_upload_bridge.py`).
//!
//! Here: `required_width`, and `carry_identity`, which after a verified upload copies what is known about the folder video onto its copy
//! in the channel (title, date, cast, studios, genres, the movie or show it is), so the channel's own scan has nothing left to identify.
//! Not yet: `seed`, which needs the local playback snapshots (`thumbnail_cache`).

use std::path::Path;

use ax_db::resource_state::{self, States};
use ax_db::rusqlite::{params, types::Value as Sql, Connection, OptionalExtension};
use ax_db::telegram_registry::R;

/// `required_width(video_width)`: the least width the upload pipeline accepts for reusable frames, 960 or the video's own width when
/// that is less (640 when the width is not known).
pub fn required_width(video_width: i64) -> i64 {
    if video_width > 0 {
        video_width.clamp(1, 960)
    } else {
        640
    }
}

/// The cast, studio and genre links: how each is read and copied (written out, so the ownership check sees every table written).
const LINKS: [(&str, &str); 3] = [
    ("SELECT performer_id FROM video_performers WHERE video_id=?", "INSERT OR IGNORE INTO video_performers(video_id,performer_id) VALUES(?,?)"),
    ("SELECT studio_id FROM video_studios WHERE video_id=?", "INSERT OR IGNORE INTO video_studios(video_id,studio_id) VALUES(?,?)"),
    ("SELECT tag_id FROM video_tags WHERE video_id=?", "INSERT OR IGNORE INTO video_tags(video_id,tag_id) VALUES(?,?)"),
];

/// `carry_identity(db, source_path, destination_media_id)`. False when the destination is not a video, or the file is not a local
/// folder's. `now` is `config.now_iso()`.
pub fn carry_identity(conn: &Connection, now: &str, source_path: &Path, destination: i64) -> R<bool> {
    if destination <= 0 {
        return Ok(false);
    }
    let real = crate::local_videos::realpath(source_path).to_string_lossy().into_owned();
    let src: Option<(i64, Sql, Sql, Option<String>)> = conn
        .query_row(
            "SELECT m.id,m.title,m.release_date,m.identification_state,m.source_channel,m.source_message_id FROM local_video_files l JOIN media m ON m.source_channel=l.channel_id AND m.source_message_id=l.message_id WHERE l.path=?",
            [&real],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((id, title, release_date, state)) = src else { return Ok(false) };
    let screen: Option<Vec<Sql>> = conn
        .query_row("SELECT title_id,season,episode,state,confidence,source,chosen,candidates,parser FROM media_screen WHERE media_id=?", [id], |r| {
            (0..9).map(|i| r.get::<_, Sql>(i)).collect()
        })
        .optional()?;
    let mut links: Vec<Vec<Sql>> = Vec::new();
    for (select, _) in LINKS {
        let mut stmt = conn.prepare(select)?;
        let found = stmt.query_map([id], |r| r.get::<_, Sql>(0))?.collect::<Result<Vec<_>, _>>()?;
        links.push(found);
    }
    let state = state.unwrap_or_default();
    let identified = state == "MATCHED" || state == "VERIFIED";
    let tx = conn.unchecked_transaction()?;
    if identified {
        tx.execute(
            "UPDATE media SET title=?,release_date=?,identification_state=?,updated_at=? WHERE id=?",
            params![title, release_date, state, now, destination],
        )?;
    }
    for ((_, insert), entities) in LINKS.iter().zip(&links) {
        for entity in entities {
            let entity = match entity {
                Sql::Integer(i) => *i,
                Sql::Real(f) => *f as i64,
                Sql::Text(t) => ax_config::pyfmt::py_int_str(t).unwrap_or(0),
                _ => 0,
            };
            tx.execute(insert, params![destination, entity])?;
        }
    }
    if let Some(s) = screen {
        tx.execute(
            "INSERT INTO media_screen(media_id,title_id,season,episode,state,confidence,source,chosen,candidates,parser,updated_at) VALUES(?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(media_id) DO UPDATE SET \
             title_id=excluded.title_id,season=excluded.season,episode=excluded.episode,state=excluded.state,confidence=excluded.confidence,source=excluded.source,chosen=excluded.chosen,candidates=excluded.candidates,parser=excluded.parser,updated_at=excluded.updated_at",
            params![destination, s[0], s[1], s[2], s[3], s[4], "local folder", s[6], s[7], s[8], now],
        )?;
    }
    tx.commit()?;
    if identified {
        // the channel's scan has nothing left to identify
        let states = States { metadata: Some("COMPLETE"), entity: Some("COMPLETE"), reason: Some("IDENTITY_FROM_LOCAL_FOLDER"), ..States::default() };
        resource_state::sync_media_state(conn, now, destination, &states)?;
    }
    Ok(true)
}
