//! `Database.run_legacy_repairs`: the repairs of delivery history older versions wrote, which the application runs beside itself once it is
//! up (telegram_archive/core/database.py, telegram_archive/engines/delivery_ledger.py):
//!
//! 1. `reconcile_verified_deliveries` once (marker `archive_x_delivery_reconcile_v168`): every verified transfer and Content Automation
//!    post becomes a Library video and a delivery-history row, with the source's prepared metadata, snapshot and preview frames;
//! 2. `repair_legacy_channel_peer_ids` and the reconcile again, once (marker `archive_x_peer_identity_snapshots_v197`);
//! 3. `repair_verified_transfer_source_library_rows` at every run: a transfer's source video is hidden and its Telegram location retired
//!    once the destination is verified, and a ready destination is marked prepared; then `ensure_telegram_registry` again.
//!
//! Python catches a failure of a step (or of one delivery) and logs it. Here a failure stops the repairs, the transaction is rolled back,
//! every file written or moved is put back ([`Files`]) and the caller lets Python run them. The one failure of a delivery that comes from
//! the data rather than from an error, a delivery whose Library row cannot be made, is counted and logged as Python does.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection};

use super::channels::{self, check_ascii_digits, copy_relationships};
use super::frames::{self, Files, Quality};
use super::py::{self, rows, Row};
use super::registry::{compact_json, ensure_telegram_registry};
use super::{exec, has_table, log_event, now, table_columns, Context, UpgradeError, R};

const RECONCILE_MARKER: &str = "archive_x_delivery_reconcile_v168";
const PEER_MARKER: &str = "archive_x_peer_identity_snapshots_v197";

fn io(what: &str, e: std::io::Error) -> UpgradeError {
    UpgradeError::Data(format!("{what}: {e}"))
}

fn one(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> R<Option<Row>> {
    Ok(rows(conn, sql, params)?.into_iter().next())
}

fn opt(v: i64) -> Option<i64> {
    (v != 0).then_some(v)
}

/// `str(s).isdigit()` (a digit Python takes and this does not is refused).
fn is_digits(s: &str) -> R<bool> {
    check_ascii_digits(s)?;
    Ok(!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

/// `Path(name).stem`.
fn stem(name: &str) -> String {
    let last = Path::new(name).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match last.rfind('.') {
        Some(i) if i > 0 && i < last.len() - 1 => last[..i].to_string(),
        _ => last,
    }
}

/// `Path(name).suffix.lower()`.
fn suffix_lower(path: &Path) -> String {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match name.rfind('.') {
        Some(i) if i > 0 && i < name.len() - 1 => name[i..].to_lowercase(),
        _ => String::new(),
    }
}

/// `Path(p).expanduser()`; a `~user` form is refused.
fn expanduser(p: &str) -> R<PathBuf> {
    let home = || std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    if p == "~" {
        return home().ok_or_else(|| UpgradeError::Data("no home folder for a path with ~".into()));
    }
    if let Some(rest) = p.strip_prefix("~/").or_else(|| if cfg!(windows) { p.strip_prefix("~\\") } else { None }) {
        return Ok(home().ok_or_else(|| UpgradeError::Data("no home folder for a path with ~".into()))?.join(rest));
    }
    if p.starts_with('~') {
        return Err(UpgradeError::Data(format!("a path under another user's home folder: {p:?}")));
    }
    Ok(PathBuf::from(p))
}

/// `Path(p).expanduser().resolve(strict=False)`, used only to tell folders apart.
fn resolved(p: &str) -> R<PathBuf> {
    let path = expanduser(p)?;
    Ok(std::fs::canonicalize(&path).map(unverbatim).unwrap_or_else(|_| std::path::absolute(&path).unwrap_or(path)))
}

/// A canonical path as Python's `resolve()` writes it: on Windows without the `\\?\` (or `\\?\UNC\`) prefix `canonicalize` adds.
fn unverbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => path,
    }
}

/// `thumbnail_cache._asset_suffix(mime)`.
fn asset_suffix(mime: &str) -> &'static str {
    match mime.to_lowercase().as_str() {
        "image/png" => ".png",
        "image/webp" => ".webp",
        "image/svg+xml" => ".svg",
        _ => ".jpg",
    }
}

/// `_frame_directory_is_ready(directory)`.
fn frames_ready(dir: &Path) -> bool {
    dir.is_dir() && frames::quality(dir).ready
}

/// A verified Telegram post to record (`record_verified_delivery`'s arguments). Zero and empty mean "not given", as Python's
/// `x or ...` reads them; the reconcile gives only the history's fields.
#[derive(Clone, Debug, Default)]
pub struct Delivery {
    pub destination_channel: String,
    pub destination_video_message_id: i64,
    pub destination_thumbnail_message_id: i64,
    /// Empty is `"local"`.
    pub source_channel: String,
    pub source_message_id: i64,
    pub source_media_id: Option<i64>,
    pub identity_key: String,
    pub filename: String,
    /// The local file that was uploaded: its size and name when not given, and its 36 frames when already made.
    pub file_path: Option<PathBuf>,
    pub file_size: i64,
    pub duration: f64,
    pub width: i64,
    pub height: i64,
    pub fps: f64,
    pub bitrate: i64,
    pub codec: String,
    pub audio_codec: String,
    pub caption: String,
    /// Empty is `"TRANSFER"`.
    pub action: String,
}

/// What `record_verified_delivery` answers (its status is always `VERIFIED`).
#[derive(Clone, Debug, PartialEq)]
pub struct Recorded {
    pub library_media_id: i64,
    pub destination_channel: String,
    pub destination_video_message_id: i64,
    /// `READY` once the representative, its asset, the cached cover and the 36 frames are all there, else `PENDING`.
    pub snapshot_state: String,
    pub filename: String,
}

impl Recorded {
    /// Python's answer dict.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "library_media_id": self.library_media_id, "destination_channel": self.destination_channel,
            "destination_video_message_id": self.destination_video_message_id, "status": "VERIFIED",
            "snapshot_state": self.snapshot_state, "filename": self.filename,
        })
    }
}

/// What `mark_verified_transfer_source_hidden` answers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Hidden {
    /// The destination has a verified delivery of this source.
    pub verified: bool,
    pub source_rows_hidden: i64,
    pub locations_retired: i64,
    pub cleanup_queued: i64,
    /// The source location's state now (`MOVED_BY_ARCHIVE_X` or `MOVED_PENDING_DELETE`), when verified.
    pub location_state: Option<String>,
}

impl Hidden {
    /// Python's answer dict.
    pub fn to_json(&self) -> serde_json::Value {
        let mut v = serde_json::json!({
            "verified": self.verified, "source_rows_hidden": self.source_rows_hidden, "locations_retired": self.locations_retired,
            "cleanup_queued": self.cleanup_queued,
        });
        if let Some(state) = &self.location_state {
            v["location_state"] = state.clone().into();
        }
        v
    }
}

/// `local_playback_snapshot_frames_path(video_path)`: the 36 frames Archive X keeps for a local file, under `THUMBNAIL_DIR/local`.
pub fn local_frames_path(thumbnail_dir: &Path, video: &Path) -> PathBuf {
    use sha2::Digest;
    let text = video.to_string_lossy();
    let canonical = resolved(&text).unwrap_or_else(|_| video.to_path_buf());
    let key = ax_core::text::casefold(&canonical.to_string_lossy());
    let digest = sha2::Sha256::digest(key.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    thumbnail_dir.join("local").join(&hex[..24]).join("frames")
}

/// What the repairs keep between deliveries.
pub(super) struct Run<'a> {
    pub(super) conn: &'a Connection,
    pub(super) ctx: &'a Context,
    pub(super) files: &'a mut Files,
    /// `db._resource_state_synced_max`: the last video `ensure_resource_tables` gave a state row.
    pub(super) synced_max: i64,
}

/// A delivery Python's code stops on with an exception that the reconcile catches, counts and logs: `"<type>: <message>"`.
type Failed = String;

