//! Local folders as sources (`engines/local_scanner.py` and `engines/local_videos.py`): their channel ids, the walk over a folder, and the
//! index of a folder's videos.
//!
//! A local folder is a row of `channels` whose id is far below any Telegram id (`channel_id`). Its videos are rows of `media`
//! (`source_channel` = that id, `source_message_id` a number kept per folder) plus a row of `local_video_files` that remembers the file.
//! `index_videos` makes those rows equal the files found: a file whose size and modified time are unchanged is left alone, a file that
//! moved or was renamed keeps its row (one missing file has its size and modified time), and the rows of files that are gone are deleted
//! with their snapshots. Probing and snapshots come later.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ax_db::rusqlite::{params, Connection};

/// `LOCAL_BASE`: below every Telegram channel id (`-100…`), so the playback routes, which take whole numbers, accept a local folder's id.
pub const LOCAL_BASE: i64 = -9_000_000_000_000;

/// `MAX_FILES`: a walk stops after this many images and videos.
pub const MAX_FILES: usize = 500_000;

pub const IMAGE_EXTENSIONS: [&str; 8] = [".jpg", ".jpeg", ".png", ".webp", ".gif", ".bmp", ".tif", ".tiff"];

/// The containers FFmpeg reads; the same ones the upload and import paths accept.
pub const VIDEO_EXTENSIONS: [&str; 24] = [
    ".mp4", ".mkv", ".avi", ".mov", ".wmv", ".m4v", ".webm", ".ts", ".mpg", ".mpeg", ".flv", ".m2ts", ".mts", ".m2t", ".3gp", ".3g2", ".vob", ".ogv", ".divx", ".asf", ".f4v",
    ".mpe", ".qt", ".mxf",
];

/// `channel_id(source_id)`: the channel id of local folder `source_id`.
pub fn channel_id(source_id: i64) -> String {
    (LOCAL_BASE - source_id).to_string()
}

/// `is_local_channel(value)`: `int(str(value)) < LOCAL_BASE` (a value that is not a whole number is not one).
pub fn is_local_channel(value: &str) -> bool {
    ax_config::pyfmt::py_int_str(value).is_ok_and(|n| n < LOCAL_BASE)
}

/// `source_id_of(channel)`: the local folder a channel id stands for (`None` past 64 bits, where Python's answer is a larger number).
pub fn source_id_of(channel: &str) -> Option<i64> {
    let n = ax_config::pyfmt::py_int_str(channel).ok().filter(|n| *n < LOCAL_BASE && *n != i64::MIN)?;
    LOCAL_BASE.checked_sub(n)
}

fn skip_dir(name: &str) -> bool {
    name.starts_with('.') || name.starts_with('$') || ["system volume information", "node_modules", "__pycache__"].contains(&name.to_lowercase().as_str())
}

/// `os.path.splitext(name)`: the extension from the last dot, unless only dots come before it.
pub fn splitext(name: &str) -> (&str, &str) {
    let base_at = name.rfind(std::path::MAIN_SEPARATOR).map_or(0, |i| i + 1).max(name.rfind('/').map_or(0, |i| i + 1));
    match name.rfind('.') {
        Some(dot) if dot > base_at && name[base_at..dot].chars().any(|c| c != '.') => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    }
}

fn kind_of(name: &str) -> Option<&'static str> {
    let ext = splitext(name).1.to_lowercase();
    if IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        Some("image")
    } else if VIDEO_EXTENSIONS.contains(&ext.as_str()) {
        Some("video")
    } else {
        None
    }
}

/// `os.path.realpath(path)`: the links resolved where the path exists; the rest, which does not, joined on with `.` and `..` worked out.
/// On Windows the `\\?\` prefix the system answers with is left out, as Python's `realpath` does (`\\?\UNC\` as `\\`).
pub fn realpath(path: &Path) -> PathBuf {
    plain(realpath_verbatim(path))
}

#[cfg(windows)]
fn plain(p: PathBuf) -> PathBuf {
    let text = p.to_string_lossy().into_owned();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => p,
    }
}

#[cfg(not(windows))]
fn plain(p: PathBuf) -> PathBuf {
    p
}

fn realpath_verbatim(path: &Path) -> PathBuf {
    if let Ok(real) = fs::canonicalize(path) {
        return real;
    }
    let mut missing: Vec<OsString> = Vec::new();
    let mut here = path.to_path_buf();
    loop {
        match here.file_name() {
            Some(name) => {
                missing.push(name.to_os_string());
                here.pop();
                if let Ok(real) = fs::canonicalize(&here) {
                    let mut out = real;
                    for part in missing.iter().rev() {
                        out.push(part);
                    }
                    return lexical(&out);
                }
            }
            None => return lexical(path),
        }
    }
}

fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn starts_with_dir(full: &Path, dir: &Path) -> bool {
    let (f, d) = (full.as_os_str().as_encoded_bytes(), dir.as_os_str().as_encoded_bytes());
    f == d || (f.len() > d.len() && f.starts_with(d) && f[d.len()] == std::path::MAIN_SEPARATOR as u8)
}

/// `walk_files(root, recursive=, excluded=)`: every image and video under `root` as `(path, kind)`, leaving out excluded subfolders,
/// hidden and system folders, hidden files and links, in Python's order (the folders as a stack, each folder's entries as the system lists
/// them). Stops after `limit` files.
pub fn walk_files(root: &Path, recursive: bool, excluded: &[String], limit: usize) -> Vec<(PathBuf, &'static str)> {
    let root = realpath(root);
    let out_dirs: Vec<PathBuf> = excluded.iter().filter(|e| !ax_config::pyfmt::py_strip(e).is_empty()).map(|e| realpath(&root.join(e))).collect();
    let mut found = Vec::new();
    let mut stack = vec![root];
    while let Some(here) = stack.pop() {
        let Ok(entries) = fs::read_dir(&here) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            if kind.is_dir() {
                let full = realpath(&entry.path());
                if recursive && !skip_dir(&name) && !out_dirs.iter().any(|x| starts_with_dir(&full, x)) {
                    stack.push(entry.path());
                }
            } else if kind.is_file() {
                if let Some(k) = kind_of(&name).filter(|_| !name.starts_with('.')) {
                    if found.len() >= limit {
                        return found;
                    }
                    found.push((entry.path(), k));
                }
            }
        }
    }
    found
}

/// `_title_of(name)`: the name without its extension, `_` and `.` read as spaces, the spaces collapsed (the name itself when nothing is left).
pub fn title_of(name: &str) -> String {
    let stem = splitext(name).0.replace(['_', '.'], " ");
    let words: Vec<&str> = stem.split(ax_config::pyfmt::is_py_space).filter(|w| !w.is_empty()).collect();
    if words.is_empty() {
        name.to_string()
    } else {
        words.join(" ")
    }
}

/// `_resolution_category(height)`.
pub fn resolution_category(height: i64) -> String {
    match height {
        h if h >= 2160 => "4K".into(),
        h if h >= 1440 => "1440p".into(),
        h if h >= 1080 => "1080p".into(),
        h if h >= 720 => "720p".into(),
        0 => String::new(),
        h => format!("{h}p"),
    }
}

/// `_iso(st_mtime)`: `time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(t))`, the seconds rounded down.
pub fn mtime_iso(t: SystemTime) -> String {
    let secs = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => {
            let d = e.duration();
            -(d.as_secs() as i64) - i64::from(d.subsec_nanos() > 0)
        }
    };
    ax_db::jobs::iso_from_unix(secs).trim_end_matches("+00:00").to_string()
}

/// The counts `index_videos` answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Indexed {
    pub videos: usize,
    pub added: usize,
    pub removed: usize,
    pub moved: usize,
}

