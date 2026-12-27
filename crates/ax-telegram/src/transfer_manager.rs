//! The transfer manager (`engines/transfer_manager.py`): which workflow a transfer job runs (`transfer_source`, `run`), and the
//! delivery of one prepared local video (`deliver_prepared_local_media`) with durable checkpoints, so a retry reuses a video
//! Telegram already has rather than posting it twice.
//!
//! The job, its activity, the watchdog and the stores the delivery writes (thumbnail cache, split groups, delivery ledger,
//! playback assets, caption sync, document registry, clean-up) are a [`TransferHost`]; the video and its contact sheet are
//! sent through it too (`send_local_video` and `publish_snapshot` of [`crate::delivery_pipeline`]), and the delivery is
//! checked here against Telegram itself. The caller holds the same-source lock (`video_operation_lock`).

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use ax_config::pyfmt::{py_repr_str, py_truthy, py_type_name};
use base64::Engine as _;
use serde_json::{json, Map, Value};

use crate::cover::is_video_message;
use crate::delivery_pipeline::{split_verification_is_definite_failure, verify_delivery, verify_split_delivery, Delivered};
use crate::part_upload::{ProgressFn, StatusFn};
use crate::safe_move::telegram_class;
use crate::split::{py_float, py_int, py_str};
use crate::transfer::{format_size, RollingTransferProgress};
use crate::{bare, Message, TelegramApi, TelegramError};

/// A failure as Python raises it: the exception's class and its text.
#[derive(Clone, Debug, PartialEq)]
pub struct TransferError {
    pub class: String,
    pub text: String,
}

impl TransferError {
    pub fn new(class: &str, text: impl Into<String>) -> Self {
        Self { class: class.to_string(), text: text.into() }
    }

    /// `f"{type(exc).__name__}: {exc}"`
    pub fn named(&self) -> String {
        format!("{}: {}", self.class, self.text)
    }
}

impl std::fmt::Display for TransferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl From<TelegramError> for TransferError {
    fn from(e: TelegramError) -> Self {
        // as Python shows them: a `TimeoutError()` has no text ("TimeoutError: "), a `ConnectionError` only its own
        let text = match &e {
            TelegramError::Timeout => String::new(),
            TelegramError::Connection(what) => what.clone(),
            other => other.to_string(),
        };
        Self::new(telegram_class(&e), text)
    }
}

fn runtime(text: impl Into<String>) -> TransferError {
    TransferError::new("RuntimeError", text)
}

/// How Python shows a value in a conversion error: a text quoted, anything else as `str`.
fn shown(v: &Value) -> String {
    match v {
        Value::String(s) => py_repr_str(s),
        other => py_str(other),
    }
}

/// `int(value or 0)`
fn int_or0(v: Option<&Value>) -> Result<i64, TransferError> {
    match v {
        None => Ok(0),
        Some(v) if !py_truthy(v) => Ok(0),
        Some(v @ (Value::Array(_) | Value::Object(_))) => {
            Err(TransferError::new("TypeError", format!("int() argument must be a string, a bytes-like object or a real number, not '{}'", py_type_name(v))))
        }
        Some(v) => py_int(v).ok_or_else(|| TransferError::new("ValueError", format!("invalid literal for int() with base 10: {}", shown(v)))),
    }
}

/// `float(value or 0)`
fn float_or0(v: Option<&Value>) -> Result<f64, TransferError> {
    match v {
        None => Ok(0.0),
        Some(v) if !py_truthy(v) => Ok(0.0),
        Some(v @ (Value::Array(_) | Value::Object(_))) => {
            Err(TransferError::new("TypeError", format!("float() argument must be a string or a real number, not '{}'", py_type_name(v))))
        }
        Some(v) => py_float(v).ok_or_else(|| TransferError::new("ValueError", format!("could not convert string to float: {}", shown(v)))),
    }
}

/// `str(value or default)`
fn text_or(v: Option<&Value>, default: &str) -> String {
    match v {
        Some(v) if py_truthy(v) => py_str(v),
        _ => default.to_string(),
    }
}

/// `dict(video_meta or {})`, for the object a caller gives.
fn meta_map(meta: &Value) -> Map<String, Value> {
    meta.as_object().cloned().unwrap_or_default()
}

/// `value.get(key) or other.get(key) or ...` read as text.
fn meta_text(meta: &Value, keys: &[&str]) -> String {
    keys.iter().filter_map(|k| meta.get(*k)).find(|v| py_truthy(v)).map(py_str).unwrap_or_default()
}

/// `f"{n:,}"`
fn grouped(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 {
        format!("-{out}")
    } else {
        out
    }
}

/// `round(x, 2)`: Rust's formatting rounds the exact value as Python's `round` does.
fn round2(x: f64) -> f64 {
    format!("{x:.2}").parse().unwrap_or(x)
}

