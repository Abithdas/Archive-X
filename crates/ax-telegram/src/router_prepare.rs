//! The smart router's steps around a send (`media_manager/mm_smart_router.py`: `_store_delivery_representative_snapshot`,
//! `_prepare_transfer_catalogue_caption`, `_prepare_manager_video_delivery`, `_cleanup_verified_delivery_artifacts`).
//!
//! Before a send the video's caption is built from the catalogue, after its OSHASH is made sure of and the metadata providers are
//! asked (a filename-only match is used for this caption while staying a suggestion in the catalogue). After a verified send the
//! destination's library is seeded with a representative still, never the grid, and the delivery-only files are cleared. None of
//! these steps stops a send: each failure is printed or logged and the send goes on.

use std::path::Path;

use ax_config::pyfmt::{py_int_str, py_repr_str, py_strip, py_truthy};
use serde_json::{json, Map, Value};

use crate::duplicate_finder::Chan;
use crate::router_delivery::caption_values_with_provider_match;
use crate::smart_router::RouterMsg;
use crate::thumbnail_capture::PyError;

/// What the steps ask of the app (the database, the thumbnail cache, the metadata pipeline and the caption template).
pub trait PrepareHost {
    /// `MEDIA_MANAGER_DB is not None`
    fn has_db(&self) -> bool;
    /// `canonical_peer_id(entity)`
    fn peer_id(&self, entity: &Chan) -> Result<String, PyError>;
    /// `local_playback_snapshot_path(path)`
    fn local_snapshot_path(&self, video: &Path) -> Result<std::path::PathBuf, PyError>;
    /// `playback_snapshot_cached_sync(db, channel_id, message_id)`: the representative still.
    fn snapshot_cached(&self, channel_id: i64, message_id: i64) -> Result<Option<Vec<u8>>, PyError>;
    /// `_store_thumb_sync(db, destination, video_id, thumb_id, "image/jpeg", 0, 0, data, "playback-snapshot", False)`
    fn store_thumb(&self, destination: &str, video_id: i64, thumb_id: Option<i64>, data: &[u8]) -> Result<(), PyError>;
    /// `copy_delivery_preview_frames(db, destination_channel=, destination_video_message_id=, source_row=None, file_path=path)`
    fn copy_frames_local(&self, destination: &str, video_id: i64, video: &Path) -> Result<(), PyError>;
    /// `SELECT * FROM media WHERE source_channel=? AND source_message_id=? LIMIT 1`
    fn media_row(&self, channel: &str, message_id: i64) -> Result<Option<Map<String, Value>>, PyError>;
    /// `copy_delivery_preview_frames(db, destination_channel=, destination_video_message_id=, source_row=row)`
    fn copy_frames_source(&self, destination: &str, video_id: i64, row: &Map<String, Value>) -> Result<(), PyError>;
    /// `db.log(text, "WARN")`
    fn log_warn(&self, text: &str) -> Result<(), PyError>;
    /// `SELECT oshash FROM media WHERE source_channel=? AND source_message_id=? LIMIT 1`: the column of the row, if there is one.
    fn stored_oshash(&self, channel: &str, message_id: i64) -> Result<Option<Value>, PyError>;
    /// `oshash_file(path)`
    fn oshash_file(&self, video: &Path) -> Result<String, PyError>;
    /// `oshash_from_source(DirectTelegramRangeSource(client, message, loop, fingerprint_lane=True))`
    fn oshash_telegram(&self, message: &RouterMsg) -> Result<String, PyError>;
    /// `UPDATE media SET oshash=?,updated_at=? WHERE source_channel=? AND source_message_id=?` and commit.
    fn save_oshash(&self, oshash: &str, channel: &str, message_id: i64) -> Result<(), PyError>;
    /// `identify_video(db, channel_id=, message_id=, filename=, oshash=, force=False, suggest_only=False)`
    fn identify(&self, channel_id: i64, message_id: i64, filename: &str, oshash: Option<&str>) -> Result<Value, PyError>;
    /// `_video_fields(db, channel_id, message_id, message)`
    fn video_fields(&self, channel_id: i64, message_id: i64, message: &RouterMsg) -> Result<Map<String, Value>, PyError>;
    /// `render_caption(sender_settings(db)["template"], values, 1024)`
    fn render_caption(&self, values: &Map<String, Value>) -> Result<String, PyError>;
    /// `cleanup_telegram_delivery_contact_sheet(channel_id, message_id)`
    fn cleanup_telegram_sheet(&self, channel_id: i64, message_id: i64) -> Result<(), PyError>;
    /// `cleanup_local_generated_snapshot_set(db, path)`
    fn cleanup_local_snapshot_set(&self, video: &Path) -> Result<(), PyError>;
    /// `cleanup_local_delivery_artifacts(path)`
    fn cleanup_local_artifacts(&self, video: &Path) -> Result<(), PyError>;
    /// `print(line)`
    fn print(&self, line: &str);
}

