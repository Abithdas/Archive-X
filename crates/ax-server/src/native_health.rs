//! Management reads of the Operations and People pages answered by the front door (Phase 2 of docs/rust-migration-plan.md, remaining
//! read routes, batch 2):
//!
//! - `GET /api/performer-gender/missing` (routes_entities.py, `gender_repair.missing_gender_count`): how many performers have no gender;
//! - `GET /api/operations/library-health` (routes_system.py, `library_health.diagnose`): missing snapshots and preview files, empty
//!   artwork cache rows and stale jobs.
//!
//! Neither prefix is on Python's content-filtered list (app.py `ContentFilterMiddleware.CONTENT`), so Python reads the real tables and counts
//! both modes; the front door reads `main.` for the same answer. The health report's lists name items, so they hold only the current SFW /
//! NSFW mode's preview rows (a channel the library does not know counts as NSFW, as in the mode's views) and jobs. Which mode a job belongs
//! to is `core/job_mode.py`'s reading of its channels and details, not ported yet: while any stale job exists, Python answers.
//!
//! Input Python would read differently goes to Python, so its answer (or its 400) is the one shown: a number `int()` takes in another
//! spelling, a repeated query name, and a stored preview path that is not absolute (Python resolves it against its own working folder) or a
//! value of an unusual type.

use std::path::{Path, PathBuf};

use ax_db::rusqlite::types::Value as Sql;
use hyper::{HeaderMap, Response};
use serde_json::{json, Map, Value};

use crate::native::{query_params, Native};
use crate::native_mapping::plain_int;
use crate::native_play::now_iso;
use crate::proxy::Body;

/// `max(lo, min(hi, int(value or default)))`; `None` when Python's `int()` would read the text differently (or refuse it).
fn clamped(q: &std::collections::HashMap<String, String>, name: &str, default: i64, lo: i64, hi: i64) -> Option<i64> {
    let n = match q.get(name).map(String::as_str).unwrap_or("") {
        "" => default,
        s => plain_int(s)?,
    };
    Some(n.clamp(lo, hi))
}

/// `library_health_report`'s inputs: (limit, stale_job_hours).
pub(crate) fn health_args(query: Option<&str>) -> Option<(i64, i64)> {
    let q = query_params(query)?;
    Some((clamped(&q, "limit", 100, 1, 1000)?, clamped(&q, "stale_job_hours", 24, 1, 720)?))
}

struct Preview {
    channel: String,
    message: i64,
    path: String,
    frames_path: String,
    frame_count: i64,
}

/// `str(x)` for a channel id, `None` for a type whose spelling only Python knows.
fn text_or_int(v: Sql) -> Option<String> {
    match v {
        Sql::Text(s) => Some(s),
        Sql::Integer(i) => Some(i.to_string()),
        _ => None,
    }
}

/// `str(x or "")`.
fn text_or_empty(v: Sql) -> Option<String> {
    match v {
        Sql::Null => Some(String::new()),
        Sql::Text(s) => Some(s),
        _ => None,
    }
}

/// `pathlib.Path(value)`: repeated separators, `.` parts and a final separator dropped. A relative path is Python's to resolve.
fn py_path(value: &str) -> Option<PathBuf> {
    let p = Path::new(value);
    p.is_absolute().then(|| p.components().collect())
}

/// `_file_ready`: a file (links followed) of more than 4096 bytes.
fn file_ready(p: &Path) -> bool {
    std::fs::metadata(p).map(|m| m.is_file() && m.len() > 4096).unwrap_or(false)
}

/// `_frames_ready`: a folder with at least 36 entries named `frame_*.jpg` (without regard to case on Windows, as pathlib's glob).
fn frames_ready(p: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(p) else { return false };
    let mut n = 0;
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let name = if cfg!(windows) { name.to_lowercase() } else { name };
        if name.starts_with("frame_") && name.ends_with(".jpg") {
            n += 1;
            if n >= 36 {
                return true;
            }
        }
    }
    false
}