/// `str(text)[:n]`, counted in characters.
fn first_chars(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// `Path(name).stem`: the last part's name without its last suffix (a leading dot is not a suffix, a trailing one is kept).
fn stem(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or(name);
    match last.rfind('.') {
        Some(i) if i > 0 && i + 1 < last.len() => last[..i].to_string(),
        _ => last.to_string(),
    }
}

/// `Path(name).name`
fn file_name_of(name: &str) -> String {
    name.rsplit(['/', '\\']).next().unwrap_or(name).to_string()
}

fn path_text(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// `int(Path(path).stat().st_size)`, failing as Python's `stat` does when the file is gone.
fn file_size(p: &Path) -> Result<i64, TransferError> {
    std::fs::metadata(p).map(|m| m.len() as i64).map_err(|e| {
        let class = if e.kind() == std::io::ErrorKind::NotFound { "FileNotFoundError" } else { "OSError" };
        TransferError::new(class, format!("[Errno 2] No such file or directory: {}", py_repr_str(&path_text(p))))
    })
}

// ==============================================================================
// Source lookup and job entry
// ==============================================================================

/// The job's `detail` as Python's `json.loads(job.get("detail") or "{}")` reads it, an unreadable one `{}`.
fn job_detail_of(job: &Value) -> Value {
    match job.get("detail") {
        Some(Value::String(s)) if !s.is_empty() => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
        Some(v) if py_truthy(v) => json!({}),
        _ => json!({}),
    }
}

fn no_get(detail: &Value) -> TransferError {
    TransferError::new("AttributeError", format!("'{}' object has no attribute 'get'", py_type_name(detail)))
}

/// `transfer_source(job)`: `local` or `telegram`, from the job's type or its detail's `source` (or `source_type`).
pub fn transfer_source(job: &Value) -> Result<&'static str, TransferError> {
    let kind = text_or(job.get("job_type"), "");
    if kind == "UPLOAD_LOCAL" {
        return Ok("local");
    }
    if kind == "MEDIA_MANAGER" {
        return Ok("telegram");
    }
    let detail = job_detail_of(job);
    if !detail.is_object() {
        return Err(no_get(&detail));
    }
    let source = detail.get("source").filter(|v| py_truthy(v)).or_else(|| detail.get("source_type"));
    let source = ax_core::text::casefold(ax_config::pyfmt::py_strip(&text_or(source, "")));
    match source.as_str() {
        "local" | "local_files" | "upload_local" => Ok("local"),
        "telegram" | "telegram_media" | "media_manager" => Ok("telegram"),
        _ => Err(runtime("Telegram Transfer Manager job is missing its source mode")),
    }
}

/// One workflow `run` hands a transfer job to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Workflow {
    PhotoChannelScan,
    PhotoReconcile,
    PhotoLookTags,
    PhotoContentTags,
    PhotoFaceAnalysis,
    /// `photo_uploader.run`
    PhotoUpload,
    /// `uploader.run`
    LocalUpload,
    /// `media_manager.run_job`
    MediaManager,
}

impl Workflow {
    pub fn name(self) -> &'static str {
        match self {
            Workflow::PhotoChannelScan => "photo_channel_scanner",
            Workflow::PhotoReconcile => "photo_reconcile",
            Workflow::PhotoLookTags => "photo_look_tags",
            Workflow::PhotoContentTags => "photo_content_tags",
            Workflow::PhotoFaceAnalysis => "photo_face_clustering",
            Workflow::PhotoUpload => "photo_uploader",
            Workflow::LocalUpload => "uploader",
            Workflow::MediaManager => "media_manager",
        }
    }
}

/// The channel a prepared delivery goes to: its marked id and, when Telegram gave them, its title and username.
#[derive(Clone, Debug, PartialEq)]
pub struct Destination {
    pub peer: i64,
    pub title: Option<String>,
    pub username: Option<String>,
}

impl Destination {
    /// `canonical_peer_id(destination)`
    pub fn key(&self) -> String {
        self.peer.to_string()
    }
}

/// What `deliver_prepared_local_media` is given.
#[derive(Clone, Debug)]
pub struct PreparedDelivery<'a> {
    pub destination: &'a Destination,
    pub video_path: &'a Path,
    pub snapshot_path: &'a Path,
    pub caption: &'a str,
    /// The probe's facts, an object.
    pub video_meta: &'a Value,
    pub file_name: &'a str,
    /// `local` when empty.
    pub source_channel: &'a str,
    pub source_message_id: i64,
    pub source_media_id: Option<i64>,
    pub identity_key: &'a str,
    /// `TRANSFER` when empty.
    pub action: &'a str,
    pub split_upload: bool,
    pub oversized_file_policy: Option<&'a str>,
}

