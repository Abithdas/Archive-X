//! The Telegram half of `engines/delivery_pipeline.py`, the delivery facade of Upload Local Files, Content Automation and transfers:
//! sending a local video by the oversized-file policy ([`send_local_video`]), publishing its contact sheet ([`publish_snapshot`]),
//! and checking what Telegram kept ([`verify_delivery`], [`verify_split_delivery`]), with `media_utils`'s `upload_thumbnail_document`
//! and `verify_destination_pair`. Preparing the assets and handing the playback caches over are the next batch.

use std::future::Future;
use std::path::{Path, PathBuf};

use ax_config::pyfmt::py_repr_str;
use serde_json::Value;

use crate::cover::{is_image_message, message_has_custom_cover};
use crate::limits::{human_size, normalize_oversized_file_policy};
use crate::local_send::{path_name, send_local_thumbnail_document, send_local_video_with_cover, LocalVideo, ProbeFn, SendError, Uploader, VideoMeta};
use crate::media_names::canonical_media_key;
use crate::part_upload::{PartPacing, ProgressFn};
use crate::send_retry::{flood_wait_seconds, Pause};
use crate::split::py_int;
use crate::split_send::{send_split_local_video, PartFn, SplitDelivery, SplitTools, SplitUpload};
use crate::{Message, TelegramApi, TelegramError};
use ax_core::scene_parser::py_strip;

/// `FLOODWAIT_INLINE_MAX_SECONDS`: the longest FloodWait waited out inside a send.
pub const FLOODWAIT_INLINE_MAX_SECONDS: i64 = 90;

async fn one<T: TelegramApi>(api: &T, peer: i64, id: i64) -> Result<Option<Message>, TelegramError> {
    Ok(api.messages(peer, &[id]).await?.into_iter().next().flatten())
}

/// `media_utils.message_filename`: the message's file name as Telegram gives it, stripped.
fn message_filename(m: &Message) -> String {
    m.document.as_ref().map(|d| py_strip(&d.name).to_string()).unwrap_or_default()
}

/// `media_utils.canonical_thumbnail_name`: the video's name with `.jpg` after it.
pub fn canonical_thumbnail_name(video_name: &str) -> String {
    format!("{}.jpg", path_name(py_strip(video_name)))
}

/// Telegram shortens long names and drops brackets: a name is still the one expected when its letters and digits (24 or more) begin
/// the expected name's.
fn shortened_ok(expected_key: &str, actual_key: &str) -> bool {
    let (exp, act) = (expected_key.replace(' ', ""), actual_key.replace(' ', ""));
    act.chars().count() >= 24 && exp.starts_with(&act)
}

/// `media_utils.verify_destination_pair(client, destination, video_id, thumbnail_id, …)`: before the source is cleaned up, the video
/// (a native video when `require_native_video`, with a custom cover when `require_native_cover`, under the expected name) and the
/// image after it (under the video's name with `.jpg`, when Telegram gives it a name). The answer is whether it holds, and why not.
pub async fn verify_destination_pair<T: TelegramApi>(
    api: &T,
    peer: i64,
    video_id: i64,
    thumbnail_id: i64,
    expected_video_name: &str,
    require_native_video: bool,
    require_native_cover: bool,
) -> (bool, String) {
    let video = match one(api, peer, video_id).await {
        Ok(Some(v)) => v,
        Ok(None) => return (false, format!("destination video msg {video_id} not found")),
        Err(e) => return (false, format!("error checking destination video: {e}")),
    };
    if require_native_video && !video.document.as_ref().is_some_and(|d| d.video.is_some()) {
        return (false, format!("destination msg {video_id} is not a native video"));
    }
    if require_native_cover && !message_has_custom_cover(&video) {
        return (false, format!("destination video msg {video_id} has no verified custom cover"));
    }
    if !expected_video_name.is_empty() {
        let actual = message_filename(&video);
        let (exp_key, act_key) = (canonical_media_key(expected_video_name), canonical_media_key(&actual));
        if !exp_key.is_empty() && !act_key.is_empty() && exp_key != act_key && !shortened_ok(&exp_key, &act_key) {
            return (false, format!("filename mismatch: expected {}, got {}", py_repr_str(expected_video_name), py_repr_str(&actual)));
        }
    }
    let thumb = match one(api, peer, thumbnail_id).await {
        Ok(Some(t)) => t,
        Ok(None) => return (false, format!("destination thumbnail msg {thumbnail_id} not found")),
        Err(e) => return (false, format!("error checking destination thumbnail: {e}")),
    };
    if !is_image_message(&thumb) {
        return (false, format!("destination thumbnail msg {thumbnail_id} is not an image"));
    }
    if thumb.id <= video_id {
        return (false, format!("thumbnail msg {thumbnail_id} is not after video msg {video_id}"));
    }
    if !expected_video_name.is_empty() {
        let expected_thumb = canonical_thumbnail_name(expected_video_name);
        let actual_thumb = message_filename(&thumb);
        if !actual_thumb.is_empty() {
            let (exp_key, act_key) = (canonical_media_key(&expected_thumb), canonical_media_key(&actual_thumb));
            if exp_key != act_key && !shortened_ok(&exp_key, &act_key) {
                return (false, format!("thumbnail filename mismatch: expected {}, got {}", py_repr_str(&expected_thumb), py_repr_str(&actual_thumb)));
            }
        }
    }
    (true, "ok".into())
}