struct Read {
    active: i64,
    missing_snapshots: i64,
    previews: Vec<Preview>,
    empty_blobs: i64,
    artwork: Vec<(&'static str, i64)>,
}

fn read(c: &ax_db::rusqlite::Connection, limit: i64, stale_hours: i64) -> ax_db::rusqlite::Result<Option<Read>> {
    let count = |sql: &str| c.query_row(sql, [], |r| r.get::<_, Option<i64>>(0)).map(|n| n.unwrap_or(0));
    // whole-library counts, as Python's (allowed in crates/ax-db/tests/hot_query_plans.rs)
    let active = count("SELECT COUNT(*) FROM main.media m WHERE COALESCE(m.status,'') <> 'SOURCE_DELETED'")?;
    let missing_snapshots = count(
        "SELECT COUNT(*) FROM main.media m LEFT JOIN main.thumbnail_cache t ON t.source_channel=m.source_channel AND t.video_message_id=m.source_message_id \
         AND t.source='playback-snapshot' WHERE COALESCE(m.status,'') <> 'SOURCE_DELETED' AND (t.video_message_id IS NULL OR t.data IS NULL OR length(t.data)=0)",
    )?;
    // a stale job: only Python can tell which mode it belongs to
    let stale = count(&format!(
        "SELECT COUNT(*) FROM main.jobs WHERE status IN ('RUNNING','PAUSING','PAUSED','CANCEL_REQUESTED','INTERRUPTED','RECOVERING') \
         AND julianday(updated_at) < julianday('now', '-{stale_hours} hours')"
    ))?;
    if stale != 0 {
        return Ok(None);
    }
    let mode = if ax_db::content_guard::nsfw(c)? { "nsfw" } else { "sfw" };
    let mut stmt = c.prepare(
        "SELECT source_channel,video_message_id,path,frames_path,frame_count,status FROM main.timeline_preview_cache WHERE status='READY' \
         AND (source_channel IN (SELECT telegram_id FROM main.channels WHERE COALESCE(content_rating,'nsfw')=?1) \
         OR (?1='nsfw' AND NOT EXISTS (SELECT 1 FROM main.channels oc WHERE oc.telegram_id=source_channel))) ORDER BY updated_at DESC LIMIT ?2",
    )?;
    let raw = stmt.query_map(ax_db::rusqlite::params![mode, limit * 5], |r| {
        Ok((r.get::<_, Sql>(0)?, r.get::<_, Sql>(1)?, r.get::<_, Sql>(2)?, r.get::<_, Sql>(3)?, r.get::<_, Sql>(4)?))
    })?;
    let mut previews = Vec::new();
    for row in raw {
        let (channel, message, path, frames, frame_count) = row?;
        let (Some(channel), Sql::Integer(message), Some(path), Some(frames_path)) = (text_or_int(channel), message, text_or_empty(path), text_or_empty(frames)) else {
            return Ok(None);
        };
        let frame_count = match frame_count {
            Sql::Null => 0,
            Sql::Integer(i) => i,
            _ => return Ok(None),
        };
        previews.push(Preview { channel, message, path, frames_path, frame_count });
    }
    let empty_blobs = count("SELECT COUNT(*) FROM main.thumbnail_cache WHERE source='playback-snapshot' AND (data IS NULL OR length(data)=0)")?;
    let mut artwork = Vec::new();
    for table in ["performer_image_cache", "studio_image_cache"] {
        artwork.push((table, count(&format!("SELECT COUNT(*) FROM main.{table} WHERE COALESCE(url,'')<>'' AND (data IS NULL OR length(data)=0)"))?));
    }
    Ok(Some(Read { active, missing_snapshots, previews, empty_blobs, artwork }))
}

/// The preview rows whose sheet or frames are missing (at most `limit`), as `diagnose` lists them; `None`: a path only Python can resolve.
fn missing_previews(previews: &[Preview], limit: usize) -> Option<Vec<Value>> {
    let mut out = Vec::new();
    for p in previews {
        let sheet_ok = !p.path.is_empty() && file_ready(&py_path(&p.path)?);
        let frames_ok = !p.frames_path.is_empty() && frames_ready(&py_path(&p.frames_path)?);
        if !sheet_ok || !frames_ok {
            out.push(json!({
                "channel_id": p.channel,
                "message_id": p.message,
                "sheet_missing": !sheet_ok,
                "frames_missing_or_incomplete": !frames_ok,
                "frame_count_recorded": p.frame_count,
            }));
            if out.len() >= limit {
                break;
            }
        }
    }
    Some(out)
}

/// `diagnose`'s answer, keys in Python's order.
fn report(r: Read, missing: Vec<Value>) -> Value {
    let mut findings = Vec::new();
    if r.missing_snapshots != 0 {
        findings.push(json!({"code": "SNAPSHOT_CACHE_MISSING", "severity": "warning", "count": r.missing_snapshots,
            "message": "Active media items missing an Archive X representative snapshot."}));
    }
    if r.empty_blobs != 0 {
        findings.push(json!({"code": "SNAPSHOT_CACHE_EMPTY", "severity": "error", "count": r.empty_blobs,
            "message": "Snapshot cache rows exist but contain no image bytes."}));
    }
    if !missing.is_empty() {
        findings.push(json!({"code": "PREVIEW_FILES_MISSING", "severity": "warning", "count": missing.len(),
            "message": "Ready preview manifest entries have missing or incomplete local files."}));
    }
    for (table, count) in &r.artwork {
        if *count != 0 {
            findings.push(json!({"code": "ARTWORK_CACHE_BYTES_MISSING", "severity": "warning", "count": count, "table": table,
                "message": "Artwork cache has a URL but no cached bytes; local artwork recovery may be possible."}));
        }
    }
    let artwork: Map<String, Value> = r.artwork.iter().map(|(t, n)| (t.to_string(), json!(n))).collect();
    json!({
        "schema": 1,
        "checked_at": now_iso(),
        "summary": {
            "active_media": r.active,
            "missing_snapshot_cache": r.missing_snapshots,
            "empty_snapshot_blobs": r.empty_blobs,
            "ready_preview_rows_checked": r.previews.len(),
            "missing_preview_files": missing.len(),
            "artwork_cache_missing_bytes": artwork,
            "stale_jobs": 0,
            "finding_count": findings.len(),
        },
        "findings": findings,
        "details": {
            "missing_preview_files": missing,
            "stale_jobs": [],
        },
        "repair_policy": "Only local artwork cache recovery is automatic; no Telegram message/channel is modified.",
    })
}

impl Native {
    pub(crate) async fn performer_gender_missing(&self, request: &HeaderMap) -> Option<Response<Body>> {
        let read = self
            .db
            .read(|c| c.query_row("SELECT COUNT(*) FROM main.performers WHERE COALESCE(gender,'')='' AND lower(trim(name))<>'unknown performer'", [], |r| r.get::<_, i64>(0)))
            .await;
        self.reply(read.map(|n| json!({"ok": true, "count": n})), request, "missing genders")
    }