/// What `run` needs of the job beyond the delivery.
pub trait TransferJob {
    /// `ctx.db.log(message, level, event=, job_id=ctx.job_id, details=)`
    fn log(&self, message: &str, level: &str, event: &str, details: Option<Value>);
    /// `ctx.report(completed=, total=, progress=, current_item=, operation=, force=True)`
    fn report_counts(&self, completed: i64, total: i64, progress: Option<f64>, current_item: &str, operation: &str);
    /// `ctx.db.update_job(ctx.job_id, detail=...)`
    fn update_job_detail(&self, detail: &str) -> Result<(), TransferError>;
    /// The home folder, for `Path.expanduser`.
    fn home(&self) -> PathBuf;
    /// Run one of the other engines' workflows.
    fn run_workflow(&self, workflow: Workflow) -> impl Future<Output = Result<Value, TransferError>>;
    /// `operations.automation.resolve_destination(client, value)`
    fn resolve_destination(&self, value: &Value) -> impl Future<Output = Result<Destination, TransferError>>;
    /// `deliver_prepared_local_media(ctx, ...)`: the video and contact sheet message ids.
    fn deliver(&self, delivery: &PreparedDelivery<'_>) -> impl Future<Output = Result<(i64, i64), TransferError>>;
}

/// `Path(text).expanduser()` as text: `~` and `~/…` become the home folder, and the path is normalised (`Path("")` is `.`).
fn expand_user(text: &str, home: &Path) -> PathBuf {
    if text.is_empty() {
        return PathBuf::from(".");
    }
    let p = Path::new(text);
    let mut parts = p.components();
    match parts.next() {
        Some(std::path::Component::Normal(first)) if first == "~" => ax_config::pyfmt::lexical(home.join(parts.as_path())),
        _ => ax_config::pyfmt::lexical(p),
    }
}

/// `run(ctx)`: the workflow a transfer job names (the photo scans and tags by `workflow`; for a local source photos, a content
/// automation's prepared video, or the local uploader; else the media manager), logged as it starts, completes or fails.
pub async fn run<J: TransferJob>(job: &J, row: &Value) -> Result<Value, TransferError> {
    let source = transfer_source(row)?;
    let mut detail = job_detail_of(row);
    let Some(map) = detail.as_object() else { return Err(no_get(&detail)) };
    let parent = map.get("parent_job_id").filter(|v| py_truthy(v)).map(|v| json!({"parent_job_id": py_str(v)}));
    let preparation = map.get("preparation").map(py_str).unwrap_or_else(|| "METADATA_ASSETS_FIRST".into());
    let destination = map
        .get("destination_channel")
        .filter(|v| py_truthy(v))
        .or_else(|| row.get("destination_channel").filter(|v| py_truthy(v)))
        .map(py_str)
        .unwrap_or_else(|| "—".into());
    job.log(
        &format!("Telegram Transfer Manager: {source} workflow started; preparation={preparation}; destination={destination}"),
        "INFO",
        "telegram_transfer.started",
        parent.clone(),
    );
    match route(job, row, source, &mut detail).await {
        Ok(result) => {
            job.log("Telegram Transfer Manager: workflow completed", "SUCCESS", "telegram_transfer.completed", parent);
            Ok(result)
        }
        Err(e) => {
            job.log(&format!("Telegram Transfer Manager: workflow failed: {}", e.named()), "ERROR", "telegram_transfer.failed", parent);
            Err(e)
        }
    }
}

async fn route<J: TransferJob>(job: &J, row: &Value, source: &str, detail: &mut Value) -> Result<Value, TransferError> {
    let workflow = ax_config::pyfmt::py_strip(&text_or(detail.get("workflow"), "")).to_uppercase();
    let leaf = match workflow.as_str() {
        "PHOTO_CHANNEL_SCAN" => Some(Workflow::PhotoChannelScan),
        "PHOTO_RECONCILE" => Some(Workflow::PhotoReconcile),
        "PHOTO_LOOK_TAGS" => Some(Workflow::PhotoLookTags),
        "PHOTO_CONTENT_TAGS" => Some(Workflow::PhotoContentTags),
        "PHOTO_FACE_ANALYSIS" => Some(Workflow::PhotoFaceAnalysis),
        _ => None,
    };
    if let Some(w) = leaf {
        return job.run_workflow(w).await;
    }
    if workflow == "PHOTO_SCAN_AND_RECONCILE" {
        let scan = job.run_workflow(Workflow::PhotoChannelScan).await?;
        let reconciliation = job.run_workflow(Workflow::PhotoReconcile).await?;
        return Ok(json!({"scan": scan, "reconciliation": reconciliation}));
    }
    if source != "local" {
        return job.run_workflow(Workflow::MediaManager).await;
    }
    let media_type = ax_config::pyfmt::py_strip(&text_or(detail.get("media_type"), "VIDEO")).to_uppercase();
    if media_type == "PHOTOS" {
        return job.run_workflow(Workflow::PhotoUpload).await;
    }
    let automation = ax_core::text::casefold(ax_config::pyfmt::py_strip(&text_or(detail.get("workflow"), ""))) == "content_automation";
    if !(automation && detail.get("prepared_video_path").is_some_and(py_truthy)) {
        return job.run_workflow(Workflow::LocalUpload).await;
    }
    let home = job.home();
    let video_path = expand_user(&text_or(detail.get("prepared_video_path"), ""), &home);
    let snapshot_path = expand_user(&text_or(detail.get("prepared_snapshot_path"), ""), &home);
    let wanted = detail.get("destination_channel").filter(|v| py_truthy(v)).or_else(|| row.get("destination_channel")).cloned().unwrap_or(Value::Null);
    let destination = job.resolve_destination(&wanted).await?;
    let name = text_or(detail.get("file_name"), &video_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    let video_meta = match detail.get("video_meta_json").filter(|v| py_truthy(v)) {
        None => json!({}),
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
        Some(_) => json!({}),
    };
    job.report_counts(0, 2, None, &name, "Telegram Transfer · Video");
    let caption = text_or(detail.get("caption"), "");
    let media_id = int_or0(detail.get("media_id"))?;
    let identity = text_or(detail.get("identity_key"), "");
    let split_upload = detail.get("split_upload").is_some_and(py_truthy);
    let policy = text_or(detail.get("oversized_file_policy"), if split_upload { "split" } else { "optimize" });
    let delivery = PreparedDelivery {
        destination: &destination,
        video_path: &video_path,
        snapshot_path: &snapshot_path,
        caption: &caption,
        video_meta: &video_meta,
        file_name: &name,
        source_channel: "content_automation",
        source_message_id: 0,
        source_media_id: Some(media_id),
        identity_key: &identity,
        action: "CONTENT_AUTOMATION",
        split_upload,
        oversized_file_policy: Some(&policy),
    };
    let (video_id, thumb_id) = job.deliver(&delivery).await?;
    let map = detail.as_object_mut().expect("an object");
    map.insert("result_video_id".into(), json!(video_id));
    map.insert("result_thumbnail_id".into(), json!(thumb_id));
    map.insert("result_status".into(), json!("VERIFIED"));
    job.update_job_detail(&serde_json::to_string(&detail).expect("JSON"))?;
    job.report_counts(2, 2, Some(100.0), &name, "Telegram Transfer · Verified");
    Ok(json!({"video_id": video_id, "thumbnail_id": thumb_id}))
}

// ==============================================================================
// Prepared local media delivery
// ==============================================================================

/// What the delivery needs of the job and of the stores it writes.
pub trait TransferHost: Sync {
    /// `ctx.telegram.connected` (with a client).
    fn connected(&self) -> bool;
    /// `time.monotonic()`
    fn monotonic(&self) -> f64;
    /// The job's detail as stored (`ctx.db.get_job`, else `ctx.job`), `{}` when it cannot be read.
    fn job_detail(&self) -> Value;
    /// `ctx.db.update_job(ctx.job_id, detail=...)` (off the loop), and `ctx.job["detail"]`.
    fn save_job_detail(&self, detail: &str) -> impl Future<Output = Result<(), TransferError>>;
    /// `ctx.activity(message, operation=, current_item=, event=, details=, progress=True)`
    fn activity(&self, message: &str, operation: &str, current_item: &str, event: &str, details: Value);
    /// `ctx.report(current_item=, operation=, force=)`
    fn report(&self, current_item: &str, operation: &str, force: bool);
    /// `ctx.db.log(message, level, event=, job_id=, details=)`; `job` says whether the job's id is given.
    fn log(&self, message: &str, level: &str, event: Option<&str>, job: bool, details: Option<Value>);
    /// `ctx.watchdog.heartbeat(ctx.job_id, progress=, activity=True, reason=, metadata=)` and the pipeline's heartbeat.
    fn heartbeat(&self, progress: bool, reason: &str, metadata: Value);
    /// `ctx.checkpoint()`: where a cancelled job stops.
    fn checkpoint(&self) -> impl Future<Output = Result<(), TransferError>>;
    /// `prepare_local_delivery_assets(ctx.db, video_path, video_meta=, ctx=ctx)`: the still and the contact sheet.
    fn prepare_assets(&self, video: &Path, video_meta: &Value) -> impl Future<Output = Result<(PathBuf, PathBuf), TransferError>>;
    /// `send_local_video(client, destination, video_path, contact_sheet, caption=, video_meta=, file_name=, progress_callback=,
    /// status_callback=, split_upload=, oversized_file_policy=)`
    fn send_video(
        &self,
        delivery: &PreparedDelivery<'_>,
        contact_sheet: &Path,
        progress: &ProgressFn<'_>,
        status: &StatusFn<'_>,
    ) -> impl Future<Output = Result<Delivered, TransferError>>;
    /// `publish_snapshot(client, destination, contact_sheet, file_name=)`
    fn publish_snapshot(&self, destination: &Destination, contact_sheet: &Path, file_name: &str) -> impl Future<Output = Result<Message, TransferError>>;
    /// `split_files.finalize_split_group(ctx.db, group_id, status=)`
    fn finalize_split_group(&self, group_id: &str, status: &str) -> Result<(), TransferError>;
    /// `thumbnail_cache._store_thumb_sync(ctx.db, channel, video_id, thumb_id, "image/jpeg", 0, 0, image, "playback-snapshot", False)`
    fn store_thumb(&self, channel: &str, video_id: i64, thumb_id: i64, image: &[u8]) -> Result<(), TransferError>;
    /// `split_files.store_split_group(ctx.db, **group)`
    fn store_split_group(&self, group: &Value) -> Result<(), TransferError>;
    /// `delivery_ledger.record_verified_delivery(ctx.db, **delivery)`: the ledger's record (with its `library_media_id`).
    fn record_verified_delivery(&self, delivery: &Value) -> Result<Value, TransferError>;
    /// `register_verified_playback_assets(ctx.db, client, destination, ..., destination_message=)`
    fn register_playback_assets(&self, registration: &Value, message: Option<&Message>) -> impl Future<Output = Result<(), TransferError>>;
    /// `caption_sync.sync_verified_delivery_caption(ctx.db, ctx.telegram, media_id)`
    fn sync_caption(&self, media_id: i64) -> impl Future<Output = Result<(), TransferError>>;
    /// `telegram_registry.register_known_message(ctx.db, channel_id=, message_id=, record=, media_id=, thumbnail_message_id=)`
    fn register_known_message(&self, channel: &str, message_id: i64, record: &Value, media_id: Option<i64>, thumb_id: i64) -> Result<(), TransferError>;
    /// `telegram_registry.mark_prepared(ctx.db, channel_id=, message_id=, prepared=, oshash=, phash=)`
    fn mark_prepared(&self, channel: &str, message_id: i64, prepared: &Value, oshash: &str, phash: &str) -> Result<(), TransferError>;
    /// `INSERT OR IGNORE INTO channels(telegram_id,title,username,updated_at)` (now).
    fn remember_channel(&self, channel: &str, title: &str, username: &str) -> Result<(), TransferError>;
    /// `telegram_registry.advance_channel_high_water(ctx.db, channel, message_id, status=)`
    fn advance_high_water(&self, channel: &str, message_id: i64, status: &str) -> Result<(), TransferError>;
    /// `thumbnail_cache.cleanup_local_delivery_artifacts(video_path)`
    fn cleanup_artifacts(&self, video: &Path) -> Result<(), TransferError>;
}

/// `progress`: the upload's bytes, when it last moved, and a server-directed wait.
struct UploadState {
    last_report: f64,
    last_progress: f64,
    pause_until: f64,
    sent: i64,
    total: i64,
    last_logged_percent: i64,
    completion_logged: bool,
    meter: RollingTransferProgress,
}

impl UploadState {
    fn new(now: f64, meter: RollingTransferProgress) -> Self {
        Self { last_report: 0.0, last_progress: now, pause_until: 0.0, sent: 0, total: 0, last_logged_percent: -5, completion_logged: false, meter }
    }
}

struct Delivery<'a, H: TransferHost> {
    host: &'a H,
    file_name: &'a str,
    state: Mutex<UploadState>,
}

impl<H: TransferHost> Delivery<'_, H> {
    fn state(&self) -> std::sync::MutexGuard<'_, UploadState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    async fn save_checkpoint(&self, stage: &str, values: Value) -> Result<(), TransferError> {
        let mut detail = match self.host.job_detail() {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        for (k, v) in values.as_object().expect("an object") {
            detail.insert(k.clone(), v.clone());
        }
        detail.insert("transfer_stage".into(), json!(stage));
        self.host.save_job_detail(&serde_json::to_string(&Value::Object(detail)).expect("JSON")).await
    }