/// `verify_delivery`: a delivered pair, the video native and with its custom cover.
pub async fn verify_delivery<T: TelegramApi>(api: &T, peer: i64, video_id: i64, snapshot_id: i64, expected_name: &str) -> (bool, String) {
    verify_destination_pair(api, peer, video_id, snapshot_id, expected_name, true, true).await
}

/// `split_verification_is_definite_failure(reason)`: a reason that is neither success nor a failed check (which a later check may
/// pass) is a split that is wrong.
pub fn split_verification_is_definite_failure(reason: &str) -> bool {
    let value = py_strip(reason).to_lowercase();
    if value.is_empty() || value.starts_with("all split volumes are present and verified") {
        return false;
    }
    !value.starts_with("could not verify split volumes:")
}

/// `str(value or "")` of a JSON value.
fn py_text(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => String::new(),
        Some(other) => other.to_string(),
    }
}

/// `int(value or 0)` of a JSON value; `None` where Python's `int` raises.
fn py_int_or_zero(v: Option<&Value>) -> Option<i64> {
    match v {
        None | Some(Value::Null) => Some(0),
        Some(Value::String(s)) if s.is_empty() => Some(0),
        Some(v) => py_int(v),
    }
}

fn unreadable(v: Option<&Value>) -> String {
    let shown = match v {
        Some(Value::String(s)) => py_repr_str(s),
        Some(other) => other.to_string(),
        None => "None".into(),
    };
    format!("Could not verify split volumes: ValueError: invalid literal for int() with base 10: {shown}")
}

/// `verify_split_delivery(client, destination, split_data)`: every volume of a split upload read back from Telegram, in order, under
/// its expected name (the playable `Movie.part01.mp4` or the older `Movie.mp4.001`) and with its size, and their sizes adding up to
/// the original's.
pub async fn verify_split_delivery<T: TelegramApi>(api: &T, peer: i64, split_data: &Value) -> (bool, String) {
    let field = |v: &Value, key: &str| v.as_object().and_then(|o| o.get(key)).cloned();
    let logical_name = path_name(&py_text(field(split_data, "logical_filename").as_ref()));
    let mut parts: Vec<Value> = match field(split_data, "parts") {
        Some(Value::Array(p)) => p,
        _ => Vec::new(),
    };
    let total = field(split_data, "total_size");
    let Some(total_size) = py_int_or_zero(total.as_ref()) else { return (false, unreadable(total.as_ref())) };
    if logical_name.is_empty() || parts.is_empty() || total_size <= 0 {
        return (false, "Split upload checkpoint is missing its logical filename, parts, or total size".into());
    }
    let mut indices = Vec::with_capacity(parts.len());
    for p in &parts {
        let v = field(p, "part_index");
        match py_int_or_zero(v.as_ref()) {
            Some(i) => indices.push(i),
            None => return (false, unreadable(v.as_ref())),
        }
    }
    let mut order: Vec<usize> = (0..parts.len()).collect();
    order.sort_by_key(|&i| indices[i]);
    parts = order.iter().map(|&i| parts[i].clone()).collect();
    indices = order.iter().map(|&i| indices[i]).collect();
    if indices != (1..=parts.len() as i64).collect::<Vec<_>>() {
        return (false, "Split upload checkpoint has missing or duplicate volume numbers".into());
    }
    let mut sum_sizes = 0;
    for (part, index) in parts.iter().zip(indices) {
        let (mid, size) = (field(part, "message_id"), field(part, "size_bytes"));
        let Some(message_id) = py_int_or_zero(mid.as_ref()) else { return (false, unreadable(mid.as_ref())) };
        let saved_name = path_name(&py_text(field(part, "telegram_filename").as_ref()));
        let expected_name = ax_core::split_names::split_part_expected_name(&logical_name, index, &saved_name);
        let Some(expected_size) = py_int_or_zero(size.as_ref()) else { return (false, unreadable(size.as_ref())) };
        if message_id <= 0 || expected_size <= 0 || saved_name != expected_name {
            return (false, format!("Invalid split volume checkpoint for {expected_name}"));
        }
        let message = match one(api, peer, message_id).await {
            Ok(Some(m)) => m,
            Ok(None) => return (false, format!("Telegram split volume is missing: {expected_name} (message {message_id})")),
            Err(e) => return (false, format!("Could not verify split volumes: {}: {e}", crate::safe_move::telegram_class(&e))),
        };
        let actual_name = message.document.as_ref().map(|d| path_name(&d.name)).unwrap_or_default();
        let actual_size = message.document.as_ref().map_or(0, |d| d.size);
        if actual_name != expected_name || actual_size != expected_size {
            return (
                false,
                format!("Telegram split volume mismatch for {expected_name}: name={}, size={actual_size}, expected={expected_size}", py_repr_str(&actual_name)),
            );
        }
        sum_sizes += actual_size;
    }
    if sum_sizes != total_size {
        return (false, format!("Split volume byte total {sum_sizes} does not match original size {total_size}"));
    }
    (true, "All split volumes are present and verified".into())
}

