//! The asset half of `engines/delivery_pipeline.py`: preparing a local video's reusable frames, contact sheet and playback index before
//! it is sent ([`prepare_local_delivery_assets`]), and handing them to the destination message once Telegram has it
//! ([`register_verified_playback_assets`]). The frames, the index cache and the fingerprints are the app's: an [`AssetHost`].

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ax_db::rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::split::{py_float, py_int};
use crate::{Message, TelegramApi};

/// `preview_prefetch.FRAME_COUNT`: the frames of a contact sheet.
pub const FRAME_COUNT: i64 = 36;

/// A failure of the app's side, as Python's exception: its class and its text.
#[derive(Clone, Debug, PartialEq)]
pub struct AssetError {
    pub class: String,
    pub text: String,
}

impl AssetError {
    pub fn new(class: &str, text: impl Into<String>) -> Self {
        AssetError { class: class.into(), text: text.into() }
    }

    fn runtime(text: impl Into<String>) -> Self {
        Self::new("RuntimeError", text)
    }

    /// `f"{type(exc).__name__}: {exc}"`
    pub fn named(&self) -> String {
        format!("{}: {}", self.class, self.text)
    }
}

impl std::fmt::Display for AssetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl From<ax_db::rusqlite::Error> for AssetError {
    fn from(e: ax_db::rusqlite::Error) -> Self {
        Self::new("DatabaseError", e.to_string())
    }
}

/// What the app does for a delivery's assets: `thumbnail_cache`, `preview_prefetch`, `playback_index_cache`, the fingerprints, the
/// log and the job's activity.
pub trait AssetHost: Sync {
    /// `ensure_local_playback_assets`: the representative still. `meta` is the caller's, as given.
    fn ensure_assets(&self, video: &Path, oshash: Option<&str>, meta: &Value, force: bool, ctx: bool) -> impl Future<Output = Result<PathBuf, AssetError>> + Send;
    /// `ensure_local_playback_contact_sheet`: the 36-frame contact sheet.
    fn ensure_contact_sheet(
        &self,
        video: &Path,
        oshash: Option<&str>,
        meta: &Value,
        force: bool,
        ctx: bool,
        display_filename: Option<&str>,
    ) -> impl Future<Output = Result<PathBuf, AssetError>> + Send;
    /// `local_playback_snapshot_frames_path`: the folder of the video's frames.
    fn frames_dir(&self, video: &Path) -> PathBuf;
    /// `frame_quality_sync`: `ready`, `frame_count`, `corrupt_frames`, …
    fn frame_quality(&self, frames: &Path) -> Result<Value, AssetError>;
    fn save_frame_validation(&self, frames: &Path, quality: &Value) -> Result<bool, AssetError>;
    fn build_grid_sprite(&self, frames: &Path) -> Result<bool, AssetError>;
    /// `oshash_file`; empty for none.
    fn oshash_file(&self, path: &Path) -> Result<String, AssetError>;
    /// `stash_video_phash_from_snapshots`; empty for none.
    fn phash(&self, frames: &Path, duration: f64) -> Result<String, AssetError>;
    /// `prepare_local_file_index`: the staged index (`source_channel`, `message_id`, `source_size`, …), or null.
    fn prepare_index(&self, path: &Path) -> Result<Value, AssetError>;
    /// `config.PLAYER_CACHE_DIR`.
    fn cache_dir(&self) -> PathBuf;
    /// `update_telegram_location`: the destination's file reference kept.
    fn update_location(&self, channel: i64, message_id: i64, message: &Message) -> Result<bool, AssetError>;
    /// `copy_cached_playback_index_assets`.
    fn copy_index(&self, src_channel: i64, src_message: i64, dst_channel: i64, dst_message: i64, size: i64) -> Result<bool, AssetError>;
    /// `remove_local_file_index_stage`.
    fn remove_stage(&self, path: &Path) -> Result<(), AssetError>;
    /// `persist_local_file_index`: the index built again under the destination from the uploaded file.
    fn persist_index(&self, channel: i64, message_id: i64, path: &Path, message: &Message) -> Result<bool, AssetError>;
    /// `db.log(message, level)`.
    fn log(&self, message: &str, level: &str);
    /// `ctx.activity(message, operation=, current_item=, event=, details=, progress=True)`.
    fn activity(&self, message: &str, operation: &str, current_item: &str, event: &str, details: Value);
    /// `datetime.now(timezone.utc).isoformat()`.
    fn now_iso(&self) -> String;
    /// `time.time()`.
    fn now(&self) -> f64;
}