    /// `_upload_progress(sent_bytes, total_bytes)`
    fn upload_progress(&self, sent: i64, total: i64) {
        let host = self.host;
        let name = self.file_name;
        let now = host.monotonic();
        let total = total.max(0);
        let mut sent = sent.max(0);
        if total > 0 {
            sent = sent.min(total);
        }
        let mut st = self.state();
        st.sent = sent;
        st.total = total;
        st.last_progress = now;
        let finished = total > 0 && sent >= total;
        let percent = if total > 0 { ((100 * sent) as f64 / total as f64) as i64 } else { 0 };
        let sample = st.meter.update(sent, total, now);
        let rate = sample.rate_mib_per_second().unwrap_or(0.0);
        let eta = sample.eta_label();
        let operation = format!("Telegram transfer · video upload {percent}% · {rate:.1} MB/s · ETA {eta}");
        if total > 0 && (percent >= st.last_logged_percent + 5 || finished) {
            st.last_logged_percent = percent;
            host.activity(
                &format!("Telegram video upload {percent}% · {}/{} bytes · {rate:.1} MB/s · ETA {eta} · {name}", grouped(sent), grouped(total)),
                &operation,
                &format!("{name} · {percent}% · {rate:.1} MB/s · ETA {eta}"),
                "telegram_transfer.video_upload_progress",
                json!({"filename": name, "percent": percent, "bytes_sent": sent, "bytes_total": total, "bytes_remaining": (total - sent).max(0),
                       "rate_mib_per_second": round2(rate), "eta_seconds": sample.eta_seconds}),
            );
        } else {
            host.report(&format!("{name} · upload {percent}% · {rate:.1} MB/s · ETA {eta}"), &operation, false);
        }
        if finished && !st.completion_logged {
            st.completion_logged = true;
            let end = host.monotonic();
            let last = st.meter.finish(Some(sent), Some(total), end);
            let elapsed = last.elapsed_seconds.max(0.001);
            let average = last.average_mib_per_second;
            host.log(
                &format!("Telegram upload complete: {name} — {} in {elapsed:.0} s ({average:.1} MB/s)", format_size(total as f64)),
                "SUCCESS",
                Some("telegram_transfer.video_upload_complete"),
                true,
                Some(json!({"filename": name, "bytes_total": total, "elapsed_seconds": round2(elapsed), "average_rate_mib_per_second": round2(average)})),
            );
        }
        if !finished && now - st.last_report < 0.75 {
            return;
        }
        st.last_report = now;
        drop(st);
        host.heartbeat(true, "telegram_video_upload_progress", json!({"bytes_sent": sent, "bytes_total": total, "file_name": name}));
    }