    pub(crate) async fn library_health(&self, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let (limit, stale_hours) = health_args(query)?;
        let read = match self.db.read(move |c| read(c, limit, stale_hours)).await {
            Ok(Some(r)) => r,
            Ok(None) => return None,
            Err(e) => return self.reply(Err(e), request, "library health"),
        };
        // the file checks off the async threads, as Python runs diagnose in a worker thread
        let (read, missing) = tokio::task::spawn_blocking(move || {
            let missing = missing_previews(&read.previews, limit as usize);
            (read, missing)
        })
        .await
        .ok()?;
        let missing = missing?;
        self.reply(Ok(report(read, missing)), request, "library health")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_like_python() {
        assert_eq!(health_args(None), Some((100, 24)));
        assert_eq!(health_args(Some("limit=&stale_job_hours=")), Some((100, 24)), "an empty value is the default (`or`)");
        assert_eq!(health_args(Some("limit=0&stale_job_hours=-5")), Some((1, 1)));
        assert_eq!(health_args(Some("limit=5000&stale_job_hours=9999")), Some((1000, 720)));
        assert_eq!(health_args(Some("limit=abc")), None, "Python's 400");
        assert_eq!(health_args(Some("limit=+5")), None, "int() takes it; Python answers");
        assert_eq!(health_args(Some("limit=1_0")), None);
        assert_eq!(health_args(Some("limit=5&limit=6")), None, "repeated");
        assert_eq!(health_args(Some("limit=99999999999999999999")), None);
    }

    #[test]
    fn paths_like_pathlib() {
        assert_eq!(py_path("relative/x.jpg"), None);
        if cfg!(unix) {
            assert_eq!(py_path("/a//b/./c/"), Some(PathBuf::from("/a/b/c")));
            assert_eq!(py_path("/a/../b"), Some(PathBuf::from("/a/../b")), "`..` is kept");
        }
    }

    #[test]
    fn files_and_frames_are_checked_like_python() {
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("small.jpg");
        std::fs::write(&small, vec![0u8; 4096]).unwrap();
        let big = dir.path().join("big.jpg");
        std::fs::write(&big, vec![0u8; 4097]).unwrap();
        assert!(!file_ready(&small), "4096 bytes is not enough");
        assert!(file_ready(&big));
        assert!(!file_ready(dir.path()), "a folder is not a file");
        let frames = dir.path().join("frames");
        std::fs::create_dir(&frames).unwrap();
        for i in 0..35 {
            std::fs::write(frames.join(format!("frame_{i:03}.jpg")), b"x").unwrap();
        }
        std::fs::write(frames.join("frame_x.png"), b"x").unwrap();
        std::fs::write(frames.join("other.jpg"), b"x").unwrap();
        assert!(!frames_ready(&frames), "35 frames");
        std::fs::create_dir(frames.join("frame_dir.jpg")).unwrap();
        assert!(frames_ready(&frames), "glob counts any entry with a matching name");
        assert!(!frames_ready(&big), "a file is not a folder");
        let mk = |path: &str, frames_path: &str| Preview { channel: "-1".into(), message: 1, path: path.into(), frames_path: frames_path.into(), frame_count: 3 };
        let (b, f) = (big.to_str().unwrap(), frames.to_str().unwrap());
        let found = missing_previews(&[mk(b, f), mk(b, ""), mk("", f), mk(small.to_str().unwrap(), f)], 100).unwrap();
        let flags: Vec<(bool, bool)> = found.iter().map(|v| (v["sheet_missing"].as_bool().unwrap(), v["frames_missing_or_incomplete"].as_bool().unwrap())).collect();
        assert_eq!(flags, vec![(false, true), (true, false), (true, false)]);
        assert_eq!(missing_previews(&[mk("", ""), mk("", ""), mk("", "")], 2).unwrap().len(), 2, "stops at the limit");
        assert!(missing_previews(&[mk("rel/x.jpg", f)], 100).is_none(), "a relative path is Python's");
        assert_eq!(missing_previews(&[mk("", ""), mk("rel/x.jpg", f)], 1).map(|v| v.len()), Some(1), "rows after the limit are not looked at");
    }
}