/// `int(text)`, failing as Python's does.
fn int_of(text: &str) -> Result<i64, PyError> {
    py_int_str(text).map_err(|_| ("ValueError".into(), format!("invalid literal for int() with base 10: {}", py_repr_str(text))))
}

/// `int(canonical_peer_id(entity))`
fn channel_of<H: PrepareHost>(host: &H, entity: &Chan) -> Result<i64, PyError> {
    int_of(&host.peer_id(entity)?)
}

/// A still that is a file of at least 256 bytes.
fn still_at(path: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(path).ok()?;
    (meta.is_file() && meta.len() >= 256).then(|| std::fs::read(path).ok()).flatten()
}

/// `_store_delivery_representative_snapshot(...)`'s inputs.
#[derive(Clone, Debug)]
pub struct StillRequest<'a> {
    pub destination: &'a Chan,
    pub destination_video_id: i64,
    /// 0 for none.
    pub destination_thumb_id: i64,
    pub source: Option<&'a Chan>,
    pub source_video: Option<&'a RouterMsg>,
    /// The contact sheet the selector wrote; its representative still lies beside it.
    pub generated_sheet: Option<&'a Path>,
    pub local_video_path: Option<&'a Path>,
}

/// `_store_delivery_representative_snapshot(...)`: the destination's library seeded with a representative still (from beside the
/// sheet, else the local file's, else the source's saved one) and the timeline frames handed over; whether a still was stored.
pub fn store_delivery_representative_snapshot<H: PrepareHost>(host: &H, r: &StillRequest) -> Result<bool, PyError> {
    if !host.has_db() {
        return Ok(false);
    }
    let mut data = r.generated_sheet.and_then(|sheet| {
        let stem = sheet.file_stem()?.to_string_lossy().into_owned();
        let stem = stem.strip_suffix("_contact-sheet").unwrap_or(&stem);
        still_at(&sheet.with_file_name(format!("{stem}_representative.jpg")))
    });
    if data.is_none() {
        if let Some(local) = r.local_video_path {
            data = host.local_snapshot_path(local).ok().and_then(|p| still_at(&p));
        }
    }
    let source_key = match r.source {
        Some(s) => host.peer_id(s).unwrap_or_else(|_| if s.id != 0 { s.id.to_string() } else { String::new() }),
        None => String::new(),
    };
    if data.is_none() {
        if let (Some(_), Some(video)) = (r.source, r.source_video) {
            data = int_of(&source_key).and_then(|ch| host.snapshot_cached(ch, video.msg.id)).ok().flatten();
        }
    }
    let Some(data) = data.filter(|d| !d.is_empty()) else { return Ok(false) };
    let destination = host.peer_id(r.destination)?;
    let thumb = (r.destination_thumb_id != 0).then_some(r.destination_thumb_id);
    host.store_thumb(&destination, r.destination_video_id, thumb, &data)?;
    let handoff = || -> Result<(), PyError> {
        if let Some(local) = r.local_video_path {
            host.copy_frames_local(&destination, r.destination_video_id, local)?;
        }
        if let (None, false, Some(video)) = (r.local_video_path, source_key.is_empty(), r.source_video) {
            let row = host.media_row(&source_key, video.msg.id)?.unwrap_or_else(|| {
                let mut m = Map::new();
                m.insert("source_channel".into(), json!(source_key));
                m.insert("source_message_id".into(), json!(video.msg.id));
                m
            });
            host.copy_frames_source(&destination, r.destination_video_id, &row)?;
        }
        Ok(())
    };
    if let Err((class, text)) = handoff() {
        let _ = host.log_warn(&format!("Destination timeline frame handoff deferred: {class}: {text}"));
    }
    Ok(true)
}