    /// `_upload_status(message, wait_seconds)`
    fn upload_status(&self, message: &str, wait: i64) {
        let host = self.host;
        let name = self.file_name;
        let now = host.monotonic();
        let (sent, total) = {
            let mut st = self.state();
            if wait > 0 {
                let until = now + wait as f64;
                st.pause_until = st.pause_until.max(until);
                st.last_progress = st.last_progress.max(until);
            }
            (st.sent, st.total)
        };
        let item = format!("{name} · {message}");
        host.report(&item, message, true);
        host.activity(
            message,
            message,
            &item,
            if wait > 0 { "telegram_transfer.upload_wait" } else { "telegram_transfer.upload_retry" },
            json!({"filename": name, "wait_seconds": wait, "bytes_sent": sent, "bytes_total": total}),
        );
        host.log(message, if wait > 0 { "WARN" } else { "INFO" }, Some("telegram_transfer.upload_wait"), true, None);
    }

    /// `_await_with_heartbeat(awaitable, reason=, no_progress_timeout=, use_upload_progress=)`: the job's heartbeat every half
    /// second while Telegram works, and a stop after `timeout` seconds (of the call, or of an upload without new bytes).
    async fn supervise<F: Future>(&self, work: F, reason: &str, timeout: Option<f64>, upload: bool) -> Result<F::Output, TransferError> {
        let host = self.host;
        let started = host.monotonic();
        let mut work = std::pin::pin!(work);
        loop {
            let now = host.monotonic();
            let (sent, total, pause_until, last_progress) = {
                let st = self.state();
                (st.sent, st.total, st.pause_until, st.last_progress)
            };
            let metadata = if upload { json!({"file_name": self.file_name, "bytes_sent": sent, "bytes_total": total}) } else { json!({"file_name": self.file_name}) };
            host.heartbeat(false, reason, metadata);
            let intentional_wait = now < pause_until;
            if let Some(limit) = timeout {
                if upload && !intentional_wait && now - last_progress > limit {
                    return Err(TransferError::new("TimeoutError", format!("Telegram upload made no byte-progress for {limit:.0}s")));
                }
                if !upload && now - started > limit {
                    return Err(TransferError::new("TimeoutError", format!("{reason} did not complete within {limit:.0}s")));
                }
            }
            match tokio::time::timeout(Duration::from_millis(500), &mut work).await {
                Ok(done) => return Ok(done),
                Err(_) => host.checkpoint().await?,
            }
        }
    }

    async fn message<T: TelegramApi>(&self, api: &T, peer: i64, id: i64, reason: &str) -> Result<Option<Message>, TransferError> {
        let found = self.supervise(api.messages(peer, &[id]), reason, Some(180.0), false).await??;
        Ok(found.into_iter().next().flatten())
    }
}

/// `max(int(part.get("message_id") or 0) for part in split_data.get("parts", []))`
fn last_part_message(split: &Value) -> Result<i64, TransferError> {
    let parts = match split.get("parts") {
        None => Vec::new(),
        Some(Value::Array(parts)) => parts.clone(),
        Some(other) => return Err(TransferError::new("TypeError", format!("'{}' object is not iterable", py_type_name(other)))),
    };
    let mut best: Option<i64> = None;
    for part in &parts {
        if !part.is_object() {
            return Err(no_get(part));
        }
        let id = int_or0(part.get("message_id"))?;
        best = Some(best.map_or(id, |b| b.max(id)));
    }
    best.ok_or_else(|| TransferError::new("ValueError", "max() iterable argument is empty"))
}

/// The split checkpoint when it is a dict (an empty one is kept, and saved again, as Python keeps it).
fn split_of(detail: &Value) -> Option<Value> {
    detail.get("split_delivery").filter(|v| v.is_object()).cloned()
}

/// The split checkpoint when it is truthy (`if split_data:`): a dict that is not empty.
fn live(split: &Option<Value>) -> Option<&Value> {
    split.as_ref().filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
}

/// `SplitDeliveryResult.to_dict()`
pub fn split_to_dict(split: &crate::split_send::SplitDelivery) -> Value {
    json!({
        "group_id": split.group_id, "logical_filename": split.logical_filename, "total_size": split.total_size, "mime_type": split.mime_type,
        "parts": split.parts.iter().map(|p| json!({"part_index": p.part_index, "message_id": p.message_id, "logical_filename": p.logical_filename,
                                                     "telegram_filename": p.telegram_filename, "size_bytes": p.size_bytes})).collect::<Vec<_>>(),
    })
}