fn read(path: &Path) -> Result<Vec<u8>, SendError> {
    std::fs::read(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => SendError::Missing(format!("[Errno 2] No such file or directory: {}", py_repr_str(&path.to_string_lossy()))),
        _ => SendError::Runtime(e.to_string()),
    })
}

/// `media_utils.upload_thumbnail_document(client, entity, path, file_name=)`: the contact sheet sent after a video as a document, under
/// `file_name` (the video's name) or its own. A FloodWait of up to [`FLOODWAIT_INLINE_MAX_SECONDS`] is waited out (a second longer)
/// and the send made once more.
pub async fn upload_thumbnail_document<T: TelegramApi, P: Pause>(api: &T, pause: &P, peer: i64, path: &Path, file_name: Option<&str>) -> Result<Message, SendError> {
    let bytes = read(path)?;
    let name = match file_name.filter(|n| !n.is_empty()) {
        Some(n) => path_name(n),
        None => path_name(&path.to_string_lossy()),
    };
    match api.send_document(peer, &name, &bytes, "").await {
        Ok(m) => Ok(m),
        Err(e) => {
            let wait = flood_wait_seconds(&e);
            if wait == 0 || wait > FLOODWAIT_INLINE_MAX_SECONDS {
                return Err(SendError::Telegram(e));
            }
            pause.sleep((wait + 1) as f64).await;
            api.send_document(peer, &name, &bytes, "").await.map_err(SendError::Telegram)
        }
    }
}

/// `publish_snapshot(client, destination, snapshot_path, file_name=, message_random_id=, baseline_message_id=)`: with a request id,
/// the contact sheet sent so a lost answer is reconciled ([`send_local_thumbnail_document`], told `progress`); without one, as a plain
/// document (which reports none).
#[allow(clippy::too_many_arguments)]
pub async fn publish_snapshot<T: TelegramApi, P: Pause, G: PartPacing>(
    api: &T,
    up: &Uploader<'_, P, G>,
    peer: i64,
    snapshot_path: &Path,
    file_name: Option<&str>,
    message_random_id: Option<i64>,
    baseline_message_id: Option<i64>,
    progress: Option<&ProgressFn<'_>>,
) -> Result<Message, SendError> {
    match message_random_id {
        Some(id) => {
            let name = file_name.filter(|n| !n.is_empty()).map(str::to_string).unwrap_or_else(|| path_name(&snapshot_path.to_string_lossy()));
            send_local_thumbnail_document(api, up, peer, snapshot_path, &name, id, baseline_message_id, progress).await
        }
        None => upload_thumbnail_document(api, up.sending.pause, peer, snapshot_path, file_name).await,
    }
}

/// FFmpeg, for the Optimize policy: `uploader.ffmpeg_tools` and `size_optimizer.optimize_for_limit`.
pub trait Optimizer: Sync {
    /// FFmpeg's path, when it is installed.
    fn ffmpeg(&self) -> Option<String>;

    /// A copy of `src` in `out_dir` re-encoded to fit `limit` bytes, and what was done (`encoder`, …). Progress goes to `report`.
    fn optimize(&self, ffmpeg: &str, src: &Path, out_dir: &Path, limit: i64, report: &mut dyn FnMut(String)) -> impl Future<Output = Result<(PathBuf, Value), SendError>>;
}

/// What [`send_local_video`] sent: one video message, or the volumes of a split one.
#[derive(Debug)]
pub enum Delivered {
    Video(Message),
    Split(SplitDelivery),
}