/// `_prepare_transfer_catalogue_caption(db, source, source_video)`: the caption from what the catalogue already holds, or none.
pub fn prepare_transfer_catalogue_caption<H: PrepareHost>(host: &H, source: &Chan, video: &RouterMsg) -> Result<String, PyError> {
    if !host.has_db() {
        return Ok(String::new());
    }
    let channel_id = channel_of(host, source)?;
    match host.video_fields(channel_id, video.msg.id, video).and_then(|v| host.render_caption(&v)) {
        Ok(caption) => Ok(caption),
        Err((class, text)) => {
            host.print(&format!("  Persisted catalogue caption unavailable; sending without caption: {class}: {text}"));
            Ok(String::new())
        }
    }
}

/// `str(value or "").strip()` of a saved OSHASH.
fn saved_text(v: &Value) -> String {
    match v {
        Value::String(s) => py_strip(s).to_string(),
        v if !py_truthy(v) => String::new(),
        Value::Bool(true) => "True".into(),
        other => py_strip(&other.to_string()).to_string(),
    }
}

/// `_prepare_manager_video_delivery(client, db, source, source_video, local_video_path)`: the caption for a send, after the video's
/// OSHASH is made sure of (made from the local file, or from two ranges of the Telegram video, and saved) and the providers asked.
pub fn prepare_manager_video_delivery<H: PrepareHost>(host: &H, source: &Chan, video: &RouterMsg, local_video_path: Option<&Path>) -> Result<String, PyError> {
    if !host.has_db() {
        return Ok(String::new());
    }
    let channel_id = channel_of(host, source)?;
    let channel = channel_id.to_string();
    let message_id = video.msg.id;
    let filename = video.msg.safe_video_name();
    let mut oshash: Option<String> = host.stored_oshash(&channel, message_id).ok().flatten().map(|v| saved_text(&v));
    if oshash.as_deref().is_none_or(str::is_empty) {
        let made = (|| -> Result<(), PyError> {
            let hash = match local_video_path {
                Some(local) => {
                    let h = host.oshash_file(local)?;
                    host.print(&format!("  Metadata fingerprint: OSHASH={h} (local HIFI file)"));
                    h
                }
                None => {
                    let h = host.oshash_telegram(video)?;
                    host.print(&format!("  Metadata fingerprint: OSHASH={h}"));
                    h
                }
            };
            oshash = Some(hash.clone());
            host.save_oshash(&hash, &channel, message_id)
        })();
        if let Err((class, text)) = made {
            host.print(&format!("  OSHASH unavailable; provider filename parsing will be attempted: {class}: {text}"));
        }
    }
    let matched = match host.identify(channel_id, message_id, &filename, oshash.as_deref()) {
        Ok(m) => Some(m),
        Err((class, text)) => {
            host.print(&format!("  Metadata/API check unavailable; using current catalogue data: {class}: {text}"));
            None
        }
    };
    let caption = host.video_fields(channel_id, message_id, video).and_then(|values| {
        let best = matched.as_ref().and_then(Value::as_object).and_then(|m| m.get("best")).filter(|b| py_truthy(b));
        let values = match best {
            Some(best) => caption_values_with_provider_match(&values, Some(best))?,
            None => values,
        };
        host.render_caption(&values)
    });
    match caption {
        Ok(c) => Ok(c),
        Err((class, text)) => {
            host.print(&format!("  Caption build unavailable; sending without caption: {class}: {text}"));
            Ok(String::new())
        }
    }
}

/// `_cleanup_verified_delivery_artifacts(source, source_video, local_video_path=, db=, temporary_local_video=)`: the delivery-only
/// contact sheet cleared, and a local file's delivery files (all of its snapshots, when the file was a temporary copy).
pub fn cleanup_verified_delivery_artifacts<H: PrepareHost>(
    host: &H,
    source: Option<&Chan>,
    video: Option<&RouterMsg>,
    local_video_path: Option<&Path>,
    temporary_local_video: bool,
) {
    let run = || -> Result<(), PyError> {
        let channel_id = match source {
            Some(s) => channel_of(host, s)?,
            None => 0,
        };
        let message_id = video.map(|v| v.msg.id).unwrap_or(0);
        if channel_id != 0 && message_id != 0 {
            host.cleanup_telegram_sheet(channel_id, message_id)?;
        }
        if let Some(local) = local_video_path {
            if temporary_local_video && host.has_db() {
                host.cleanup_local_snapshot_set(local)?;
            } else {
                host.cleanup_local_artifacts(local)?;
            }
        }
        Ok(())
    };
    if let Err((class, text)) = run() {
        host.print(&format!("  WARNING: verified transfer auxiliary-file cleanup incomplete: {class}: {text}"));
    }
}