/// `path.stat()` of a regular file that is not empty.
fn regular_size(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().filter(|m| m.is_file() && m.len() > 0).map(|m| m.len())
}

fn mtime_ns(m: &std::fs::Metadata) -> i128 {
    m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos() as i128)
}

/// `str(path.resolve(strict=False))`.
fn resolved(path: &Path) -> String {
    let p = std::fs::canonicalize(path).unwrap_or_else(|_| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()));
    let text = p.to_string_lossy().to_string();
    match text.strip_prefix(r"\\?\") {
        Some(rest) => rest.to_string(),
        None => text,
    }
}

/// The name of a file's prepared-delivery manifest: the SHA-256 of `"{resolved path, casefolded}|{size}|{mtime_ns}"`.
pub fn manifest_key(resolved_path: &str, size: u64, mtime_ns: i128) -> String {
    let token = format!("{}|{size}|{mtime_ns}", ax_core::text::casefold(resolved_path));
    Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Where a file's manifest is kept, by its current size and time.
pub fn manifest_path(root: &Path, path: &Path) -> Option<PathBuf> {
    let m = std::fs::metadata(path).ok()?;
    Some(root.join(format!("{}.json", manifest_key(&resolved(path), m.len(), mtime_ns(&m)))))
}

fn manifest_root<H: AssetHost>(host: &H) -> PathBuf {
    host.cache_dir().join("prepared_delivery_assets")
}

/// Whether a JSON value is false in Python.
fn falsy(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
    }
}

/// `int(value or default)`.
fn int_or(v: Option<&Value>, default: i64) -> Result<i64, AssetError> {
    match v {
        None => Ok(default),
        Some(v) if falsy(v) => Ok(default),
        Some(v) => py_int(v).ok_or_else(|| AssetError::new("ValueError", format!("invalid literal for int() with base 10: {}", shown(v)))),
    }
}

fn shown(v: &Value) -> String {
    match v {
        Value::String(s) => ax_config::pyfmt::py_repr_str(s),
        other => other.to_string(),
    }
}

