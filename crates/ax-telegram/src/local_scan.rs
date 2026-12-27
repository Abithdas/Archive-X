//! The scan of a local folder (`engines/local_scanner.py`: `scan_source`, `_image_info`, `progress`): bring the index of one folder in
//! line with the disk. Its photos are rows of `photo_library_items` (`source_kind='local'`, `local_path` the file, read where it lies and
//! never copied); its videos go to `local_videos::index_videos`. A photo that moved or was renamed keeps its row (one missing file has the
//! size and modified time of one new file), so the people it was named after, its favourite and its tags stay. Safe to run again.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use ax_db::rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::local_videos::{self, channel_id, mtime_iso, realpath, walk_files, MAX_FILES};

/// `SOURCE_KIND`
pub const SOURCE_KIND: &str = "local";

#[derive(Debug)]
pub enum ScanError {
    /// `KeyError("no local folder N")`
    NoFolder(i64),
    /// a failure the scan recorded on the folder (`last_error`), Python's `"<kind>: <text>"`
    Failed(String),
    Db(ax_db::rusqlite::Error),
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScanError::NoFolder(id) => write!(f, "no local folder {id}"),
            ScanError::Failed(text) => f.write_str(text),
            ScanError::Db(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ScanError {}

impl From<ax_db::rusqlite::Error> for ScanError {
    fn from(e: ax_db::rusqlite::Error) -> Self {
        ScanError::Db(e)
    }
}

/// The counts `scan_source` answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scanned {
    pub photos: i64,
    pub videos: i64,
    pub added: i64,
    pub removed: i64,
    pub moved: i64,
}

fn progress_map() -> &'static Mutex<HashMap<i64, Map<String, Value>>> {
    static PROGRESS: OnceLock<Mutex<HashMap<i64, Map<String, Value>>>> = OnceLock::new();
    PROGRESS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn set_progress(source: i64, values: Value, replace: bool) {
    let mut all = progress_map().lock().unwrap_or_else(|e| e.into_inner());
    let entry = all.entry(source).or_default();
    if replace {
        entry.clear();
    }
    if let Value::Object(m) = values {
        entry.extend(m);
    }
}

/// `progress(source_id)`: how far the scan of a folder is (`running`, `seen`, `added`, `videos`, `started`), empty before its first scan.
pub fn progress(source: i64) -> Map<String, Value> {
    progress_map().lock().unwrap_or_else(|e| e.into_inner()).get(&source).cloned().unwrap_or_default()
}

/// `_image_info(path)`: the picture's width, height and type, from its header only. The type is the format the header shows; a format
/// outside the six named ones falls back to the extension, then to JPEG.
pub fn image_info(path: &Path) -> Option<(i64, i64, String)> {
    let reader = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let format = reader.format();
    let (w, h) = reader.into_dimensions().ok()?;
    let mime = match format {
        Some(image::ImageFormat::Jpeg) => "image/jpeg",
        Some(image::ImageFormat::Png) => "image/png",
        Some(image::ImageFormat::WebP) => "image/webp",
        Some(image::ImageFormat::Gif) => "image/gif",
        Some(image::ImageFormat::Bmp) => "image/bmp",
        Some(image::ImageFormat::Tiff) => "image/tiff",
        _ => match local_videos::splitext(&path.to_string_lossy()).1.to_lowercase().as_str() {
            ".png" => "image/png",
            ".gif" => "image/gif",
            ".bmp" => "image/bmp",
            ".tif" | ".tiff" => "image/tiff",
            ".webp" => "image/webp",
            _ => "image/jpeg",
        },
    };
    Some((i64::from(w), i64::from(h), mime.to_string()))
}

/// `str(Path(text))`: the path as pathlib writes it (repeated and trailing separators and `.` parts left out).
pub fn pathlib_text(text: &str) -> String {
    let p: PathBuf = Path::new(text).components().filter(|c| !matches!(c, Component::CurDir)).collect();
    let out = p.to_string_lossy().into_owned();
    if out.is_empty() {
        ".".into()
    } else {
        out
    }
}

fn now_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn excluded_of(text: Option<&str>) -> Result<Vec<String>, String> {
    let text = text.filter(|t| !t.is_empty()).unwrap_or("[]");
    let Ok(value) = serde_json::from_str::<Value>(text) else { return Ok(Vec::new()) };
    match value {
        Value::Array(items) => Ok(items.iter().map(ax_db::settings::py_str).collect()),
        Value::Object(m) => Ok(m.keys().cloned().collect()),
        Value::String(s) => Ok(s.chars().map(String::from).collect()),
        Value::Null => Err("TypeError: 'NoneType' object is not iterable".into()),
        Value::Bool(_) => Err("TypeError: 'bool' object is not iterable".into()),
        Value::Number(n) => Err(format!("TypeError: '{}' object is not iterable", if n.is_f64() { "float" } else { "int" })),
    }
}

/// `scan_source(db, source_id)`: bring the index of one folder in line with the disk and answer the counts. `now` is
/// `config.now_iso()`; `player_cache` holds the snapshots of videos that are gone. A failure is written on the folder
/// (`last_status='FAILED'`, `last_error`) and answered.
pub fn scan_source(conn: &Connection, player_cache: &Path, source: i64, now: &str) -> Result<Scanned, ScanError> {
    let row: Option<(String, i64, Option<String>)> = conn
        .query_row("SELECT path,recursive,excluded FROM local_sources WHERE id=?", [source], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let Some((path, recursive, excluded)) = row else { return Err(ScanError::NoFolder(source)) };
    let ch = channel_id(source);
    set_progress(source, json!({"running": true, "seen": 0, "added": 0, "started": now_secs()}), true);
    {
        let tx = conn.unchecked_transaction()?;
        tx.execute("UPDATE local_sources SET last_status='SCANNING',last_error='' WHERE id=?", [source])?;
        tx.execute(
            "INSERT INTO photo_library_scan_state(channel_id,status,last_scan_at,updated_at) VALUES(?,'RUNNING',?,?) ON CONFLICT(channel_id) DO UPDATE SET status='RUNNING',updated_at=excluded.updated_at",
            params![ch, now, now],
        )?;
        tx.commit()?;
    }
    let mut counts = (0i64, 0i64, 0i64); // photos, videos, added
    let result = scan(conn, player_cache, source, &ch, &path, recursive != 0, excluded.as_deref(), now, &mut counts);
    set_progress(source, json!({"running": false, "seen": counts.0, "added": counts.2}), true);
    match result {
        Ok(done) => Ok(done),
        Err(ScanError::Failed(text)) => {
            // the folder keeps the first 300 characters; the caller gets all of it
            let kept: String = text.chars().take(300).collect();
            let tx = conn.unchecked_transaction()?;
            tx.execute("UPDATE local_sources SET last_status='FAILED',last_error=? WHERE id=?", params![kept, source])?;
            tx.execute("UPDATE photo_library_scan_state SET status='FAILED',last_error=?,updated_at=? WHERE channel_id=?", params![kept, now, ch])?;
            tx.commit()?;
            Err(ScanError::Failed(text))
        }
        Err(other) => Err(other),
    }
}

type Batch = Vec<(i64, String, String, i64, i64, i64, String, String)>;

fn write_batch(conn: &Connection, ch: &str, batch: &Batch, now: &str) -> ax_db::rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    for (mid, name, mime, size, w, h, date, full) in batch {
        tx.execute(
            "INSERT INTO photo_library_items(channel_id,message_id,filename,mime_type,size,width,height,message_date,source_kind,local_path,cached_at,created_at,updated_at) \
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?) \
             ON CONFLICT(channel_id,message_id) DO UPDATE SET filename=excluded.filename,mime_type=excluded.mime_type,size=excluded.size,\
             width=excluded.width,height=excluded.height,message_date=excluded.message_date,local_path=excluded.local_path,updated_at=excluded.updated_at",
            params![ch, mid, name, mime, size, w, h, date, SOURCE_KIND, full, now, now, now],
        )?;
    }
    tx.commit()
}

fn base_name(full: &str) -> String {
    Path::new(full).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
fn scan(
    conn: &Connection,
    player_cache: &Path,
    source: i64,
    ch: &str,
    path: &str,
    recursive: bool,
    excluded: Option<&str>,
    now: &str,
    counts: &mut (i64, i64, i64),
) -> Result<Scanned, ScanError> {
    let root = Path::new(path);
    if !root.is_dir() {
        return Err(ScanError::Failed(format!("FileNotFoundError: The folder is not there: {}", pathlib_text(path))));
    }
    let excluded = excluded_of(excluded).map_err(ScanError::Failed)?;
    let mut known: HashMap<String, (i64, i64, Option<String>)> = HashMap::new();
    let mut known_order: Vec<String> = Vec::new();
    {
        let mut stmt = conn.prepare("SELECT local_path,message_id,size,message_date FROM photo_library_items WHERE channel_id=?")?;
        let rows = stmt.query_map([ch], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                r.get::<_, Option<String>>(3)?,
            ))
        })?;
        for row in rows {
            let (p, mid, size, date) = row?;
            if known.insert(p.clone(), (mid, size, date)).is_none() {
                known_order.push(p);
            }
        }
    }
    let mut next_id: i64 = conn.query_row("SELECT COALESCE(MAX(message_id),0) FROM photo_library_items WHERE channel_id=?", [ch], |r| r.get(0))?;
    next_id += 1;
    let (mut photos, mut videos, mut added) = (0i64, 0i64, 0i64);
    let mut seen: HashSet<String> = HashSet::new();
    let mut batch: Batch = Vec::new();
    let mut fresh: Vec<(String, i64, i64, String)> = Vec::new();
    let mut video_paths: Vec<PathBuf> = Vec::new();
    for (p, kind) in walk_files(root, recursive, &excluded, MAX_FILES) {
        if kind == "video" {
            videos += 1;
            video_paths.push(realpath(&p));
            if videos % 50 == 0 {
                set_progress(source, json!({"videos": videos}), false);
            }
            continue;
        }
        let full_path = realpath(&p);
        let full = full_path.to_string_lossy().into_owned();
        seen.insert(full.clone());
        let Ok(meta) = std::fs::metadata(&full_path) else { continue };
        photos += 1;
        let size = meta.len() as i64;
        let date = meta.modified().map(mtime_iso).unwrap_or_default();
        let prior = known.get(&full);
        if prior.is_some_and(|(_, s, d)| *s == size && d.as_deref() == Some(date.as_str())) {
            continue;
        }
        let Some((w, h, mime)) = image_info(&full_path) else {
            // not a readable image after all
            photos -= 1;
            continue;
        };
        let mid = match prior {
            Some((m, _, _)) => *m,
            None => {
                let m = next_id;
                next_id += 1;
                added += 1;
                fresh.push((full.clone(), m, size, date.clone()));
                m
            }
        };
        batch.push((mid, base_name(&full), mime, size, w, h, date, full));
        set_progress(source, json!({"seen": photos, "added": added, "videos": videos}), false);
        *counts = (photos, videos, added);
        if batch.len() >= 200 {
            write_batch(conn, ch, &batch, now)?;
            batch.clear();
        }
    }
    *counts = (photos, videos, added);
    if !batch.is_empty() {
        write_batch(conn, ch, &batch, now)?;
    }
    // A photo that moved or was renamed is the same photo: one missing file has the size and modified time of one new file.
    let mut lost: HashMap<(i64, Option<String>), Vec<String>> = HashMap::new();
    for p in &known_order {
        if !seen.contains(p) {
            let (_, size, date) = &known[p];
            lost.entry((*size, date.clone())).or_default().push(p.clone());
        }
    }
    let sigs: Vec<(i64, Option<String>)> = fresh.iter().map(|(_, _, s, d)| (*s, Some(d.clone()))).collect();
    let mut moved = 0i64;
    for (full, mid, size, date) in &fresh {
        let sig = (*size, Some(date.clone()));
        if let Some(old) = lost.get(&sig) {
            if old.len() == 1 && sigs.iter().filter(|s| **s == sig).count() == 1 {
                let tx = conn.unchecked_transaction()?;
                tx.execute("DELETE FROM photo_library_items WHERE channel_id=? AND message_id=?", params![ch, mid])?;
                tx.execute(
                    "UPDATE photo_library_items SET local_path=?,filename=?,updated_at=? WHERE channel_id=? AND message_id=?",
                    params![full, base_name(full), now, ch, known[&old[0]].0],
                )?;
                tx.commit()?;
                added -= 1;
                moved += 1;
            }
        }
    }
    *counts = (photos, videos, added);
    local_videos::index_videos(conn, player_cache, ch, &video_paths, now)?;
    let gone: Vec<&String> = known_order.iter().filter(|p| !seen.contains(*p)).collect();
    let tx = conn.unchecked_transaction()?;
    for part in gone.chunks(400) {
        let marks = vec!["?"; part.len()].join(",");
        let mut args: Vec<&str> = vec![ch];
        args.extend(part.iter().map(|p| p.as_str()));
        tx.execute(&format!("DELETE FROM photo_library_items WHERE channel_id=? AND local_path IN ({marks})"), ax_db::rusqlite::params_from_iter(args))?;
    }
    tx.execute("UPDATE local_sources SET last_status='COMPLETE',last_scan_at=?,photos=?,videos=? WHERE id=?", params![now, photos, videos, source])?;
    tx.execute(
        "UPDATE photo_library_scan_state SET status='COMPLETE',last_scan_at=?,photos_found=?,messages_scanned=?,last_error='',updated_at=? WHERE channel_id=?",
        params![now, photos, photos, now, ch],
    )?;
    tx.commit()?;
    Ok(Scanned { photos, videos, added, removed: gone.len() as i64 - moved, moved })
}