impl Run<'_> {
    /// `ensure_resource_tables(db)` once the connection's tables are made: a state row for every video added since the last call.
    fn sync_resource_state(&mut self) -> R<()> {
        let max_id: i64 = self.conn.query_row("SELECT COALESCE(MAX(id),0) FROM media", [], |r| r.get(0))?;
        if max_id <= self.synced_max {
            return Ok(());
        }
        self.conn
            .execute("INSERT OR IGNORE INTO resource_state(media_id,updated_at) SELECT id,? FROM media WHERE id>?", params![now(), self.synced_max])?;
        self.synced_max = max_id;
        Ok(())
    }

    /// `_canonical_destination_from_db(db, value)`: a raw id becomes the channel's `-100N` or `-N` id when the channel table has it.
    fn canonical_destination(&self, value: &str) -> R<String> {
        let raw = ax_config::pyfmt::py_strip(value).to_string();
        if !is_digits(&raw)? || !has_table(self.conn, "channels")? {
            return Ok(raw);
        }
        let mut matches = HashSet::new();
        for row in rows(self.conn, "SELECT CAST(telegram_id AS TEXT) AS telegram_id FROM channels", [])? {
            matches.insert(py::text_or_empty(row.get("telegram_id"))?);
        }
        for marked in [format!("-100{raw}"), format!("-{raw}")] {
            if matches.contains(&marked) {
                return Ok(marked);
            }
        }
        Ok(raw)
    }

    /// `_find_source_media(db, ...)`.
    fn find_source_media(&self, source_media_id: Option<i64>, source_channel: &str, source_message_id: i64, identity_key: &str) -> R<Option<Row>> {
        if let Some(id) = source_media_id {
            if let Some(row) = one(self.conn, "SELECT * FROM media WHERE id=?", [id])? {
                return Ok(Some(row));
            }
        }
        if !source_channel.is_empty() && source_message_id != 0 {
            if let Some(row) = one(self.conn, "SELECT * FROM media WHERE source_channel=? AND source_message_id=? LIMIT 1", params![source_channel, source_message_id])? {
                return Ok(Some(row));
            }
            if source_channel == "content_automation" {
                if let Some(row) = one(self.conn, "SELECT * FROM media WHERE id=? LIMIT 1", [source_message_id])? {
                    return Ok(Some(row));
                }
            }
        }
        let key = ax_config::pyfmt::py_strip(identity_key);
        if !key.is_empty() {
            return one(
                self.conn,
                "SELECT * FROM media WHERE (oshash=? OR identity_key=?) AND COALESCE(status,'')<>'SOURCE_DELETED' \
                 ORDER BY CASE WHEN source_channel='content_automation' THEN 0 ELSE 1 END,id DESC LIMIT 1",
                params![key, key],
            );
        }
        Ok(None)
    }

    /// `_ensure_destination_preview_asset(...)`: the source's representative snapshot, kept under the destination's Telegram identity.
    #[allow(clippy::too_many_arguments)]
    fn ensure_destination_preview_asset(
        &mut self,
        source_row: Option<&Row>,
        source_media_id: Option<i64>,
        destination_channel: &str,
        destination_message_id: i64,
        destination_thumbnail_id: i64,
        library_media_id: i64,
        at: &str,
    ) -> R<bool> {
        let conn = self.conn;
        let entity_id = format!("{destination_channel}:{destination_message_id}");
        let has_assets = has_table(conn, "asset_registry")?;
        let has_thumbs = has_table(conn, "thumbnail_cache")?;
        let asset_sql =
            "SELECT path,size_bytes FROM asset_registry WHERE entity_type='telegram_video' AND entity_id=? AND asset_type='PLAYBACK_REPRESENTATIVE' AND state='READY' LIMIT 1";
        let target_asset = if has_assets { one(conn, asset_sql, [&entity_id])? } else { None };
        let target_cache = if has_thumbs {
            one(
                conn,
                "SELECT mime,width,height,data,visual_hash FROM thumbnail_cache WHERE source_channel=? AND video_message_id=? AND data IS NOT NULL LIMIT 1",
                params![destination_channel, destination_message_id],
            )?
        } else {
            None
        };
        if target_asset.is_some() && target_cache.is_some() {
            return Ok(true);
        }
        let (src_channel, src_message_id) = match source_row {
            Some(src) => (py::text_or_empty(src.get("source_channel"))?, py::int_or_zero(src.get("source_message_id"))?),
            None => (String::new(), 0),
        };
        let mut source_cache = None;
        if target_cache.is_none() && !src_channel.is_empty() && src_message_id > 0 && has_thumbs {
            source_cache = one(
                conn,
                "SELECT mime,width,height,data,visual_hash FROM thumbnail_cache WHERE source_channel=? AND video_message_id=? AND data IS NOT NULL \
                 ORDER BY CASE WHEN source='playback-snapshot' THEN 0 ELSE 1 END LIMIT 1",
                params![src_channel, src_message_id],
            )?;
        }
        let mut source_asset = None;
        if target_asset.is_none() && has_assets {
            if let Some(id) = source_media_id {
                source_asset = one(
                    conn,
                    "SELECT path,size_bytes FROM asset_registry WHERE media_id=? AND asset_type='PLAYBACK_REPRESENTATIVE' AND state='READY' ORDER BY updated_at DESC LIMIT 1",
                    [id],
                )?;
            }
            if source_asset.is_none() && !src_channel.is_empty() && src_message_id > 0 {
                source_asset = one(conn, asset_sql, [format!("{src_channel}:{src_message_id}")])?;
            }
        }
        if target_cache.is_none() && target_asset.is_some() && source_asset.is_none() {
            source_asset = target_asset.clone();
        }
        let cache_to_copy = target_cache.as_ref().or(source_cache.as_ref());
        let mut data: Vec<u8> = match cache_to_copy.map(|c| c.get("data")) {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Blob(b)) => b.clone(),
            Some(_) => return Err(UpgradeError::Data("a thumbnail that is not binary data".into())),
        };
        let cell = |name: &str| cache_to_copy.map_or(&Value::Null, |c| c.get(name));
        let mut mime = py::text_or_empty(cell("mime"))?;
        if mime.is_empty() {
            mime = "image/jpeg".into();
        }
        let width = py::int_or_zero(cell("width"))?;
        let height = py::int_or_zero(cell("height"))?;
        let visual_hash = py::text_or_empty(cell("visual_hash"))?;
        let source_asset_path = match &source_asset {
            Some(a) => py::text_or_empty(a.get("path"))?,
            None => String::new(),
        };
        if data.is_empty() && !source_asset_path.is_empty() {
            let candidate = expanduser(&source_asset_path)?;
            if candidate.is_file() {
                data = std::fs::read(&candidate).unwrap_or_default();
                mime = match suffix_lower(&candidate).as_str() {
                    ".png" => "image/png",
                    ".webp" => "image/webp",
                    _ => "image/jpeg",
                }
                .into();
            }
        }

        let mut target_path = String::new();
        if !data.is_empty() {
            let target_file = self.ctx.thumbnail_dir.join(destination_channel).join(format!("{destination_message_id}{}", asset_suffix(&mime)));
            self.files.write_file(&target_file, &data).map_err(|e| io("writing a delivery snapshot", e))?;
            target_path = frames::path_text(&target_file)?;
            if has_thumbs {
                conn.execute(
                    "INSERT OR REPLACE INTO thumbnail_cache(source_channel,video_message_id,thumbnail_message_id,mime,width,height,data,source,visual_hash,updated_at) \
                     VALUES(?,?,?,?,?,?,?,?,?,?)",
                    params![destination_channel, destination_message_id, opt(destination_thumbnail_id), mime, width, height, data, "playback-snapshot", visual_hash, at],
                )?;
            }
        }
        if target_path.is_empty() {
            if let Some(a) = &target_asset {
                target_path = py::text_or_empty(a.get("path"))?;
            }
        }
        if target_path.is_empty() && !source_asset_path.is_empty() && expanduser(&source_asset_path)?.is_file() {
            target_path = source_asset_path.clone();
        }
        if !target_path.is_empty() && has_assets {
            let size_bytes = if !data.is_empty() {
                data.len() as i64
            } else {
                match &source_asset {
                    Some(a) => py::int_or_zero(a.get("size_bytes"))?,
                    None => 0,
                }
            };
            conn.execute(
                "INSERT INTO asset_registry(media_id,entity_type,entity_id,asset_type,path,size_bytes,state,content_revision,created_at,updated_at) \
                 VALUES(?,?,?,?,?,?,'READY',1,?,?) \
                 ON CONFLICT(entity_type,entity_id,asset_type) DO UPDATE SET media_id=excluded.media_id,path=excluded.path,\
                 size_bytes=excluded.size_bytes,state='READY',updated_at=excluded.updated_at",
                params![library_media_id, "telegram_video", entity_id, "PLAYBACK_REPRESENTATIVE", target_path, size_bytes, at, at],
            )?;
        }
        let asset_ok = has_assets
            && one(
                conn,
                "SELECT 1 FROM asset_registry WHERE entity_type='telegram_video' AND entity_id=? AND asset_type='PLAYBACK_REPRESENTATIVE' AND state='READY' LIMIT 1",
                [&entity_id],
            )?
            .is_some();
        let cache_ok = has_thumbs
            && one(
                conn,
                "SELECT 1 FROM thumbnail_cache WHERE source_channel=? AND video_message_id=? AND data IS NOT NULL LIMIT 1",
                params![destination_channel, destination_message_id],
            )?
            .is_some();
        Ok(asset_ok && cache_ok)
    }

    /// `_source_frame_directories(db, source_row=..., identity_key=..., file_path=...)`: frame folders already made for the source.
    fn source_frame_directories(&self, source_row: Option<&Row>, identity_key: &str, file_path: Option<&Path>) -> R<Vec<PathBuf>> {
        let conn = self.conn;
        let local = file_path.map(|p| local_frames_path(&self.ctx.thumbnail_dir, p));
        let mut candidates: Vec<String> = Vec::new();
        let mut frames_dirs: Vec<PathBuf> = Vec::new();
        let (src_channel, src_message_id) = match source_row {
            Some(src) => (py::text_or_empty(src.get("source_channel"))?, py::int_or_zero(src.get("source_message_id"))?),
            None => (String::new(), 0),
        };
        if !src_channel.is_empty() && src_message_id > 0 {
            // one `try`: a failure (no frames_path column, a channel id int() refuses) skips the rest of it
            let attempt = (|| -> R<Option<(Option<String>, Option<PathBuf>)>> {
                let mut found = None;
                if has_table(conn, "timeline_preview_cache")? {
                    if !table_columns(conn, "timeline_preview_cache")?.iter().any(|c| c == "frames_path") {
                        return Ok(None);
                    }
                    if let Some(row) = one(
                        conn,
                        "SELECT frames_path FROM timeline_preview_cache WHERE source_channel=? AND video_message_id=? LIMIT 1",
                        params![src_channel, src_message_id],
                    )? {
                        let text = py::text_or_empty(row.get("frames_path"))?;
                        if !ax_config::pyfmt::py_strip(&text).is_empty() {
                            found = Some(text);
                        }
                    }
                }
                let stripped = src_channel.trim_start_matches('-');
                let mut canonical = None;
                if is_digits(stripped)? {
                    if src_channel.len() - stripped.len() > 1 {
                        return Ok(Some((found, None)));
                    }
                    canonical = Some(frames::frames_path(&self.ctx.player_cache_dir, &src_channel, src_message_id)?);
                }
                Ok(Some((found, canonical)))
            })()?;
            if let Some((found, canonical)) = attempt {
                candidates.extend(found);
                frames_dirs.extend(canonical);
            }
        }
        let mut ordered: Vec<PathBuf> = Vec::new();
        if let Some(p) = local {
            ordered.push(resolved(&p.to_string_lossy())?);
        }
        for c in candidates {
            ordered.push(resolved(&c)?);
        }
        for p in frames_dirs {
            ordered.push(resolved(&frames::path_text(&p)?)?);
        }

        let mut key = identity_key.to_string();
        if key.is_empty() {
            if let Some(src) = source_row {
                key = py::text_or_empty(src.get("oshash"))?;
                if key.is_empty() {
                    key = py::text_or_empty(src.get("identity_key"))?;
                }
            }
        }
        let key = ax_config::pyfmt::py_strip(&key).to_lowercase();
        if !key.is_empty() && has_table(conn, "local_playback_snapshots")? && table_columns(conn, "local_playback_snapshots")?.iter().any(|c| c == "frames_path") {
            for row in rows(
                conn,
                "SELECT frames_path FROM local_playback_snapshots WHERE lower(source_oshash)=? AND COALESCE(frames_path,'')<>'' ORDER BY updated_at DESC LIMIT 5",
                [&key],
            )? {
                let text = py::text_or_empty(row.get("frames_path"))?;
                if !ax_config::pyfmt::py_strip(&text).is_empty() {
                    ordered.push(resolved(&text)?);
                }
            }
        }
        let mut seen = HashSet::new();
        Ok(ordered.into_iter().filter(|p| seen.insert(p.clone())).collect())
    }

    /// `copy_delivery_preview_frames(db, ...)`: the source's 36 frames copied under the destination's id, and its preview row and snapshot state.
    #[allow(clippy::too_many_arguments)]
    fn copy_delivery_preview_frames(
        &mut self,
        channel: &str,
        message_id: i64,
        source_row: Option<&Row>,
        identity_key: &str,
        file_path: Option<&Path>,
        duration: f64,
        width: i64,
        height: i64,
    ) -> R<bool> {
        let stripped = channel.trim_start_matches('-');
        if channel.is_empty() || message_id <= 0 || !is_digits(stripped)? {
            return Ok(false);
        }
        let player_cache = self.ctx.player_cache_dir.clone();
        let target = frames::frames_path(&player_cache, channel, message_id)?;
        let target_rep = frames::representative_path(&player_cache, channel, message_id)?;
        let mut target_ready = frames_ready(&target);
        if !target_ready {
            let source = self.source_frame_directories(source_row, identity_key, file_path)?.into_iter().find(|c| frames_ready(c));
            if let Some(source) = source {
                let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let building = target.with_file_name(format!("{name}.building"));
                let backup = target.with_file_name(format!("{name}.old"));
                let err = |e| io("copying preview frames", e);
                if let Some(parent) = target.parent() {
                    self.files.make_dirs(parent).map_err(err)?;
                }
                self.files.remove_dir(&building).map_err(err)?;
                self.files.copy_tree(&source, &building).map_err(err)?;
                if !frames_ready(&building) {
                    self.files.remove_dir(&building).map_err(err)?;
                    log_event(
                        self.conn,
                        "WARN",
                        &format!("Delivery timeline-frame copy deferred for {channel}/{message_id}: RuntimeError: copied playback frames failed quality verification"),
                    )?;
                } else {
                    self.files.remove_dir(&backup).map_err(err)?;
                    if target.exists() {
                        self.files.rename(&target, &backup).map_err(err)?;
                    }
                    self.files.rename(&building, &target).map_err(err)?;
                    self.files.remove_dir(&backup).map_err(err)?;
                    target_ready = true;
                }
            }
        }
        let quality = if target_ready { frames::quality(&target) } else { Quality { frame_count: 0, ready: false } };
        let min_bytes = frames_constant("MIN_FRAME_BYTES") as u64;
        let ready = quality.ready && target_rep.is_file() && std::fs::metadata(&target_rep).map(|m| m.len() >= min_bytes).unwrap_or(false);
        let at = now();
        let conn = self.conn;
        if has_table(conn, "timeline_preview_cache")? {
            let have = table_columns(conn, "timeline_preview_cache")?;
            let values: Vec<(&str, Value)> = vec![
                ("source_channel", Value::Text(channel.into())),
                ("video_message_id", Value::Integer(message_id)),
                ("path", Value::Text(frames::path_text(&target_rep)?)),
                ("status", Value::Text(if ready { "READY" } else { "PENDING" }.into())),
                ("duration", Value::Real(duration)),
                ("width", Value::Integer(width)),
                ("height", Value::Integer(height)),
                ("frame_count", Value::Integer(quality.frame_count)),
                ("version", Value::Integer(frames_constant("PREVIEW_VERSION"))),
                ("error", Value::Text(if ready { "" } else { "Destination playback frames or representative are missing" }.into())),
                ("updated_at", Value::Text(at.clone())),
                ("frames_path", Value::Text(frames::path_text(&target)?)),
                ("frame_times", Value::Text(frame_times_json(duration))),
            ];
            let kept: Vec<(&str, Value)> = values.into_iter().filter(|(n, _)| have.iter().any(|h| h == n)).collect();
            let fields: Vec<&str> = kept.iter().map(|(n, _)| *n).collect();
            let updates: Vec<String> = fields.iter().filter(|n| !matches!(**n, "source_channel" | "video_message_id")).map(|n| format!("{n}=excluded.{n}")).collect();
            conn.execute(
                &format!(
                    "INSERT INTO timeline_preview_cache({}) VALUES({}) ON CONFLICT(source_channel,video_message_id) DO UPDATE SET {}",
                    fields.join(","),
                    vec!["?"; fields.len()].join(","),
                    updates.join(",")
                ),
                params_from_iter(kept.into_iter().map(|(_, v)| v)),
            )?;
        }
        conn.execute(
            "UPDATE resource_state SET snapshot_state=?,updated_at=? WHERE media_id IN (SELECT id FROM media WHERE source_channel=? AND source_message_id=?)",
            params![if ready { "READY" } else { "PENDING" }, at, channel, message_id],
        )?;
        Ok(ready)
    }

    /// `record_verified_delivery(db, ...)`: the Library row of a verified post, its relationships, snapshot and frames from the prepared
    /// source, its state and its two history rows. `Err` is the exception Python raises (`"<type>: <message>"`).
    pub(super) fn record_verified_delivery(&mut self, d: &Delivery) -> R<Result<Recorded, Failed>> {
        self.sync_resource_state()?;
        let conn = self.conn;
        let destination_channel = self.canonical_destination(&d.destination_channel)?;
        let destination_message_id = d.destination_video_message_id;
        let destination_thumbnail_id = d.destination_thumbnail_message_id;
        if destination_channel.is_empty() || destination_message_id <= 0 {
            return Ok(Err("ValueError: A verified delivery requires destination channel and video message ID".into()));
        }
        let source_channel = if d.source_channel.is_empty() { "local".to_string() } else { d.source_channel.clone() };
        let mut source_message_id = d.source_message_id;
        let mut source_media_id = d.source_media_id.filter(|id| *id != 0);
        let mut identity_key = ax_config::pyfmt::py_strip(&d.identity_key).to_string();
        let at = now();
        let (mut file_size, mut duration, mut width, mut height, mut fps, mut bitrate) = (d.file_size, d.duration, d.width, d.height, d.fps, d.bitrate);
        let mut filename = d.filename.clone();
        let path = match &d.file_path {
            Some(p) if !p.as_os_str().is_empty() => Some(expanduser(&p.to_string_lossy())?),
            _ => None,
        };
        if let Some(p) = path.as_deref().filter(|p| p.is_file()) {
            if file_size == 0 {
                if let Ok(m) = std::fs::metadata(p) {
                    file_size = m.len() as i64;
                }
            }
            if filename.is_empty() {
                filename = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            }
        }
        let mut filename = ax_config::pyfmt::py_strip(&filename).to_string();
        let (mut codec, mut audio_codec, mut caption) = (d.codec.clone(), d.audio_codec.clone(), d.caption.clone());
        let action = if d.action.is_empty() { "TRANSFER" } else { d.action.as_str() };
        let source_kind = match source_channel.as_str() {
            "content_automation" => "content_automation",
            "local" | "local_files" | "upload_local" | "local_upload" => "local_upload",
            _ => "telegram_transfer",
        };
        let entity_id = format!("{destination_channel}:{destination_message_id}");

        let source_row = self.find_source_media(source_media_id, &source_channel, source_message_id, &identity_key)?;
        let existing = one(conn, "SELECT * FROM media WHERE source_channel=? AND source_message_id=? LIMIT 1", params![destination_channel, destination_message_id])?;
        if let Some(current) = &existing {
            if filename.is_empty() {
                filename = py::text_or_empty(current.get("filename"))?;
            }
            if caption.is_empty() {
                caption = py::text_or_empty(current.get("caption"))?;
            }
            if file_size == 0 {
                file_size = py::int_or_zero(current.get("size"))?;
            }
            if duration == 0.0 {
                duration = py::float_or_zero(current.get("duration"))?;
            }
            if width == 0 {
                width = py::int_or_zero(current.get("width"))?;
            }
            if height == 0 {
                height = py::int_or_zero(current.get("height"))?;
            }
            if fps == 0.0 {
                fps = py::float_or_zero(current.get("fps"))?;
            }
            if bitrate == 0 {
                bitrate = py::int_or_zero(current.get("bitrate"))?;
            }
            if codec.is_empty() {
                codec = py::text_or_empty(current.get("codec"))?;
            }
            if audio_codec.is_empty() {
                audio_codec = py::text_or_empty(current.get("audio_codec"))?;
            }
            if identity_key.is_empty() {
                identity_key = first_text(current, &["oshash", "identity_key"])?;
            }
        }
        if let Some(src) = &source_row {
            if source_media_id.is_none() {
                source_media_id = opt(py::int_or_zero(src.get("id"))?);
            }
            if source_message_id == 0 && py::text_or_empty(src.get("source_channel"))? == source_channel {
                source_message_id = py::int_or_zero(src.get("source_message_id"))?;
            }
            if identity_key.is_empty() {
                identity_key = first_text(src, &["oshash", "identity_key"])?;
            }
            if filename.is_empty() {
                filename = py::text_or_empty(src.get("filename"))?;
            }
            if file_size == 0 {
                file_size = py::int_or_zero(src.get("size"))?;
            }
            if duration == 0.0 {
                duration = py::float_or_zero(src.get("duration"))?;
            }
            if width == 0 {
                width = py::int_or_zero(src.get("width"))?;
            }
            if height == 0 {
                height = py::int_or_zero(src.get("height"))?;
            }
            if fps == 0.0 {
                fps = py::float_or_zero(src.get("fps"))?;
            }
            if bitrate == 0 {
                bitrate = py::int_or_zero(src.get("bitrate"))?;
            }
            if codec.is_empty() {
                codec = py::text_or_empty(src.get("codec"))?;
            }
            if audio_codec.is_empty() {
                audio_codec = py::text_or_empty(src.get("audio_codec"))?;
            }
            if caption.is_empty() {
                caption = py::text_or_empty(src.get("caption"))?;
            }
        }
        if filename.is_empty() {
            filename = format!("Telegram video {destination_message_id}");
        }
        let source_state = match &source_row {
            Some(src) => one(
                conn,
                "SELECT catalogue_state,metadata_state,fingerprint_state,snapshot_state,entity_state,provider_state,last_reason FROM resource_state WHERE media_id=? LIMIT 1",
                [py::int_or_zero(src.get("id"))?],
            )?,
            None => None,
        };
        let media_columns = table_columns(conn, "media")?;
        let resolution = match height {
            h if h >= 2160 => "4K".to_string(),
            h if h >= 1440 => "1440p".into(),
            h if h >= 1080 => "1080p".into(),
            h if h >= 720 => "720p".into(),
            h if h > 0 => format!("{h}p"),
            _ => String::new(),
        };
        let key_or_none = || if identity_key.is_empty() { Value::Null } else { Value::Text(identity_key.clone()) };
        let thumb_or_none = || if destination_thumbnail_id != 0 { Value::Integer(destination_thumbnail_id) } else { Value::Null };
        if existing.is_none() {
            let mut values: Vec<(String, Value)> = match &source_row {
                Some(src) => src.0.iter().filter(|(k, _)| k != "id" && media_columns.contains(k)).cloned().collect(),
                None => Vec::new(),
            };
            let title = match &source_row {
                Some(src) => ax_config::pyfmt::py_strip(&py::text_or_empty(src.get("title"))?).to_string(),
                None => String::new(),
            };
            let delivered: Vec<(&str, Value)> = vec![
                ("source_channel", Value::Text(destination_channel.clone())),
                ("source_message_id", Value::Integer(destination_message_id)),
                ("filename", Value::Text(filename.clone())),
                ("title", Value::Text(if title.is_empty() { stem(&filename) } else { title })),
                ("size", Value::Integer(file_size)),
                ("duration", Value::Real(duration)),
                ("width", Value::Integer(width)),
                ("height", Value::Integer(height)),
                ("fps", Value::Real(fps)),
                ("bitrate", Value::Integer(bitrate)),
                ("codec", Value::Text(codec.clone())),
                ("audio_codec", Value::Text(audio_codec.clone())),
                ("resolution_category", Value::Text(resolution)),
                ("streamable", Value::Integer(1)),
                ("thumbnail_message_id", thumb_or_none()),
                ("thumbnail_status", Value::Text(if destination_thumbnail_id != 0 { "CACHED" } else { "PENDING" }.into())),
                ("caption", Value::Text(caption.clone())),
                ("identity_key", key_or_none()),
                ("oshash", key_or_none()),
                ("upload_date", Value::Text(at.clone())),
                ("status", Value::Text("DELIVERED".into())),
                ("created_at", Value::Text(at.clone())),
                ("updated_at", Value::Text(at.clone())),
                ("favorite", Value::Integer(0)),
            ];
            for (k, v) in delivered {
                match values.iter_mut().find(|(n, _)| n == k) {
                    Some(slot) => slot.1 = v,
                    None => values.push((k.to_string(), v)),
                }
            }
            values.retain(|(k, _)| media_columns.contains(k));
            let names: Vec<&str> = values.iter().map(|(k, _)| k.as_str()).collect();
            conn.execute(
                &format!("INSERT OR IGNORE INTO media({}) VALUES({})", names.join(","), vec!["?"; names.len()].join(",")),
                params_from_iter(values.iter().map(|(_, v)| v)),
            )?;
        } else {
            conn.execute(
                "UPDATE media SET streamable=1,caption=?,thumbnail_message_id=COALESCE(?,thumbnail_message_id),\
                 thumbnail_status=CASE WHEN ? > 0 THEN 'CACHED' ELSE COALESCE(thumbnail_status,'PENDING') END,\
                 filename=CASE WHEN COALESCE(filename,'')='' THEN ? ELSE filename END,\
                 title=CASE WHEN COALESCE(title,'')='' THEN ? ELSE title END,\
                 size=CASE WHEN COALESCE(size,0)<=0 THEN ? ELSE size END,\
                 duration=CASE WHEN COALESCE(duration,0)<=0 THEN ? ELSE duration END,\
                 width=CASE WHEN COALESCE(width,0)<=0 THEN ? ELSE width END,\
                 height=CASE WHEN COALESCE(height,0)<=0 THEN ? ELSE height END,\
                 fps=CASE WHEN COALESCE(fps,0)<=0 THEN ? ELSE fps END,\
                 bitrate=CASE WHEN COALESCE(bitrate,0)<=0 THEN ? ELSE bitrate END,\
                 codec=CASE WHEN COALESCE(codec,'')='' THEN ? ELSE codec END,\
                 audio_codec=CASE WHEN COALESCE(audio_codec,'')='' THEN ? ELSE audio_codec END,\
                 identity_key=COALESCE(NULLIF(identity_key,''),?),oshash=COALESCE(NULLIF(oshash,''),?),\
                 status=CASE WHEN status='SOURCE_DELETED' THEN 'DELIVERED' ELSE status END,updated_at=? WHERE source_channel=? AND source_message_id=?",
                params_from_iter([
                    Value::Text(caption.clone()),
                    thumb_or_none(),
                    Value::Integer(destination_thumbnail_id),
                    Value::Text(filename.clone()),
                    Value::Text(stem(&filename)),
                    Value::Integer(file_size),
                    Value::Real(duration),
                    Value::Integer(width),
                    Value::Integer(height),
                    Value::Real(fps),
                    Value::Integer(bitrate),
                    Value::Text(codec.clone()),
                    Value::Text(audio_codec.clone()),
                    key_or_none(),
                    key_or_none(),
                    Value::Text(at.clone()),
                    Value::Text(destination_channel.clone()),
                    Value::Integer(destination_message_id),
                ]),
            )?;
        }
        let Some(dest) = one(conn, "SELECT id FROM media WHERE source_channel=? AND source_message_id=? LIMIT 1", params![destination_channel, destination_message_id])? else {
            return Ok(Err("RuntimeError: Verified Telegram delivery was recorded but no Library media row could be created".into()));
        };
        let library_media_id = py::int(dest.get("id"))?;
        if let Some(id) = source_media_id {
            copy_relationships(conn, id, library_media_id)?;
        }
        let representative_ready = self.ensure_destination_preview_asset(
            source_row.as_ref(),
            source_media_id,
            &destination_channel,
            destination_message_id,
            destination_thumbnail_id,
            library_media_id,
            &at,
        )?;
        let frames_ready =
            self.copy_delivery_preview_frames(&destination_channel, destination_message_id, source_row.as_ref(), &identity_key, path.as_deref(), duration, width, height)?;
        let conn = self.conn;
        let asset = if has_table(conn, "asset_registry")? {
            one(
                conn,
                "SELECT asset_id FROM asset_registry WHERE entity_type='telegram_video' AND entity_id=? AND asset_type='PLAYBACK_REPRESENTATIVE' AND state='READY' LIMIT 1",
                [&entity_id],
            )?
        } else {
            None
        };
        let thumb = has_table(conn, "thumbnail_cache")?
            && one(
                conn,
                "SELECT 1 FROM thumbnail_cache WHERE source_channel=? AND video_message_id=? AND data IS NOT NULL LIMIT 1",
                params![destination_channel, destination_message_id],
            )?
            .is_some();
        let snapshot_state = if representative_ready && asset.is_some() && thumb && frames_ready { "READY" } else { "PENDING" };
        let state = |name: &str, default: &str| -> R<String> {
            let v = match &source_state {
                Some(s) => py::text_or_empty(s.get(name))?,
                None => String::new(),
            };
            Ok(if v.is_empty() { default.to_string() } else { v })
        };
        let metadata_state = state("metadata_state", "PENDING")?;
        let entity_state = state("entity_state", "PENDING")?;
        let provider_state = state("provider_state", "UNKNOWN")?;
        let fingerprint_state = if identity_key.is_empty() { state("fingerprint_state", "UNKNOWN")? } else { "COMPLETE".to_string() };
        let last_reason = state("last_reason", "DELIVERY_PREPARED_STATE_INHERITED")?;
        conn.execute(
            "INSERT OR IGNORE INTO resource_state(media_id,catalogue_state,metadata_state,fingerprint_state,snapshot_state,entity_state,provider_state,last_reason,updated_at) \
             VALUES(?,'COMPLETE',?,?,?,?,?,?,?)",
            params![library_media_id, metadata_state, fingerprint_state, snapshot_state, entity_state, provider_state, last_reason, at],
        )?;
        conn.execute(
            "UPDATE resource_state SET catalogue_state='COMPLETE',metadata_state=?,entity_state=?,provider_state=?,\
             fingerprint_state=?,snapshot_state=?,last_reason=?,updated_at=? WHERE media_id=?",
            params![metadata_state, entity_state, provider_state, fingerprint_state, snapshot_state, last_reason, at, library_media_id],
        )?;
        if asset.is_some() {
            conn.execute(
                "UPDATE asset_registry SET media_id=?,updated_at=? WHERE entity_type='telegram_video' AND entity_id=? AND asset_type='PLAYBACK_REPRESENTATIVE'",
                params![library_media_id, at, entity_id],
            )?;
        }
        conn.execute(
            "INSERT OR REPLACE INTO transfer_locations(identity_key,source_channel,source_message_id,destination_channel,destination_message_id,destination_thumbnail_id,action,status,transferred_at) \
             VALUES(?,?,?,?,?,?,?,?,?)",
            params![identity_key, source_channel, source_message_id, destination_channel, destination_message_id, opt(destination_thumbnail_id), action, "VERIFIED", at],
        )?;
        conn.execute(
            "INSERT INTO archive_x_deliveries(source_kind,source_channel,source_message_id,source_media_id,destination_channel,\
             destination_video_message_id,destination_thumbnail_message_id,identity_key,filename,file_size,duration,width,height,fps,bitrate,codec,audio_codec,caption,action,status,verified_at,library_media_id,error,created_at,updated_at) \
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,'',?,?) \
             ON CONFLICT(destination_channel,destination_video_message_id) DO UPDATE SET \
             source_kind=excluded.source_kind,source_channel=excluded.source_channel,source_message_id=excluded.source_message_id,\
             source_media_id=COALESCE(excluded.source_media_id,archive_x_deliveries.source_media_id),\
             destination_thumbnail_message_id=excluded.destination_thumbnail_message_id,identity_key=excluded.identity_key,\
             filename=excluded.filename,file_size=excluded.file_size,duration=excluded.duration,width=excluded.width,height=excluded.height,\
             fps=excluded.fps,bitrate=excluded.bitrate,codec=excluded.codec,audio_codec=excluded.audio_codec,caption=excluded.caption,\
             action=excluded.action,status='VERIFIED',verified_at=excluded.verified_at,library_media_id=excluded.library_media_id,error='',updated_at=excluded.updated_at",
            params_from_iter([
                Value::Text(source_kind.into()),
                Value::Text(source_channel.clone()),
                Value::Integer(source_message_id),
                source_media_id.map_or(Value::Null, Value::Integer),
                Value::Text(destination_channel.clone()),
                Value::Integer(destination_message_id),
                Value::Integer(destination_thumbnail_id),
                Value::Text(identity_key.clone()),
                Value::Text(filename.clone()),
                Value::Integer(file_size),
                Value::Real(duration),
                Value::Integer(width),
                Value::Integer(height),
                Value::Real(fps),
                Value::Integer(bitrate),
                Value::Text(codec),
                Value::Text(audio_codec),
                Value::Text(caption),
                Value::Text(action.to_string()),
                Value::Text("VERIFIED".into()),
                Value::Text(at.clone()),
                Value::Integer(library_media_id),
                Value::Text(at.clone()),
                Value::Text(at),
            ]),
        )?;
        Ok(Ok(Recorded {
            library_media_id,
            destination_channel,
            destination_video_message_id: destination_message_id,
            snapshot_state: snapshot_state.into(),
            filename,
        }))
    }

    /// `reconcile_verified_deliveries(db)`: (checked, registered, errors).
    fn reconcile_verified_deliveries(&mut self) -> R<(i64, i64, i64)> {
        let conn = self.conn;
        exec(conn, "delivery_ledger.ensure_delivery_ledger_schema:script")?;
        let has_transfers = has_table(conn, "transfer_locations")?;
        let has_fingerprints = has_table(conn, "automation_delivery_fingerprints")?;
        if !has_transfers && !has_fingerprints {
            return Ok((0, 0, 0));
        }
        let mut list = if has_transfers {
            rows(
                conn,
                "SELECT * FROM transfer_locations WHERE status='VERIFIED' AND COALESCE(destination_channel,'')<>'' AND COALESCE(destination_message_id,0)>0 ORDER BY id",
                [],
            )?
        } else {
            Vec::new()
        };
        if has_fingerprints {
            let has_items = has_table(conn, "automation_items")?;
            let item_columns = if has_items { table_columns(conn, "automation_items")? } else { Vec::new() };
            let has = |c: &str| item_columns.iter().any(|x| x == c);
            let (media_expr, thumb_expr, caption_expr, hash_expr, items_join) = if has_items {
                (
                    if has("media_id") { "ai.media_id" } else { "NULL" },
                    if has("destination_thumbnail_id") { "COALESCE(ai.destination_thumbnail_id,0)" } else { "0" },
                    if has("caption") { "COALESCE(ai.caption,'')" } else { "''" },
                    if has("raw_oshash") { "COALESCE(NULLIF(fp.raw_oshash,''),NULLIF(ai.raw_oshash,''),'')" } else { "COALESCE(NULLIF(fp.raw_oshash,''),'')" },
                    "LEFT JOIN automation_items ai ON ai.item_key=fp.item_key",
                )
            } else {
                ("NULL", "0", "''", "COALESCE(NULLIF(fp.raw_oshash,''),'')", "")
            };
            let source_msg_expr = if media_expr != "NULL" { "COALESCE(sm.source_message_id,0)" } else { "0" };
            let media_join = if media_expr != "NULL" { format!("LEFT JOIN media sm ON sm.id={media_expr}") } else { String::new() };
            let sql = format!(
                "SELECT fp.destination_channel,fp.destination_video_id AS destination_message_id,{thumb_expr} AS destination_thumbnail_id,\
                 'content_automation' AS source_channel,{source_msg_expr} AS source_message_id,{media_expr} AS source_media_id,\
                 {hash_expr} AS identity_key,fp.original_filename, {caption_expr} AS stored_caption,\
                 'CONTENT_AUTOMATION' AS action,'VERIFIED' AS status,fp.created_at AS transferred_at \
                 FROM automation_delivery_fingerprints fp {items_join} {media_join} \
                 WHERE COALESCE(fp.destination_channel,'')<>'' AND COALESCE(fp.destination_video_id,0)>0 ORDER BY fp.created_at"
            );
            let mut seen = HashSet::new();
            for r in &list {
                seen.insert((py::text_or_empty(r.get("destination_channel"))?, py::int_or_zero(r.get("destination_message_id"))?));
            }
            for item in rows(conn, &sql, [])? {
                let key = (py::text_or_empty(item.get("destination_channel"))?, py::int_or_zero(item.get("destination_message_id"))?);
                if seen.insert(key) {
                    list.push(item);
                }
            }
        }
        let (mut checked, mut registered, mut errors) = (0, 0, 0);
        for row in list {
            checked += 1;
            let destination_channel = self.canonical_destination(&py::text_or_empty(row.get("destination_channel"))?)?;
            let destination_id = py::int_or_zero(row.get("destination_message_id"))?;
            let mut source_channel = py::text_or_empty(row.get("source_channel"))?;
            if source_channel.is_empty() {
                source_channel = "local".into();
            }
            let source_message_id = py::int_or_zero(row.get("source_message_id"))?;
            let mut identity_key = py::text_or_empty(row.get("identity_key"))?;
            let source_media_id = opt(py::int_or_zero(row.get("source_media_id"))?);
            let conn = self.conn;
            let already = one(
                conn,
                "SELECT library_media_id FROM archive_x_deliveries WHERE destination_channel=? AND destination_video_message_id=?",
                params![destination_channel, destination_id],
            )?;
            let dest_exists = one(conn, "SELECT id FROM media WHERE source_channel=? AND source_message_id=?", params![destination_channel, destination_id])?;
            let source_row = self.find_source_media(source_media_id, &source_channel, source_message_id, &identity_key)?;
            let source_media_id = match &source_row {
                Some(src) => Some(py::int(src.get("id"))?),
                None => None,
            };
            if let (Some(a), Some(d)) = (&already, &dest_exists) {
                if py::truthy(a.get("library_media_id")) {
                    self.copy_delivery_preview_frames(&destination_channel, destination_id, source_row.as_ref(), &identity_key, None, 0.0, 0, 0)?;
                    if one(self.conn, "SELECT 1 FROM archive_x_published_media WHERE id=? LIMIT 1", [py::int(d.get("id"))?])?.is_some() {
                        continue;
                    }
                }
            }
            let conn = self.conn;
            let mut filename = match &source_row {
                Some(src) => py::text_or_empty(src.get("filename"))?,
                None => String::new(),
            };
            if filename.is_empty() {
                filename = py::text_or_empty(row.get("original_filename"))?;
            }
            if filename.is_empty() && has_table(conn, "automation_delivery_fingerprints")? {
                if let Some(fp) = one(
                    conn,
                    "SELECT original_filename,raw_oshash FROM automation_delivery_fingerprints WHERE destination_channel=? AND destination_video_id=? LIMIT 1",
                    params![destination_channel, destination_id],
                )? {
                    filename = py::text_or_empty(fp.get("original_filename"))?;
                    if identity_key.is_empty() {
                        identity_key = py::text_or_empty(fp.get("raw_oshash"))?;
                    }
                }
            }
            if filename.is_empty() {
                if let Some(d) = &dest_exists {
                    if let Some(found) = one(conn, "SELECT filename FROM media WHERE id=?", [py::int(d.get("id"))?])? {
                        filename = py::text_or_empty(found.get("filename"))?;
                    }
                }
            }
            let before_id = match &dest_exists {
                Some(d) => py::int(d.get("id"))?,
                None => 0,
            };
            let mut caption = match &source_row {
                Some(src) => py::text_or_empty(src.get("caption"))?,
                None => String::new(),
            };
            if caption.is_empty() {
                caption = py::text_or_empty(row.get("stored_caption"))?;
            }
            let mut action = py::text_or_empty(row.get("action"))?;
            if action.is_empty() {
                action = "TRANSFER".into();
            }
            let recorded = self.record_verified_delivery(&Delivery {
                destination_channel: destination_channel.clone(),
                destination_video_message_id: destination_id,
                destination_thumbnail_message_id: py::int_or_zero(row.get("destination_thumbnail_id"))?,
                source_channel: source_channel.clone(),
                source_message_id,
                source_media_id,
                identity_key: identity_key.clone(),
                filename,
                caption,
                action,
                ..Delivery::default()
            })?;
            let library_media_id = match recorded {
                Ok(r) => r.library_media_id,
                Err(failure) => {
                    errors += 1;
                    let (ch, mid) = (py::text(row.get("destination_channel"))?, py::text(row.get("destination_message_id"))?);
                    log_event(self.conn, "WARN", &format!("Delivery history reconcile failed for {ch}/{mid}: {failure}"))?;
                    continue;
                }
            };
            let catalogued = library_media_id != 0 && one(self.conn, "SELECT id FROM archive_x_catalogued_media WHERE id=? LIMIT 1", [library_media_id])?.is_some();
            if !catalogued {
                errors += 1;
                log_event(self.conn, "WARN", &format!("Verified delivery could not be registered in the catalogue: {destination_channel}/{destination_id}"))?;
                continue;
            }
            if before_id == 0 && library_media_id != 0 {
                registered += 1;
            }
        }
        Ok((checked, registered, errors))
    }

    /// `mark_verified_transfer_source_hidden(db, ..., source_deleted=False)`: (source_rows_hidden, locations_retired, cleanup_queued).
    pub(super) fn mark_transfer_source_hidden(
        &mut self,
        source_channel: &str,
        source_message_id: i64,
        destination_channel: &str,
        destination_message_id: i64,
        source_deleted: bool,
    ) -> R<Hidden> {
        let conn = self.conn;
        exec(conn, "delivery_ledger.ensure_delivery_ledger_schema:script")?;
        // ensure_telegram_registry(db) ran on this connection already: it returns at once
        let (sc, dc) = (ax_config::pyfmt::py_strip(source_channel).to_string(), ax_config::pyfmt::py_strip(destination_channel).to_string());
        let (sm, dm) = (source_message_id, destination_message_id);
        if sc.is_empty() || dc.is_empty() || sm <= 0 || dm <= 0 || (sc == dc && sm == dm) {
            return Ok(Hidden::default());
        }
        let at = now();
        if one(
            conn,
            "SELECT source_media_id,library_media_id FROM archive_x_deliveries WHERE source_kind='telegram_transfer' AND status='VERIFIED' \
             AND source_channel=? AND source_message_id=? AND destination_channel=? AND destination_video_message_id=? ORDER BY id DESC LIMIT 1",
            params![sc, sm, dc, dm],
        )?
        .is_none()
        {
            return Ok(Hidden::default());
        }
        let mut hidden = 0;
        for row in rows(conn, "SELECT id,status FROM media WHERE source_channel=? AND source_message_id=?", params![sc, sm])? {
            let media_id = py::int(row.get("id"))?;
            if py::text_or_empty(row.get("status"))? != "SOURCE_DELETED" {
                conn.execute("UPDATE media SET status='SOURCE_DELETED',updated_at=? WHERE id=?", params![at, media_id])?;
                hidden += 1;
                if has_table(conn, "resource_events")? {
                    conn.execute(
                        "INSERT INTO resource_events(media_id,event_type,reason,detail,created_at) VALUES(?,?,?,?,?)",
                        params![
                            media_id,
                            "SOURCE_DELETED",
                            "verified_transfer_source_hidden",
                            format!("Destination {dc}:{dm} was verified; source is no longer the Library copy."),
                            at
                        ],
                    )?;
                }
            }
        }
        let location = one(
            conn,
            "SELECT l.location_state,r.document_id FROM telegram_document_locations l LEFT JOIN telegram_document_registry r ON r.registry_key=l.registry_key \
             WHERE l.channel_id=? AND l.message_id=? LIMIT 1",
            params![sc, sm],
        )?;
        let previous_state = match &location {
            Some(l) => py::text_or_empty(l.get("location_state"))?,
            None => String::new(),
        };
        let already_deleted = source_deleted || previous_state == "MOVED_BY_ARCHIVE_X";
        let target_state = if already_deleted { "MOVED_BY_ARCHIVE_X" } else { "MOVED_PENDING_DELETE" };
        let mut locations_retired = 0;
        if location.is_some() && previous_state != target_state {
            conn.execute(
                "UPDATE telegram_document_locations SET location_state=?,last_seen_at=? WHERE channel_id=? AND message_id=?",
                params![target_state, at, sc, sm],
            )?;
            locations_retired = 1;
        }
        let mut cleanup_queued = 0;
        let document_id = match &location {
            Some(l) => py::text_or_empty(l.get("document_id"))?,
            None => String::new(),
        };
        let has_cleanup = has_table(conn, "telegram_move_cleanup")?;
        let settled = hidden == 0 && locations_retired == 0;
        let answer = |hidden, retired, queued| Hidden {
            verified: true,
            source_rows_hidden: hidden,
            locations_retired: retired,
            cleanup_queued: queued,
            location_state: Some(target_state.to_string()),
        };
        if settled && has_cleanup && one(conn, "SELECT 1 FROM telegram_move_cleanup WHERE source_channel=? AND source_message_id=?", params![sc, sm])?.is_some() {
            return Ok(answer(0, 0, 0));
        }
        if already_deleted {
            if has_cleanup {
                conn.execute(
                    "UPDATE telegram_move_cleanup SET status='DONE',last_error='',next_attempt_at=NULL,updated_at=? WHERE source_channel=? AND source_message_id=?",
                    params![at, sc, sm],
                )?;
            }
        } else if !document_id.is_empty() && has_cleanup {
            conn.execute(
                "INSERT INTO telegram_move_cleanup(source_channel,source_message_id,destination_channel,destination_message_id,\
                 document_id,retry_count,last_error,next_attempt_at,status,created_at,updated_at) \
                 VALUES(?,?,?,?,?,0,'',datetime('now','+1 minute'),'PENDING',?,?) \
                 ON CONFLICT(source_channel,source_message_id) DO UPDATE SET \
                 destination_channel=excluded.destination_channel,destination_message_id=excluded.destination_message_id,\
                 document_id=COALESCE(NULLIF(excluded.document_id,''),telegram_move_cleanup.document_id),\
                 status=CASE WHEN telegram_move_cleanup.status IN ('DONE','NEEDS_REVIEW') THEN telegram_move_cleanup.status ELSE 'PENDING' END,\
                 next_attempt_at=CASE WHEN telegram_move_cleanup.status IN ('DONE','NEEDS_REVIEW') THEN telegram_move_cleanup.next_attempt_at ELSE excluded.next_attempt_at END,\
                 updated_at=excluded.updated_at",
                params![sc, sm, dc, dm, document_id, at, at],
            )?;
            cleanup_queued = 1;
        }
        if hidden != 0 || locations_retired != 0 {
            log_event(
                conn,
                "INFO",
                &format!("Verified transfer source reconciled {sc}:{sm} -> {dc}:{dm}; hidden={hidden}, location_state={target_state}, cleanup_queued={cleanup_queued}"),
            )?;
        }
        Ok(answer(hidden, locations_retired, cleanup_queued))
    }

    /// `telegram_registry.mark_prepared(db, ...)`.
    fn mark_prepared(&self, channel_id: &str, message_id: i64, media_id: i64, oshash: &str, phash: &str) -> R<bool> {
        let at = now();
        let Some(location) = one(self.conn, "SELECT registry_key FROM telegram_document_locations WHERE channel_id=? AND message_id=?", params![channel_id, message_id])? else {
            return Ok(false);
        };
        let prepared = compact_json(Some(serde_json::json!({"source": "verified_transfer_startup_repair", "media_id": media_id})));
        let changed = self.conn.execute(
            "UPDATE telegram_document_registry SET prepared_state='PREPARED',prepared_at=COALESCE(prepared_at,?), \
             prepared_json=CASE WHEN prepared_state='PREPARED' AND prepared_json<>'{}' THEN prepared_json ELSE ? END, \
             oshash=CASE WHEN ?<>'' THEN ? ELSE oshash END,phash=CASE WHEN ?<>'' THEN ? ELSE phash END,updated_at=? WHERE registry_key=?",
            params![at, prepared, oshash, oshash, phash, phash, at, py::text(location.get("registry_key"))?],
        )?;
        Ok(changed > 0)
    }

    /// `repair_verified_transfer_source_library_rows(db)`: (checked, hidden, retired, queued, marked prepared).
    fn repair_transfer_sources(&mut self) -> R<[i64; 5]> {
        let conn = self.conn;
        exec(conn, "delivery_ledger.ensure_delivery_ledger_schema:script")?;
        let list = rows(
            conn,
            "SELECT DISTINCT source_channel,source_message_id,destination_channel,destination_video_message_id \
             FROM archive_x_deliveries WHERE source_kind='telegram_transfer' AND status='VERIFIED' \
             AND COALESCE(source_channel,'')<>'' AND COALESCE(destination_channel,'')<>'' \
             AND COALESCE(source_message_id,0)>0 AND COALESCE(destination_video_message_id,0)>0 \
             AND (source_channel<>destination_channel OR source_message_id<>destination_video_message_id) \
             ORDER BY source_channel,source_message_id",
            [],
        )?;
        let mut totals = [0i64; 5];
        for row in list {
            totals[0] += 1;
            let destination_channel = py::text(row.get("destination_channel"))?;
            let destination_message_id = py::int(row.get("destination_video_message_id"))?;
            let done = self.mark_transfer_source_hidden(
                &py::text_or_empty(row.get("source_channel"))?,
                py::int(row.get("source_message_id"))?,
                &py::text_or_empty(row.get("destination_channel"))?,
                destination_message_id,
                false,
            )?;
            totals[1] += done.source_rows_hidden;
            totals[2] += done.locations_retired;
            totals[3] += done.cleanup_queued;
            let Some(dest) = one(
                self.conn,
                "SELECT m.id,m.oshash,m.video_phash FROM media m JOIN archive_x_published_media pm ON pm.id=m.id \
                 WHERE m.source_channel=? AND m.source_message_id=? LIMIT 1",
                params![destination_channel, destination_message_id],
            )?
            else {
                continue;
            };
            let oshash = py::text_or_empty(dest.get("oshash"))?;
            let phash = py::text_or_empty(dest.get("video_phash"))?;
            let done = one(
                self.conn,
                "SELECT 1 FROM telegram_document_locations l JOIN telegram_document_registry r ON r.registry_key=l.registry_key \
                 WHERE l.channel_id=? AND l.message_id=? AND r.prepared_state='PREPARED' AND COALESCE(r.prepared_json,'{}')<>'{}' \
                 AND (?='' OR COALESCE(r.oshash,'')=?) AND (?='' OR COALESCE(r.phash,'')=?) LIMIT 1",
                params![destination_channel, destination_message_id, oshash, oshash, phash, phash],
            )?;
            if done.is_some() {
                continue;
            }
            if self.mark_prepared(&destination_channel, destination_message_id, py::int(dest.get("id"))?, &oshash, &phash)? {
                totals[4] += 1;
            }
        }
        Ok(totals)
    }

    fn marker_done(&self, key: &str) -> R<bool> {
        Ok(match one(self.conn, "SELECT value FROM settings WHERE key=?", [key])? {
            Some(row) => py::text_or_empty(row.get("value"))? == "1",
            None => false,
        })
    }

    fn set_marker(&self, key: &str) -> R<()> {
        self.conn.execute("INSERT OR REPLACE INTO settings(key,value) VALUES(?,'1')", [key])?;
        Ok(())
    }
}