/// A JSON value as an f-string shows it.
fn py_fmt(v: Option<&Value>) -> String {
    match v {
        None => "0".into(),
        Some(Value::Null) => "None".into(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.into(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn shown_path(p: &Path) -> String {
    p.display().to_string()
}

/// The video's name, as `Path(...).name`.
fn name_of(p: &Path) -> String {
    crate::local_send::path_name(&p.to_string_lossy())
}

/// `prepare_local_delivery_assets(db, video_path, source_oshash=, video_meta=, force=, ctx=, display_filename=)`: the representative
/// still and the 36-frame contact sheet, the frames checked (36, none corrupt) with their receipt and grid sprite written; then, as far
/// as it goes, the uploaded file's fingerprint, perceptual hash and playback index kept in a manifest for
/// [`register_verified_playback_assets`]. With `ctx`, the job's activity is told, and an incomplete precompute is logged.
pub async fn prepare_local_delivery_assets<H: AssetHost>(
    host: &H,
    video_path: &Path,
    source_oshash: Option<&str>,
    video_meta: &Value,
    force: bool,
    ctx: bool,
    display_filename: Option<&str>,
) -> Result<(PathBuf, PathBuf), AssetError> {
    let name = name_of(video_path);
    let meta = if falsy(video_meta) { json!({}) } else { video_meta.clone() };
    let Some(source_bytes) = regular_size(video_path) else {
        return Err(AssetError::runtime(format!("Local video source is missing or empty: {}", shown_path(video_path))));
    };
    if ctx {
        host.activity(
            &format!("Preparing snapshot assets for {name}"),
            "Transfer preparation · snapshots and contact sheet",
            &name,
            "telegram_transfer.assets_prepare_started",
            json!({"source_filename": name, "source_path": shown_path(video_path), "source_bytes": source_bytes, "metadata": meta}),
        );
    }
    let representative = host.ensure_assets(video_path, source_oshash, video_meta, force, ctx).await?;
    let contact_sheet = host.ensure_contact_sheet(video_path, source_oshash, video_meta, force, ctx, display_filename).await?;
    for (label, asset) in [("representative snapshot", &representative), ("36-frame contact sheet", &contact_sheet)] {
        if regular_size(asset).is_none() {
            return Err(AssetError::runtime(format!("Archive X {label} is unavailable for {name}")));
        }
    }
    let frames = host.frames_dir(video_path);
    let quality = host.frame_quality(&frames)?;
    let count = &quality["frame_count"];
    let complete = !falsy(&quality["ready"]) && int_or(Some(count), 0)? == FRAME_COUNT && falsy(&quality["corrupt_frames"]);
    if !complete {
        return Err(AssetError::runtime(format!(
            "Archive X snapshot validation failed for {name}: {}/{} valid frames",
            py_fmt(quality.get("frame_count")),
            FRAME_COUNT
        )));
    }
    if !host.save_frame_validation(&frames, &quality)? {
        return Err(AssetError::runtime(format!("Archive X could not save the 36-frame validation receipt for {name}")));
    }
    if !host.build_grid_sprite(&frames)? {
        return Err(AssetError::runtime(format!("Archive X could not build the 36-frame grid sprite for {name}")));
    }
    if let Err(e) = precompute(host, video_path, &meta) {
        if ctx {
            host.log(&format!("Local delivery playback precompute incomplete for {name}: {}", e.named()), "WARN");
        }
    }
    if ctx {
        let size = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len());
        host.activity(
            &format!("Transfer assets verified for {name}"),
            "Transfer preparation · assets verified",
            &name,
            "telegram_transfer.assets_prepare_completed",
            json!({
                "source_filename": name,
                "representative_path": shown_path(&representative),
                "representative_bytes": size(&representative),
                "contact_sheet_path": shown_path(&contact_sheet),
                "contact_sheet_bytes": size(&contact_sheet),
                "snapshot_frames": 36,
                "contact_sheet_rows": 6,
                "contact_sheet_columns": 6,
                "metadata": meta,
            }),
        );
    }
    Ok((representative, contact_sheet))
}

fn io(e: std::io::Error) -> AssetError {
    let class = match e.kind() {
        std::io::ErrorKind::NotFound => "FileNotFoundError",
        std::io::ErrorKind::PermissionDenied => "PermissionError",
        _ => "OSError",
    };
    AssetError::new(class, e.to_string())
}

/// The uploaded file's fingerprint, perceptual hash and index, kept in its manifest.
fn precompute<H: AssetHost>(host: &H, video_path: &Path, meta: &Value) -> Result<(), AssetError> {
    let upload_hash = host.oshash_file(video_path)?;
    let frames = host.frames_dir(video_path);
    let duration = match meta.get("duration") {
        Some(v) if !falsy(v) => py_float(v).ok_or_else(|| AssetError::new("ValueError", format!("could not convert string to float: {}", shown(v))))?,
        _ => 0.0,
    };
    let phash = host.phash(&frames, duration)?;
    let index_stage = host.prepare_index(video_path)?;
    let stat = std::fs::metadata(video_path).map_err(io)?;
    let root = manifest_root(host);
    std::fs::create_dir_all(&root).map_err(io)?;
    let path = resolved(video_path);
    let key = manifest_key(&path, stat.len(), mtime_ns(&stat));
    let manifest = json!({
        "path": path,
        "size": stat.len(),
        "mtime_ns": mtime_ns(&stat) as i64,
        "uploaded_oshash": upload_hash,
        "video_phash": phash,
        "video_meta": meta,
        "index_stage": if falsy(&index_stage) { json!({}) } else { index_stage },
        "prepared_at": host.now(),
    });
    std::fs::write(root.join(format!("{key}.json")), manifest.to_string()).map_err(io)
}

/// A file's size, where its manifest is kept, and the manifest when it was written for this size and time.
type Inspected = (u64, PathBuf, Option<Map<String, Value>>);

/// `_inspect_prepared_delivery_file`: the file's size and its manifest (`None` when it was written for another size or time, or
/// cannot be read), or `None` for a file that is not there.
fn inspect(path: &Path, root: &Path) -> Option<Inspected> {
    let m = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
    let manifest = root.join(format!("{}.json", manifest_key(&resolved(path), m.len(), mtime_ns(&m))));
    let prepared = std::fs::read_to_string(&manifest).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| match v {
        Value::Object(o) => {
            let fits = |key: &str, want: i128| int_or(Some(o.get(key).unwrap_or(&json!(-1))), 0).ok().map(i128::from) == Some(want);
            (fits("size", m.len() as i128) && fits("mtime_ns", mtime_ns(&m))).then_some(o)
        }
        _ => None,
    });
    Some((m.len(), manifest, prepared))
}

/// Where a delivery came from and what was sent, for [`register_verified_playback_assets`].
pub struct Registration<'a> {
    /// The destination peer (`canonical_peer_id(destination)`), when known.
    pub destination: Option<i64>,
    pub destination_channel: &'a str,
    pub destination_message_id: i64,
    pub source_channel: &'a str,
    pub source_message_id: i64,
    /// The local file uploaded, for a local delivery.
    pub file_path: Option<&'a Path>,
    pub video_meta: &'a Value,
    /// The message the send answered, when the caller has it.
    pub destination_message: Option<&'a Message>,
}

const SOURCE_DETAILS: &str = "SELECT uploaded_oshash,uploaded_probe_json,video_phash,oshash,width,height,duration,fps,bitrate,codec,audio_codec,size,streamable \
                              FROM media WHERE source_channel=? AND source_message_id=? LIMIT 1";
const DETAIL_KEYS: [&str; 9] = ["width", "height", "duration", "fps", "bitrate", "codec", "audio_codec", "size", "streamable"];

/// `_store_verified_delivery_metadata`: the uploaded fingerprint, probe and perceptual hash kept on the destination's row (an empty
/// value keeps what is there), and its catalogue state complete.
fn store_metadata(conn: &Mutex<Connection>, now: &str, uploaded_hash: &str, probe_json: &str, phash: &str, channel: &str, message_id: i64) -> Result<(), AssetError> {
    let db = conn.lock().unwrap_or_else(|p| p.into_inner());
    let tx = db.unchecked_transaction()?;
    tx.execute(
        "UPDATE media SET uploaded_oshash=COALESCE(NULLIF(?,''),uploaded_oshash),uploaded_probe_json=COALESCE(NULLIF(?,''),uploaded_probe_json),\
         video_phash=COALESCE(NULLIF(?,''),video_phash),updated_at=? WHERE source_channel=? AND source_message_id=?",
        params![uploaded_hash, probe_json, phash, now, channel, message_id],
    )?;
    tx.execute(
        "UPDATE resource_state SET catalogue_state='COMPLETE',fingerprint_state=CASE WHEN COALESCE((SELECT oshash FROM media WHERE id=resource_state.media_id),'')<>'' \
         THEN 'COMPLETE' ELSE fingerprint_state END,last_reason=CASE WHEN COALESCE(last_reason,'')='' THEN 'VERIFIED_DELIVERY_PREPARED' ELSE last_reason END,\
         updated_at=? WHERE media_id=(SELECT id FROM media WHERE source_channel=? AND source_message_id=? LIMIT 1)",
        params![now, channel, message_id],
    )?;
    tx.commit()?;
    Ok(())
}

/// A database value as JSON, for the probe of a source row.
fn cell(v: ax_db::rusqlite::types::ValueRef<'_>) -> Value {
    use ax_db::rusqlite::types::ValueRef;
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
        ValueRef::Blob(b) => json!(String::from_utf8_lossy(b)),
    }
}