/// `stream_server.make_record(message)`: the inventory record of a message with a file, from its metadata alone.
pub fn make_record(m: &Message) -> Option<Value> {
    let d = m.document.as_ref()?;
    if d.size == 0 {
        return None;
    }
    let (width, height, duration) = d.video.as_ref().map_or((0, 0, 0.0), |v| (v.w, v.h, v.duration));
    let reference = if d.file_reference.is_empty() { String::new() } else { base64::engine::general_purpose::STANDARD.encode(&d.file_reference) };
    Some(json!({
        "id": m.id, "date": m.date,
        "name": if d.name.is_empty() { format!("Telegram video {}", m.id) } else { d.name.clone() },
        "size": d.size, "mime": if d.mime.is_empty() { "video/mp4".to_string() } else { d.mime.clone() },
        "duration": duration, "width": width, "height": height, "caption": m.text, "grouped_id": "",
        "document_id": d.id, "access_hash": if d.access_hash == 0 { String::new() } else { d.access_hash.to_string() },
        "file_reference_b64": reference,
    }))
}

/// `_deliver_prepared_local_media_impl(ctx, ...)`: the still and contact sheet prepared; a saved checkpoint checked against
/// Telegram (a missing or wrong video, or split volumes definitely gone, start again; a pair that no longer checks out keeps
/// the video and sends the sheet again); the video sent (its bytes reported as they go, its message id saved at once), then
/// the contact sheet (saved too); the pair checked, the sheet after the video (and after every volume); then the thumbnail
/// cache, the split group, the delivery ledger (whose failure fails the delivery), the playback assets, the caption, the
/// document registry and the clean-up, each of the last four logged rather than raised when it fails.
pub async fn deliver_prepared_local_media<T: TelegramApi, H: TransferHost>(api: &T, host: &H, d: &PreparedDelivery<'_>) -> Result<(i64, i64), TransferError> {
    if !host.connected() {
        return Err(runtime("Telegram is not connected"));
    }
    let name = d.file_name;
    let destination = d.destination;
    let peer = destination.peer;
    let first = host.monotonic();
    let _started = host.monotonic();
    let meter = RollingTransferProgress::new(10.0, 2.0, host.monotonic());
    let run = Delivery { host, file_name: name, state: Mutex::new(UploadState::new(first, meter)) };
    let meta = d.video_meta;
    let video_path = d.video_path;

    host.activity(
        &format!("Starting transfer for {name}"),
        "Telegram transfer · validating source and destination",
        name,
        "telegram_transfer.started",
        json!({"filename": name, "video_path": path_text(video_path),
               "file_size_bytes": if video_path.is_file() { file_size(video_path)? } else { 0 },
               "destination": bare(peer).to_string(), "metadata": meta_map(meta), "caption": first_chars(d.caption, 2000)}),
    );
    let (representative, contact_sheet) = host.prepare_assets(video_path, meta).await?;
    let checkpoint = host.job_detail();
    let mut video_id = int_or0(checkpoint.get("video_message_id"))?;
    let mut thumb_id = int_or0(checkpoint.get("thumbnail_message_id"))?;
    let mut split = split_of(&checkpoint);

    let mut invalid = false;
    if let (true, Some(saved)) = (video_id != 0, live(&split)) {
        let (valid, reason) = run.supervise(verify_split_delivery(api, peer, saved), "telegram_resume_split_checkpoint", Some(300.0), false).await?;
        if !valid {
            if split_verification_is_definite_failure(&reason) {
                // a failure to hide the group is not the delivery's
                let _ = host.finalize_split_group(&text_or(saved.get("group_id"), ""), "INCOMPLETE");
            }
            invalid = true;
        }
    } else if video_id != 0 {
        let known = video_id > 0 && run.message(api, peer, video_id, "telegram_resume_video_checkpoint").await?.is_some_and(|m| is_video_message(&m));
        invalid = !known;
    }
    if invalid {
        video_id = 0;
        thumb_id = 0;
        split = None;
        run.save_checkpoint("READY_TO_UPLOAD", json!({"video_message_id": 0, "thumbnail_message_id": 0, "split_delivery": null})).await?;
    }

    if video_id != 0 && thumb_id != 0 {
        host.activity(
            &format!("Verifying saved Telegram delivery checkpoint for {name}"),
            "Telegram transfer · validate saved delivery",
            name,
            "telegram_transfer.saved_checkpoint_verification_started",
            json!({"filename": name, "video_message_id": video_id, "contact_sheet_message_id": thumb_id}),
        );
        let (ok, reason) = match live(&split) {
            Some(saved) => {
                let (mut ok, mut reason) = run.supervise(verify_split_delivery(api, peer, saved), "telegram_resume_split_verification", Some(300.0), false).await?;
                let sheet = if ok { run.message(api, peer, thumb_id, "telegram_resume_split_thumbnail_verification").await? } else { None };
                if ok && sheet.is_none() {
                    (ok, reason) = (false, "Saved split upload contact sheet is missing".to_string());
                }
                if ok && thumb_id <= last_part_message(saved)? {
                    (ok, reason) = (false, "Contact sheet is not after all split volumes".to_string());
                }
                (ok, reason)
            }
            None => run.supervise(verify_delivery(api, peer, video_id, thumb_id, name), "telegram_resume_pair_verification", Some(180.0), false).await?,
        };
        if !ok {
            // the video stays when it is real: only the sheet is sent again
            thumb_id = 0;
            run.save_checkpoint(
                "VIDEO_SENT",
                json!({"video_message_id": video_id, "thumbnail_message_id": 0, "split_delivery": split, "last_verification_error": first_chars(&reason, 500)}),
            )
            .await?;
        }
    }

    let mut sent_message: Option<Message> = None;
    if video_id == 0 {
        host.activity(
            &format!("Uploading video to Telegram: {name}"),
            "Telegram transfer · video upload starting",
            name,
            "telegram_transfer.video_upload_started",
            json!({"filename": name, "file_size_bytes": file_size(video_path)?, "video_path": path_text(video_path), "metadata": meta_map(meta)}),
        );
        let upload_started = host.monotonic();
        let meter = RollingTransferProgress::new(10.0, 2.0, host.monotonic());
        *run.state() = UploadState::new(upload_started, meter);
        let progress = |sent: i64, total: i64| run.upload_progress(sent, total);
        let status = |message: &str, wait: i64| run.upload_status(message, wait);
        let sent = run.supervise(host.send_video(d, &contact_sheet, &progress, &status), "telegram_video_upload_wait", None, true).await??;
        let message = match sent {
            Delivered::Split(s) => {
                split = Some(split_to_dict(&s));
                s.primary_message
            }
            Delivered::Video(m) => {
                split = None;
                m
            }
        };
        video_id = message.id;
        sent_message = Some(message);
        if video_id == 0 {
            return Err(runtime("Telegram accepted the video but returned no message ID"));
        }
        run.save_checkpoint("VIDEO_SENT", json!({"video_message_id": video_id, "thumbnail_message_id": 0, "split_delivery": split})).await?;
        host.activity(
            &format!("Telegram video accepted; message ID {video_id}"),
            "Telegram transfer · video message checkpoint saved",
            name,
            "telegram_transfer.video_message_saved",
            json!({"filename": name, "video_message_id": video_id, "checkpoint": "VIDEO_SENT", "contact_sheet_message_id": 0}),
        );
        host.checkpoint().await?;
    }

    let sheet_name = format!("{}.jpg", stem(name));
    if thumb_id == 0 {
        host.activity(
            &format!("Uploading 6×6 contact sheet for {name}"),
            "Telegram transfer · contact sheet upload starting",
            name,
            "telegram_transfer.contact_sheet_upload_started",
            json!({"filename": sheet_name, "contact_sheet_path": path_text(&contact_sheet), "contact_sheet_bytes": file_size(&contact_sheet)?,
                   "frames": 36, "rows": 6, "columns": 6}),
        );
        let sheet = run
            .supervise(host.publish_snapshot(destination, &contact_sheet, &sheet_name), "telegram_contact_sheet_upload_wait", Some(300.0), false)
            .await??;
        thumb_id = sheet.id;
        if thumb_id == 0 {
            return Err(runtime("Telegram accepted the contact sheet but did not return a message ID"));
        }
        run.save_checkpoint("PAIR_SENT", json!({"video_message_id": video_id, "thumbnail_message_id": thumb_id})).await?;
        host.activity(
            &format!("Contact sheet accepted; message ID {thumb_id}"),
            "Telegram transfer · contact sheet checkpoint saved",
            name,
            "telegram_transfer.contact_sheet_message_saved",
            json!({"filename": sheet_name, "contact_sheet_message_id": thumb_id, "video_message_id": video_id, "checkpoint": "PAIR_SENT"}),
        );
    }

    host.activity(
        &format!("Verifying destination video/contact-sheet pair for {name}"),
        "Telegram transfer · destination verification",
        name,
        "telegram_transfer.destination_verification_started",
        json!({"filename": name, "video_message_id": video_id, "contact_sheet_message_id": thumb_id}),
    );
    let (ok, reason) = match live(&split) {
        Some(saved) => {
            let (mut ok, mut reason) = run.supervise(verify_split_delivery(api, peer, saved), "telegram_split_delivery_verification_wait", Some(300.0), false).await?;
            let sheet = if ok { run.message(api, peer, thumb_id, "telegram_split_thumbnail_verification_wait").await? } else { None };
            if ok && sheet.is_none() {
                (ok, reason) = (false, "Telegram split-upload contact sheet could not be found".to_string());
            }
            if ok && thumb_id <= last_part_message(saved)? {
                (ok, reason) = (false, "Contact sheet must follow every split volume".to_string());
            }
            (ok, reason)
        }
        None => run.supervise(verify_delivery(api, peer, video_id, thumb_id, name), "telegram_delivery_verification_wait", Some(180.0), false).await?,
    };
    if !ok {
        return Err(runtime(format!("Destination verification failed: {reason}")));
    }
    if thumb_id <= video_id {
        return Err(runtime(format!("Destination verification failed: thumbnail message {thumb_id} is not after video message {video_id}")));
    }
    run.save_checkpoint(
        "VERIFIED",
        json!({"video_message_id": video_id, "thumbnail_message_id": thumb_id, "split_delivery": split, "result_video_id": video_id,
               "result_thumbnail_id": thumb_id, "result_status": "VERIFIED"}),
    )
    .await?;
    host.activity(
        &format!("Telegram delivery verified for {name}"),
        "Telegram transfer · destination pair verified",
        name,
        "telegram_transfer.destination_verification_completed",
        json!({"filename": name, "video_message_id": video_id, "contact_sheet_message_id": thumb_id, "verification": "VERIFIED"}),
    );

    let key = destination.key();
    let image = std::fs::read(&representative)
        .map_err(|_| TransferError::new("FileNotFoundError", format!("[Errno 2] No such file or directory: {}", py_repr_str(&path_text(&representative)))))?;
    host.store_thumb(&key, video_id, thumb_id, &image)?;
    host.activity(
        &format!("Persisting verified-delivery ledger and Library registration for {name}"),
        "Telegram transfer · persist delivery ledger",
        name,
        "telegram_transfer.delivery_ledger_started",
        json!({"filename": name, "destination_channel": key, "video_message_id": video_id, "contact_sheet_message_id": thumb_id, "metadata": meta_map(meta)}),
    );
    if let Some(saved) = live(&split) {
        let mut metadata = meta_map(meta);
        metadata.insert("mime_type".into(), json!(text_or(saved.get("mime_type"), "application/octet-stream")));
        metadata.insert("caption".into(), json!(d.caption));
        let parts = match saved.get("parts") {
            Some(v) if py_truthy(v) => v.clone(),
            _ => json!([]),
        };
        host.store_split_group(&json!({
            "group_id": text_or(saved.get("group_id"), ""), "destination_channel": key,
            "logical_filename": text_or(saved.get("logical_filename"), name), "primary_message_id": video_id,
            "thumbnail_message_id": thumb_id, "total_size": int_or0(saved.get("total_size"))?, "parts": parts,
            "metadata": metadata, "identity_key": d.identity_key, "status": "PREPARING",
        }))?;
    }
    let source_channel = if d.source_channel.is_empty() { "local" } else { d.source_channel };
    let record = ledger_record(d, &key, video_id, thumb_id, source_channel)
        .and_then(|delivery| host.record_verified_delivery(&delivery))
        .map_err(|e| runtime(format!("Verified transfer could not be recorded in delivery history and Library: {}", e.named())))?;
    if live(&split).is_none() {
        let registration = json!({
            "destination": peer, "destination_channel": key, "destination_message_id": video_id, "source_channel": source_channel,
            "source_message_id": d.source_message_id, "file_path": path_text(video_path), "original_oshash": d.identity_key, "video_meta": meta,
        });
        if let Err(e) = host.register_playback_assets(&registration, sent_message.as_ref()).await {
            host.log(&format!("Verified transfer cache registration incomplete for {name}: {}", e.named()), "WARN", None, false, None);
        }
    }
    let library_media_id = int_or0(record.get("library_media_id"));
    let caption = async {
        let id = library_media_id.clone()?;
        if id != 0 {
            host.sync_caption(id).await?;
        }
        Ok::<(), TransferError>(())
    };
    if let Err(e) = caption.await {
        host.log(&format!("Verified delivery for {name} is saved; caption reconciliation will need retry: {}", e.named()), "WARN", None, false, None);
    }
    if let Err(e) = register_in_registry(api, host, d, &key, video_id, thumb_id, &record, live(&split)).await {
        host.log(
            &format!("Verified delivery for {name} succeeded, but Telegram document registry reconciliation needs retry: {}", e.named()),
            "WARN",
            None,
            false,
            None,
        );
    }
    if let Some(saved) = live(&split) {
        host.finalize_split_group(&text_or(saved.get("group_id"), ""), "VERIFIED")?;
    }
    host.activity(
        &format!("Verified delivery is registered for {name}"),
        "Telegram transfer · delivery ledger committed",
        name,
        "telegram_transfer.delivery_ledger_completed",
        json!({"filename": name, "destination_channel": key, "video_message_id": video_id, "contact_sheet_message_id": thumb_id}),
    );
    if let Err(e) = host.cleanup_artifacts(video_path) {
        host.log(&format!("Verified Telegram transfer but contact-sheet cleanup failed for {}: {}", file_name_of(name), e.named()), "WARN", None, false, None);
    }
    host.activity(
        &format!("Telegram transfer completed for {name}"),
        "Telegram transfer · completed and verified",
        name,
        "telegram_transfer.completed",
        json!({"filename": name, "video_message_id": video_id, "contact_sheet_message_id": thumb_id, "status": "VERIFIED"}),
    );
    Ok((video_id, thumb_id))
}