/// `str(a or b or "")` over the named cells.
fn first_text(row: &Row, names: &[&str]) -> R<String> {
    for name in names {
        let v = py::text_or_empty(row.get(name))?;
        if !v.is_empty() {
            return Ok(v);
        }
    }
    Ok(String::new())
}

fn frames_constant(name: &str) -> i64 {
    super::constant("preview_prefetch.frames")[name].as_i64().unwrap_or_else(|| panic!("schema/upgrade.json has no preview_prefetch.{name}"))
}

/// `json.dumps(frame_times(duration))`.
fn frame_times_json(duration: f64) -> String {
    let d = duration.max(0.0);
    if d <= 0.0 {
        return "[]".into();
    }
    let n = frames_constant("FRAME_COUNT");
    let times: Vec<String> = (0..n).map(|i| ax_core::pyjson::float_repr(d * (0.02 + 0.96 * i as f64 / (n - 1) as f64))).collect();
    format!("[{}]", times.join(", "))
}

/// Python's `round(x, 2)` written with `repr`.
fn seconds(t: f64) -> String {
    ax_core::pyjson::float_repr((t * 100.0).round() / 100.0)
}

/// The three steps of `run_legacy_repairs`, inside the caller's transaction.
pub(super) fn run(conn: &Connection, ctx: &Context, files: &mut Files) -> R<()> {
    let synced_max: i64 = conn.query_row("SELECT COALESCE(MAX(id),0) FROM media", [], |r| r.get(0))?;
    let mut run = Run { conn, ctx, files, synced_max };
    let started = Instant::now();
    let mut steps: Vec<(&str, f64)> = Vec::new();

    let t = Instant::now();
    exec(conn, "delivery_ledger.ensure_delivery_ledger_schema:script")?;
    if !run.marker_done(RECONCILE_MARKER)? {
        let (checked, registered, errors) = run.reconcile_verified_deliveries()?;
        log_event(
            conn,
            if errors == 0 { "INFO" } else { "WARN" },
            &format!("Verified delivery history reconcile: checked={checked}, registered={registered}, errors={errors}"),
        )?;
        if errors == 0 {
            run.set_marker(RECONCILE_MARKER)?;
        }
    }
    steps.push(("delivery_reconcile", t.elapsed().as_secs_f64()));

    let t = Instant::now();
    if !run.marker_done(PEER_MARKER)? {
        run.sync_resource_state()?;
        let peers = channels::repair_peer_ids(conn, &ctx.player_cache_dir, run.files)?;
        let (checked, _, errors) = run.reconcile_verified_deliveries()?;
        log_event(
            conn,
            if errors == 0 { "INFO" } else { "WARN" },
            &format!(
                "Channel identity/preview repair: channels={}, media_rekeyed={}, duplicates={}, delivery_checked={checked}, errors={errors}",
                peers.channels, peers.media_rows, peers.duplicates
            ),
        )?;
        if errors == 0 {
            run.set_marker(PEER_MARKER)?;
        }
    }
    steps.push(("peer_identity_repair", t.elapsed().as_secs_f64()));

    let t = Instant::now();
    let [checked, hidden, retired, queued, prepared] = run.repair_transfer_sources()?;
    if hidden != 0 || retired != 0 || queued != 0 || prepared != 0 {
        log_event(
            conn,
            "INFO",
            &format!(
                "Verified transfer source Library reconciliation: checked={checked}, source_rows_hidden={hidden}, locations_retired={retired}, \
                 cleanup_queued={queued}, destinations_marked_prepared={prepared}"
            ),
        )?;
    }
    ensure_telegram_registry(conn, &ctx.stores)?;
    steps.push(("transfer_source_rows", t.elapsed().as_secs_f64()));

    let parts: Vec<String> = steps.iter().map(|(name, t)| format!("{name} {}s", seconds(*t))).collect();
    log_event(conn, "INFO", &format!("Repairs of older data finished in {:.1} s ({})", started.elapsed().as_secs_f64(), parts.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_times_are_pythons() {
        assert_eq!(stem("Video 4.mp4"), "Video 4");
        assert_eq!(stem("dir/clip.tar.gz"), "clip.tar");
        assert_eq!(stem(".hidden"), ".hidden");
        assert_eq!(stem("trailing."), "trailing.");
        assert_eq!(suffix_lower(Path::new("/x/Frame.PNG")), ".png");
        assert_eq!(asset_suffix("IMAGE/WEBP"), ".webp");
        assert_eq!(asset_suffix("image/gif"), ".jpg");
        assert_eq!(frame_times_json(0.0), "[]");
        // json.dumps(frame_times(100.0)), from Python
        assert_eq!(
            frame_times_json(100.0),
            "[2.0, 4.742857142857143, 7.485714285714286, 10.228571428571428, 12.97142857142857, 15.714285714285714, 18.457142857142856, 21.2, 23.94285714285714, 26.68571428571429, 29.42857142857143, 32.17142857142857, 34.91428571428571, 37.65714285714286, 40.400000000000006, 43.14285714285714, 45.885714285714286, 48.62857142857143, 51.37142857142858, 54.114285714285714, 56.85714285714286, 59.599999999999994, 62.342857142857135, 65.08571428571427, 67.82857142857142, 70.57142857142857, 73.31428571428572, 76.05714285714285, 78.8, 81.54285714285714, 84.28571428571428, 87.02857142857142, 89.77142857142857, 92.51428571428572, 95.25714285714287, 98.00000000000001]"
        );
        assert_eq!(seconds(0.0), "0.0");
        assert_eq!(seconds(0.014), "0.01");
    }

    #[test]
    fn a_raw_destination_becomes_the_channels_id() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE channels(telegram_id); INSERT INTO channels VALUES('-1001002'),('-1002'),('-5005'),(NULL),(-1007007)")
            .unwrap();
        let ctx = Context {
            stores: crate::settings::Stores {
                secrets: ax_config::secrets::SecretsStore::new(ax_core::vault::Vault { secret: None, key_dir: PathBuf::new(), encrypted_user_files: Vec::new() }, PathBuf::new()),
                provider_keys: PathBuf::new(),
            },
            player_cache_dir: PathBuf::new(),
            thumbnail_dir: PathBuf::new(),
        };
        let mut files = Files::default();
        let run = Run { conn: &conn, ctx: &ctx, files: &mut files, synced_max: 0 };
        for (raw, canonical) in [("1002", "-1001002"), (" 5005 ", "-5005"), ("7007", "-1007007"), ("9", "9"), ("-1001002", "-1001002"), ("staging", "staging")] {
            assert_eq!(run.canonical_destination(raw).unwrap(), canonical, "{raw}");
        }
        assert!(run.canonical_destination("١٢").is_err(), "a digit Python takes and this does not is refused");
    }
}