/// `str(value or "")` of a database value.
fn text_or_empty(v: &Value) -> String {
    if falsy(v) {
        String::new()
    } else {
        py_fmt(Some(v))
    }
}

/// `json.dumps(value, ensure_ascii=False, separators=(",", ":"))`.
fn compact(v: &Value) -> String {
    v.to_string()
}

/// `register_verified_playback_assets(db, client, destination, destination_channel, destination_message_id, …)`: the destination
/// message's file location kept, and the playback index made for it without downloading anything. A local upload copies the index
/// staged before the send (or builds it again from the same file when the copy fails); a Telegram-to-Telegram copy clones the
/// source's. The fingerprints and probe go on the destination's row. What fails on the way is logged, not raised; the answer says
/// what was done.
pub async fn register_verified_playback_assets<T: TelegramApi, H: AssetHost>(api: Option<&T>, host: &H, conn: &Mutex<Connection>, r: &Registration<'_>) -> Value {
    let mut result = Map::new();
    for key in ["location_saved", "index_copied", "prepared_manifest"] {
        result.insert(key.into(), json!(false));
    }
    let channel = match r.destination {
        Some(d) => d.to_string(),
        None => ax_core::scene_parser::py_strip(r.destination_channel).to_string(),
    };
    let message_id = r.destination_message_id;
    let digits = channel.strip_prefix('-').unwrap_or(&channel);
    let channel_id = digits.parse::<i64>().ok().filter(|_| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()));
    let (Some(_), true) = (channel_id, message_id > 0) else { return Value::Object(result) };
    let channel_id: i64 = channel.parse().unwrap_or(0);
    let mut message = r.destination_message.filter(|m| m.id == message_id).cloned();
    // Python asks `get_messages(destination, …)`; with no destination entity that fails before Telegram is asked, and no message is read.
    if message.is_none() {
        if let (Some(api), Some(peer)) = (api, r.destination) {
            message = api.messages(peer, &[message_id]).await.ok().and_then(|found| found.into_iter().flatten().next());
        }
    }
    if let Some(m) = &message {
        match host.update_location(channel_id, message_id, m) {
            Ok(saved) => {
                result.insert("location_saved".into(), json!(saved));
            }
            Err(e) => host.log(&format!("Verified delivery location persistence failed for {channel}:{message_id}: {}", e.named()), "WARN"),
        }
    }
    if let Err(e) = hand_over(host, conn, r, &channel, channel_id, message_id, message.as_ref(), &mut result) {
        host.log(&format!("Verified delivery playback-cache registration incomplete: {}", e.named()), "WARN");
    }
    Value::Object(result)
}