/// The keyword arguments of `record_verified_delivery`, converted as Python converts them (a failure is the ledger's).
fn ledger_record(d: &PreparedDelivery<'_>, key: &str, video_id: i64, thumb_id: i64, source_channel: &str) -> Result<Value, TransferError> {
    let meta = d.video_meta;
    let file_name = if d.file_name.is_empty() { d.video_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default() } else { d.file_name.to_string() };
    Ok(json!({
        "destination_channel": key, "destination_video_message_id": video_id, "destination_thumbnail_message_id": thumb_id,
        "source_channel": source_channel, "source_message_id": d.source_message_id, "source_media_id": d.source_media_id,
        "identity_key": d.identity_key, "filename": file_name, "file_path": path_text(d.video_path),
        "file_size": file_size(d.video_path)?, "duration": float_or0(meta.get("duration"))?, "width": int_or0(meta.get("width"))?,
        "height": int_or0(meta.get("height"))?, "fps": float_or0(meta.get("fps"))?, "bitrate": int_or0(meta.get("bitrate"))?,
        "codec": meta_text(meta, &["video_codec", "codec"]), "audio_codec": meta_text(meta, &["audio_codec"]), "caption": d.caption,
        "action": if d.action.is_empty() { "TRANSFER" } else { d.action },
    }))
}