fn path_key(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// `index_videos(db, channel, paths)`: make the video rows of one folder equal the files found (`paths`, real paths). `now` is
/// `config.now_iso()`; `player_cache` holds the snapshots of the videos whose files are gone.
pub fn index_videos(conn: &Connection, player_cache: &Path, channel: &str, paths: &[PathBuf], now: &str) -> ax_db::rusqlite::Result<Indexed> {
    let mut known: HashMap<String, (i64, i64, String)> = HashMap::new();
    let mut known_order: Vec<String> = Vec::new();
    {
        let mut stmt = conn.prepare("SELECT path,message_id,size,mtime FROM local_video_files WHERE channel_id=?")?;
        let rows = stmt.query_map([channel], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?.unwrap_or(0), r.get::<_, String>(3)?)))?;
        for row in rows {
            let (path, mid, size, mtime) = row?;
            if known.insert(path.clone(), (mid, size, mtime)).is_none() {
                known_order.push(path);
            }
        }
    }
    let mut next_id: i64 = conn.query_row("SELECT COALESCE(MAX(message_id),0) FROM local_video_files WHERE channel_id=?", [channel], |r| r.get(0))?;
    next_id += 1;

    let mut seen: HashSet<String> = HashSet::new();
    let mut stats: Vec<(String, i64, String)> = Vec::new();
    for full in paths {
        let Ok(meta) = fs::metadata(full) else { continue };
        let key = path_key(full);
        stats.push((key.clone(), meta.len() as i64, meta.modified().map(mtime_iso).unwrap_or_default()));
        seen.insert(key);
    }
    // A file that moved or was renamed is the same video: one new file has the size and modified time of the one missing file.
    let mut vanished: HashMap<(i64, String), Vec<i64>> = HashMap::new();
    for p in &known_order {
        if !seen.contains(p) {
            let (mid, size, mtime) = &known[p];
            vanished.entry((*size, mtime.clone())).or_default().push(*mid);
        }
    }
    let mut added = 0;
    let mut moved_ids: HashSet<i64> = HashSet::new();
    let mut rows: Vec<(i64, String, i64, String)> = Vec::new();
    for (full, size, mtime) in stats {
        let prior = known.get(&full);
        if prior.is_some_and(|(_, s, m)| *s == size && *m == mtime) {
            continue;
        }
        let mut mid = prior.map(|p| p.0);
        if mid.is_none() {
            let key = (size, mtime.clone());
            if vanished.get(&key).is_some_and(|same| same.len() == 1) {
                let one = vanished.remove(&key).unwrap()[0];
                moved_ids.insert(one);
                mid = Some(one);
            }
        }
        let mid = mid.unwrap_or_else(|| {
            next_id += 1;
            added += 1;
            next_id - 1
        });
        rows.push((mid, full, size, mtime));
    }

    let tx = conn.unchecked_transaction()?;
    for (mid, full, size, mtime) in &rows {
        let name = Path::new(full).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        tx.execute(
            "INSERT INTO media(source_channel,source_message_id,filename,title,size,streamable,status,upload_date,created_at,updated_at) VALUES(?,?,?,?,?,1,'SCANNED',?,?,?) \
             ON CONFLICT(source_channel,source_message_id) DO UPDATE SET filename=excluded.filename,size=excluded.size,\
             duration=CASE WHEN media.size=excluded.size THEN media.duration ELSE NULL END,updated_at=excluded.updated_at",
            params![channel, mid, name, title_of(&name), size, mtime, now, now],
        )?;
        tx.execute(
            "INSERT INTO local_video_files(channel_id,message_id,path,size,mtime,probed,snapshots) VALUES(?,?,?,?,?,0,0) \
             ON CONFLICT(channel_id,message_id) DO UPDATE SET path=excluded.path,size=excluded.size,mtime=excluded.mtime,\
             probed=CASE WHEN local_video_files.size=excluded.size AND local_video_files.mtime=excluded.mtime THEN local_video_files.probed ELSE 0 END,\
             snapshots=CASE WHEN local_video_files.size=excluded.size AND local_video_files.mtime=excluded.mtime THEN local_video_files.snapshots ELSE 0 END",
            params![channel, mid, full, size, mtime],
        )?;
    }
    let gone: Vec<i64> = known_order.iter().filter(|p| !seen.contains(*p)).map(|p| known[p].0).filter(|m| !moved_ids.contains(m)).collect();
    for mid in &gone {
        tx.execute("DELETE FROM media WHERE source_channel=? AND source_message_id=?", params![channel, mid])?;
        tx.execute("DELETE FROM local_video_files WHERE channel_id=? AND message_id=?", params![channel, mid])?;
    }
    tx.commit()?;
    for mid in &gone {
        drop_snapshots(conn, player_cache, channel, *mid)?;
    }
    Ok(Indexed { videos: seen.len(), added, removed: gone.len(), moved: moved_ids.len() })
}

/// `drop_snapshots(db, channel, message_id)`: forget a video's snapshots, the frames on disk and the saved results (nothing when the
/// channel is not a whole number).
pub fn drop_snapshots(conn: &Connection, player_cache: &Path, channel: &str, message_id: i64) -> ax_db::rusqlite::Result<()> {
    let Some(dir) = ax_db::upgrade::preview_frames_path(player_cache, channel, message_id) else { return Ok(()) };
    let _ = fs::remove_dir_all(dir);
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM timeline_preview_cache WHERE source_channel=? AND video_message_id=?", params![channel, message_id])?;
    tx.execute("DELETE FROM thumbnail_cache WHERE source_channel=? AND video_message_id=?", params![channel, message_id])?;
    tx.commit()
}