/// A local video to deliver, with what the workflow chose.
pub struct LocalDelivery<'a> {
    pub path: &'a Path,
    /// The contact sheet, sent as the video's cover.
    pub snapshot_path: &'a Path,
    pub caption: &'a str,
    pub meta: &'a VideoMeta,
    pub file_name: &'a str,
    /// An older configuration's choice, when no policy is given.
    pub split_upload: bool,
    pub oversized_file_policy: Option<&'a str>,
    pub split_group_id: Option<&'a str>,
    pub part_callback: Option<&'a PartFn<'a>>,
    pub message_random_id: Option<i64>,
    pub baseline_message_id: Option<i64>,
    /// `(bytes acknowledged, size)` of the video, or of all its volumes (`progress_callback`).
    pub progress: Option<&'a ProgressFn<'a>>,
}

fn status<P: Pause, G: PartPacing>(up: &Uploader<'_, P, G>, message: &str) {
    if let Some(say) = up.sending.status {
        say(message, 0);
    }
}

/// `send_local_video(client, destination, video_path, snapshot_path, …)`: a video within the account's safe upload limit is sent with
/// its cover. Above it, the policy decides: Skip refuses, Split sends verified numbered volumes, and Optimize (the default) sends a
/// re-encoded copy made in a temporary folder, the source left as it is.
pub async fn send_local_video<T: TelegramApi, P: Pause, G: PartPacing, S: SplitTools, O: Optimizer>(
    api: &T,
    up: &Uploader<'_, P, G>,
    tools: &S,
    optimizer: &O,
    peer: i64,
    how: &LocalDelivery<'_>,
    probe: &ProbeFn<'_>,
) -> Result<Delivered, SendError> {
    let policy = up.policy.lock().await.get(api, up.profile, up.now).await;
    let size = match std::fs::metadata(how.path) {
        Ok(m) => m.len() as i64,
        Err(_) => return Err(SendError::Missing(format!("[Errno 2] No such file or directory: {}", py_repr_str(&how.path.to_string_lossy())))),
    };
    let mode = normalize_oversized_file_policy(how.oversized_file_policy.unwrap_or(""), how.split_upload, "optimize").map_err(|e| SendError::Value(e.into()))?;
    let send = |source: PathBuf| async move {
        let thumb = read(how.snapshot_path)?;
        let video = LocalVideo {
            path: &source,
            thumb: &thumb,
            caption: how.caption,
            supports_streaming: true,
            meta: how.meta,
            file_name_override: Some(how.file_name),
            message_random_id: how.message_random_id,
            baseline_message_id: how.baseline_message_id,
            progress: how.progress,
        };
        send_local_video_with_cover(api, up, peer, &video, probe).await.map(Delivered::Video)
    };
    let name = path_name(&how.path.to_string_lossy());
    if size <= policy.safe_limit_bytes {
        return send(how.path.to_path_buf()).await;
    }
    if mode == "skip" {
        return Err(SendError::Runtime(format!(
            "Oversized-file policy is Skip: {name} is {}, above the {} safe upload limit.",
            human_size(size),
            human_size(policy.safe_limit_bytes)
        )));
    }
    if mode == "split" {
        let split = SplitUpload {
            caption: how.caption,
            file_name: Some(how.file_name),
            max_part_bytes: None,
            group_id: how.split_group_id,
            part_callback: how.part_callback,
            progress: how.progress,
        };
        return send_split_local_video(api, up, tools, peer, how.path, &split).await.map(Delivered::Split);
    }
    let Some(ffmpeg) = optimizer.ffmpeg() else {
        return Err(SendError::Runtime(format!(
            "{name} exceeds the {} safe upload limit and FFmpeg is unavailable for the Optimize policy. Choose Split or install FFmpeg.",
            human_size(policy.safe_limit_bytes)
        )));
    };
    let temp = tempfile::Builder::new().prefix("archive_x_oversized_optimize_").tempdir().map_err(|e| SendError::Runtime(e.to_string()))?;
    let mut report = |m: String| status(up, &m);
    let (optimized, result) = optimizer.optimize(&ffmpeg, how.path, temp.path(), policy.safe_limit_bytes, &mut report).await?;
    let optimized_size = std::fs::metadata(&optimized)
        .map(|m| m.len() as i64)
        .map_err(|_| SendError::Missing(format!("[Errno 2] No such file or directory: {}", py_repr_str(&optimized.to_string_lossy()))))?;
    if optimized_size <= 0 || optimized_size > policy.safe_limit_bytes {
        return Err(SendError::Runtime(format!(
            "Optimization did not produce a file within the safe upload limit: {} > {}",
            human_size(optimized_size),
            human_size(policy.safe_limit_bytes)
        )));
    }
    let encoder = match result.get("encoder") {
        None => "FFmpeg".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) => "None".into(),
        Some(other) => other.to_string(),
    };
    status(up, &format!("Optimized {name} to {} using {encoder}; original preserved.", human_size(optimized_size)));
    let sent = send(optimized).await;
    drop(temp);
    sent
}