/// The document registry's entry for the verified video: its record from Telegram (or from the file when Telegram gives none),
/// the prepared assets, the channel, and its high-water mark.
#[allow(clippy::too_many_arguments)]
async fn register_in_registry<T: TelegramApi, H: TransferHost>(
    api: &T,
    host: &H,
    d: &PreparedDelivery<'_>,
    key: &str,
    video_id: i64,
    thumb_id: i64,
    record: &Value,
    split: Option<&Value>,
) -> Result<(), TransferError> {
    let meta = d.video_meta;
    let name = d.file_name;
    let message = api.messages(d.destination.peer, &[video_id]).await?.into_iter().next().flatten();
    let mut entry = match message.as_ref().and_then(make_record) {
        Some(found) => found,
        None => json!({
            "id": video_id, "name": name, "size": file_size(d.video_path)?, "duration": float_or0(meta.get("duration"))?,
            "width": int_or0(meta.get("width"))?, "height": int_or0(meta.get("height"))?, "mime": "video/mp4", "caption": d.caption,
        }),
    };
    let phash = meta_text(meta, &["video_phash", "phash"]);
    entry["oshash"] = json!(d.identity_key);
    entry["phash"] = json!(phash);
    let library_media_id = int_or0(record.get("library_media_id"))?;
    let media_id = (library_media_id != 0).then_some(library_media_id);
    host.register_known_message(key, video_id, &entry, media_id, thumb_id)?;
    let assets: &[&str] = if split.is_some() {
        &["36_snapshots", "sprite", "contact_sheet", "probe_details", "split_file_group"]
    } else {
        &["36_snapshots", "sprite", "contact_sheet", "mp4_index", "keyframe_index", "probe_details"]
    };
    let mut prepared = json!({
        "source": "verified_local_delivery", "media_id": media_id, "probe": meta_map(meta),
        "uploaded_file": d.video_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        "prepared_assets": assets, "contact_sheet_message_id": thumb_id,
    });
    if let Some(saved) = split {
        let parts = saved.get("parts").and_then(Value::as_array).map_or(0, Vec::len);
        prepared["split_group_id"] = json!(text_or(saved.get("group_id"), ""));
        prepared["logical_filename"] = json!(text_or(saved.get("logical_filename"), name));
        prepared["split_part_count"] = json!(parts);
    }
    host.mark_prepared(key, video_id, &prepared, d.identity_key, &phash)?;
    let title = [&d.destination.title, &d.destination.username]
        .into_iter()
        .flatten()
        .find(|t| !t.is_empty())
        .cloned()
        .unwrap_or_else(|| format!("Channel {key}"));
    host.remember_channel(key, &title, d.destination.username.as_deref().unwrap_or(""))?;
    host.advance_high_water(key, video_id, "DELIVERY_REGISTERED")
}