#[allow(clippy::too_many_arguments)]
fn hand_over<H: AssetHost>(
    host: &H,
    conn: &Mutex<Connection>,
    r: &Registration<'_>,
    channel: &str,
    channel_id: i64,
    message_id: i64,
    message: Option<&Message>,
    result: &mut Map<String, Value>,
) -> Result<(), AssetError> {
    let size = message.and_then(|m| m.document.as_ref()).map_or(0, |d| d.size);
    let flag = |result: &Map<String, Value>, key: &str| result.get(key).and_then(Value::as_bool).unwrap_or(false);
    let rebuilt = |result: &mut Map<String, Value>, path: &Path, file_size: i64| -> Result<(), AssetError> {
        if !flag(result, "index_copied") && size > 0 && size == file_size {
            let ok = match message {
                Some(m) => host.persist_index(channel_id, message_id, path, m)?,
                None => false,
            };
            result.insert("index_rebuilt_from_uploaded_file".into(), json!(ok));
            result.insert("index_copied".into(), json!(ok));
        }
        Ok(())
    };
    let root = manifest_root(host);
    let path = r.file_path.map(expand_user);
    let info = path.as_deref().and_then(|p| inspect(p, &root));
    let (uploaded_hash, probe_json, phash) = match (&path, info) {
        (Some(path), Some((file_size, manifest, Some(prepared)))) => {
            let file_size = file_size as i64;
            let stage = prepared.get("index_stage").filter(|v| !falsy(v)).cloned().unwrap_or_else(|| json!({}));
            let stage_cid = int_or(stage.get("source_channel"), 0)?;
            let stage_mid = int_or(stage.get("message_id"), 0)?;
            let stage_size = int_or(Some(stage.get("source_size").unwrap_or(&json!(file_size))), file_size)?;
            if stage_mid != 0 && (size == 0 || size == stage_size) {
                let copied = host.copy_index(stage_cid, stage_mid, channel_id, message_id, stage_size)?;
                result.insert("index_copied".into(), json!(copied));
                if copied {
                    host.remove_stage(path)?;
                }
            }
            let uploaded_hash = text_or_empty(prepared.get("uploaded_oshash").unwrap_or(&Value::Null));
            let phash = text_or_empty(prepared.get("video_phash").unwrap_or(&Value::Null));
            let meta = prepared.get("video_meta").filter(|v| !falsy(v)).or(Some(r.video_meta).filter(|v| !falsy(v))).cloned().unwrap_or_else(|| json!({}));
            result.insert("prepared_manifest".into(), json!(true));
            rebuilt(result, path, file_size)?;
            if flag(result, "index_copied") {
                match std::fs::remove_file(&manifest) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(io(e)),
                }
            }
            (uploaded_hash, compact(&meta), phash)
        }
        (Some(path), Some((file_size, _, None))) => {
            let file_size = file_size as i64;
            let stage = host.prepare_index(path)?;
            let copied = if falsy(&stage) {
                false
            } else {
                host.copy_index(int_or(stage.get("source_channel"), 0)?, int_or(stage.get("message_id"), 0)?, channel_id, message_id, file_size)?
            };
            result.insert("index_copied".into(), json!(copied));
            rebuilt(result, path, file_size)?;
            let uploaded_hash = host.oshash_file(path)?;
            let duration = match r.video_meta.get("duration") {
                Some(v) if !falsy(v) => py_float(v).unwrap_or(0.0),
                _ => 0.0,
            };
            let phash = host.phash(&host.frames_dir(path), duration)?;
            let meta = if falsy(r.video_meta) { json!({}) } else { r.video_meta.clone() };
            if !falsy(&stage) {
                host.remove_stage(path)?;
            }
            (uploaded_hash, compact(&meta), phash)
        }
        _ => {
            let source_message_id = r.source_message_id;
            let src = ax_core::scene_parser::py_strip(r.source_channel);
            let src_digits = src.strip_prefix('-').unwrap_or(src);
            if !src_digits.is_empty() && src_digits.bytes().all(|b| b.is_ascii_digit()) && source_message_id > 0 && size > 0 {
                let copied = host.copy_index(src.parse().unwrap_or(0), source_message_id, channel_id, message_id, size)?;
                result.insert("index_copied".into(), json!(copied));
            }
            let row = {
                let db = conn.lock().unwrap_or_else(|p| p.into_inner());
                db.query_row(SOURCE_DETAILS, params![r.source_channel, source_message_id], |row| {
                    (0..13).map(|i| row.get_ref(i).map(cell)).collect::<Result<Vec<Value>, _>>()
                })
                .optional()?
            };
            match row {
                Some(v) => {
                    let uploaded = if falsy(&v[0]) { &v[3] } else { &v[0] };
                    let mut probe = text_or_empty(&v[1]);
                    if probe.is_empty() {
                        let mut details = Map::new();
                        for (i, key) in DETAIL_KEYS.iter().enumerate() {
                            details.insert((*key).into(), v[4 + i].clone());
                        }
                        probe = compact(&Value::Object(details));
                    }
                    (text_or_empty(uploaded), probe, text_or_empty(&v[2]))
                }
                None => (String::new(), String::new(), String::new()),
            }
        }
    };
    if let Some(m) = message {
        if let Ok(saved) = host.update_location(channel_id, message_id, m) {
            let before = flag(result, "location_saved");
            result.insert("location_saved".into(), json!(saved || before));
        }
    }
    store_metadata(conn, &host.now_iso(), &uploaded_hash, &probe_json, &phash, channel, message_id)
}

/// `Path(text).expanduser()`.
fn expand_user(p: &Path) -> PathBuf {
    let text = p.to_string_lossy();
    match text.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\') => {
            let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_default();
            home.join(rest.trim_start_matches(['/', '\\']))
        }
        _ => p.to_path_buf(),
    }
}
