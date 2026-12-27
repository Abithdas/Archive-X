//! The Media Manager's smart video router, its scan, records and dry run (`media_manager/mm_smart_router.py`: `image_message`,
//! `effective_orientation`, `streamable_status`, `source_video_record`, `scan_source_router`, `classify_record`,
//! `classification_label`, `print_router_dry_run`, `load_router_state`).
//!
//! The router reads a source channel once, oldest first, and keeps a small record of each video. A video's thumbnail is a picture
//! within the next ten messages that carries one of the video's thumbnail names (the nearest), else the very next message. Each video
//! goes to one of four places: vertical videos to the vertical channel, streamable videos with a thumbnail to the main channel, those
//! without one to the missing-thumbnail channel, and the rest are converted (or sent as files).

use std::collections::BTreeMap;

use ax_config::pyfmt::{py_strip, py_type_name};
use serde_json::{json, Map, Value};

use crate::duplicate_finder::{channel_display_name, Chan};
use crate::media_manager::{path_name, source_thumbnail_filename_candidates};
use crate::organizer::{message_mime, video_candidate_message, OrgMsg};
use crate::thumbnail_capture::PyError;
use crate::vertical_archiver::{get_video_dimensions, DimsInput};

/// `THUMB_SCAN_AHEAD`: how many messages after a video its thumbnail may come.
pub const THUMB_SCAN_AHEAD: i64 = 10;

/// `STREAMABLE_FALLBACK_EXTENSIONS`
const STREAMABLE_FALLBACK_EXTENSIONS: [&str; 3] = [".mp4", ".m4v", ".mov"];

/// `DEST_ROLE_NAMES`, in the order the roles are listed.
pub const DEST_ROLES: [(&str, &str); 4] =
    [("MAIN_STREAMABLE", "MAIN STREAMABLE"), ("MISSING_THUMBNAIL", "MISSING THUMBNAIL"), ("VERTICAL", "VERTICAL"), ("NON_STREAMABLE_FILE", "NON-STREAMABLE FILE")];

/// What the router reads of a message: the organizer's view, the video attributes, the file's size and the message's date.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RouterMsg {
    pub msg: OrgMsg,
    pub dims: DimsInput,
    /// `message_size(message)`
    pub size: i64,
    /// `message.date.isoformat()`
    pub date: Option<String>,
    /// `message.file.duration`
    pub file_duration: Option<Value>,
}

/// `image_message(message)`: a photo, or a document that is an image by its type or the end of its name.
pub fn image_message(m: &OrgMsg) -> bool {
    if m.photo {
        return true;
    }
    if m.document.is_none() {
        return false;
    }
    let name = m.file.as_ref().and_then(|f| f.name.as_deref()).unwrap_or("").to_lowercase();
    message_mime(m).starts_with("image/") || [".jpg", ".jpeg", ".png", ".webp", ".bmp", ".gif"].iter().any(|e| name.ends_with(e))
}

/// `effective_orientation(message)`: `VERTICAL` when taller than wide, `HORIZONTAL` otherwise, `UNKNOWN` without both sides; with the
/// width, height and rotation.
pub fn effective_orientation(m: &RouterMsg) -> (&'static str, Option<i64>, Option<i64>, i64) {
    let d = get_video_dimensions(&m.dims);
    match (d.width, d.height) {
        (Some(w), Some(h)) if w != 0 && h != 0 => (if h > w { "VERTICAL" } else { "HORIZONTAL" }, d.width, d.height, d.rotation),
        _ => ("UNKNOWN", d.width, d.height, d.rotation),
    }
}

/// `streamable_status(message)`: Telegram's flag for its own videos (a document is never streamable), else by the file's extension
/// (`None` when unknown).
pub fn streamable_status(m: &RouterMsg) -> Option<bool> {
    if !m.msg.video {
        return Some(false);
    }
    match get_video_dimensions(&m.dims).supports_streaming {
        Some(Value::Bool(flag)) => Some(flag),
        _ => {
            let name = m.msg.file.as_ref().and_then(|f| f.name.as_deref()).unwrap_or("");
            let ext = ax_core::split_names::stem_suffix(path_name(name)).1.to_lowercase();
            STREAMABLE_FALLBACK_EXTENSIONS.contains(&ext.as_str()).then_some(true)
        }
    }
}

/// `source_video_record(message)`: what the router keeps of a video.
#[derive(Clone, Debug, PartialEq)]
pub struct VideoRecord {
    pub message_id: i64,
    pub filename: String,
    pub size: i64,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub rotation: i64,
    pub orientation: String,
    pub streamable: Option<bool>,
    pub is_native_video: bool,
    pub is_document: bool,
    pub thumbnail_id: Option<i64>,
    pub thumbnail_filename: String,
    pub date: Option<String>,
}

impl VideoRecord {
    /// The record as Python's dict.
    pub fn to_json(&self) -> Value {
        json!({
            "message_id": self.message_id, "filename": self.filename, "size": self.size, "width": self.width, "height": self.height,
            "rotation": self.rotation, "orientation": self.orientation, "streamable": self.streamable, "is_native_video": self.is_native_video,
            "is_document": self.is_document, "thumbnail_id": self.thumbnail_id, "thumbnail_filename": self.thumbnail_filename, "date": self.date,
        })
    }
}

pub fn source_video_record(m: &RouterMsg) -> VideoRecord {
    let (orientation, width, height, rotation) = effective_orientation(m);
    VideoRecord {
        message_id: m.msg.id,
        filename: m.msg.safe_video_name(),
        size: m.size,
        width,
        height,
        rotation,
        orientation: orientation.into(),
        streamable: streamable_status(m),
        is_native_video: m.msg.video,
        is_document: m.msg.document.is_some(),
        thumbnail_id: None,
        thumbnail_filename: String::new(),
        date: m.date.clone(),
    }
}

/// `scan_source_router`'s counts.
#[derive(Clone, Debug, PartialEq)]
pub struct RouterScanStats {
    pub messages_scanned: i64,
    pub videos_found: usize,
    pub orphan_images: i64,
    pub elapsed_seconds: f64,
}

/// What the scan asks of the app.
pub trait RouterScanHost {
    /// `print(line, end=end)`
    fn print(&self, line: &str, end: &str);
    /// `time.monotonic()`
    fn monotonic(&self) -> f64;
}

fn commas(n: i64) -> String {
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

fn count(n: usize) -> String {
    commas(i64::try_from(n).unwrap_or(i64::MAX))
}

/// `scan_source_router(client, source)` over the channel's messages, oldest first (`None` for an empty slot): the video records in
/// message order, and the counts.
pub fn scan_source_router<H: RouterScanHost>(host: &H, messages: impl IntoIterator<Item = Option<RouterMsg>>) -> (Vec<VideoRecord>, RouterScanStats) {
    let say = |line: &str| host.print(line, "\n");
    say(&format!("\n{}", "=".repeat(86)));
    say(" SCANNING SOURCE CHANNEL — SMART ROUTING ANALYSIS");
    say(&"=".repeat(86));
    say("Order: OLDEST -> NEWEST");
    say("History is read once; full videos are never downloaded during the scan.");
    say("A thumbnail is associated only by exact filename or immediate-next-message rule.");

    let started = host.monotonic();
    let mut last_status = started;
    let mut scanned: i64 = 0;
    let mut videos: Vec<VideoRecord> = vec![];
    let mut pending: Vec<VideoRecord> = vec![];
    let mut orphan_images: i64 = 0;
    for m in messages {
        scanned += 1;
        let Some(m) = m else { continue };
        let now = host.monotonic();
        if now - last_status >= 2.0 {
            host.print(&format!("\rScanned messages: {} | Videos: {} | Pending pair checks: {}", commas(scanned), count(videos.len()), count(pending.len())), "");
            last_status = now;
        }
        let current = m.msg.id;
        let (keep, done): (Vec<_>, Vec<_>) = pending.into_iter().partition(|r| current - r.message_id <= THUMB_SCAN_AHEAD);
        videos.extend(done);
        pending = keep;
        if video_candidate_message(&m.msg) {
            pending.push(source_video_record(&m));
            continue;
        }
        if !image_message(&m.msg) {
            continue;
        }
        let raw_name = m.msg.file.as_ref().and_then(|f| f.name.clone()).unwrap_or_default();
        let name = py_strip(&raw_name).to_lowercase();
        let mut exact: Vec<(i64, usize)> = vec![];
        let mut immediate: Vec<usize> = vec![];
        for (i, rec) in pending.iter().enumerate() {
            if rec.thumbnail_id.is_some_and(|t| t != 0) {
                continue;
            }
            let delta = current - rec.message_id;
            if delta <= 0 || delta > THUMB_SCAN_AHEAD {
                continue;
            }
            // A record's name is a safe video name, which always has a last part.
            if source_thumbnail_filename_candidates(&rec.filename).unwrap_or_default().contains(&name) {
                exact.push((delta, i));
            }
            if delta == 1 {
                immediate.push(i);
            }
        }
        let chosen = if !exact.is_empty() {
            exact.iter().min_by_key(|(d, i)| (*d, pending[*i].message_id)).map(|(_, i)| *i)
        } else {
            immediate.iter().max_by_key(|i| pending[**i].message_id).copied()
        };
        match chosen {
            Some(i) => {
                pending[i].thumbnail_id = Some(current);
                pending[i].thumbnail_filename = raw_name;
            }
            None => orphan_images += 1,
        }
    }
    videos.extend(pending);
    videos.sort_by_key(|r| r.message_id);
    say("\n");
    let elapsed = host.monotonic() - started;
    say(&format!(
        "SCAN COMPLETE | Messages: {} | Videos: {} | Orphan images: {} | Time: {elapsed:.1}s",
        commas(scanned),
        count(videos.len()),
        commas(orphan_images)
    ));
    let stats = RouterScanStats { messages_scanned: scanned, videos_found: videos.len(), orphan_images, elapsed_seconds: elapsed };
    (videos, stats)
}

/// `classify_record(record)`: `VERTICAL`, `MAIN_STREAMABLE`, `MISSING_THUMBNAIL` (all streamable), or `CONVERT_OR_FILE`.
pub fn classify_record(r: &VideoRecord) -> &'static str {
    let thumb = r.thumbnail_id.is_some_and(|t| t != 0);
    match (r.streamable == Some(true), r.orientation == "VERTICAL", thumb) {
        (true, true, _) => "VERTICAL",
        (true, false, true) => "MAIN_STREAMABLE",
        (true, false, false) => "MISSING_THUMBNAIL",
        _ => "CONVERT_OR_FILE",
    }
}

/// `classification_label(record)`
pub fn classification_label(r: &VideoRecord) -> &'static str {
    match classify_record(r) {
        "VERTICAL" => "VERTICAL -> VERTICAL CHANNEL",
        "MAIN_STREAMABLE" => "STREAMABLE + THUMB -> MAIN CHANNEL",
        "MISSING_THUMBNAIL" => "STREAMABLE + NO THUMB -> MISSING THUMB CHANNEL",
        _ => "NON-STREAMABLE FILE -> TRY CONVERSION -> MAIN/VERTICAL OR FILE FALLBACK",
    }
}

/// `str(value)` of a saved status.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

fn no_get(v: &Value) -> PyError {
    ("AttributeError".to_string(), format!("'{}' object has no attribute 'get'", py_type_name(v)))
}

/// `print_router_dry_run(records, state, destinations, scan_stats)`: what the router would do, video by video, and the counts. A state
/// section that is not an object fails as Python's `.get` does.
pub fn print_router_dry_run(print: &dyn Fn(&str), records: &[VideoRecord], state: &Value, destinations: &[(String, Chan)], scan_stats: &RouterScanStats) -> Result<(), PyError> {
    print(&format!("\n{}", "=".repeat(110)));
    print(" SMART ROUTER DRY RUN");
    print(&"=".repeat(110));
    print("Priority: VERTICAL -> STREAMABLE+THUMB -> STREAMABLE NO THUMB -> CONVERT/FALLBACK FILE");
    print("Transfer requires Archive X 36-frame contact sheets; missing snapshot assets are retried once.");
    print("Conversion is attempted only for non-streamable/document-video candidates.");
    print("\nDESTINATIONS");
    // In the order given, as Python's dict keeps it.
    for (role, entity) in destinations {
        let label = DEST_ROLES.iter().find(|(r, _)| r == role).map(|(_, n)| *n).ok_or_else(|| ("KeyError".to_string(), format!("'{role}'")))?;
        print(&format!("  {label:24}: {}", channel_display_name(entity)));
    }
    let mut counts: BTreeMap<&str, i64> = BTreeMap::new();
    let (mut completed, mut pending) = (0i64, 0i64);
    print(&format!("\n{}", "-".repeat(110)));
    let empty = Value::Object(Map::new());
    for (n, rec) in records.iter().enumerate() {
        let cat = classify_record(rec);
        *counts.entry(cat).or_default() += 1;
        // Python reads the state video by video, so a broken one fails only when there is a video.
        let items = match state {
            Value::Object(m) => m.get("items").unwrap_or(&empty),
            other => return Err(no_get(other)),
        };
        let entry = match items {
            Value::Object(m) => m.get(&rec.message_id.to_string()).unwrap_or(&empty),
            other => return Err(no_get(other)),
        };
        let status = match entry {
            Value::Object(m) => m.get("status").map(py_str).unwrap_or_else(|| "PENDING".into()),
            other => return Err(no_get(other)),
        };
        if status == "COMPLETE" {
            completed += 1;
        } else {
            pending += 1;
        }
        let thumb = match rec.thumbnail_id.filter(|t| *t != 0) {
            Some(t) => format!("YES msg={t}"),
            None => "NO".into(),
        };
        let side = |v: Option<i64>| v.filter(|x| *x != 0).map(|x| x.to_string()).unwrap_or_else(|| "?".into());
        let wh = format!("{}x{}", side(rec.width), side(rec.height));
        print(&format!(
            "{:5}. msg={:>7} | {wh:>11} | {:10} | {thumb:16} | {:67} | {} | {status}",
            n + 1,
            rec.message_id,
            rec.orientation,
            classification_label(rec),
            rec.filename
        ));
    }
    let c = |k: &str| commas(counts.get(k).copied().unwrap_or(0));
    print(&"-".repeat(110));
    print("COUNTS");
    print(&format!("  Vertical                         : {}", c("VERTICAL")));
    print(&format!("  Streamable + thumbnail           : {}", c("MAIN_STREAMABLE")));
    print(&format!("  Streamable + missing thumbnail   : {}", c("MISSING_THUMBNAIL")));
    print(&format!("  Non-streamable / file conversion: {}", c("CONVERT_OR_FILE")));
    print(&format!("  Already complete                 : {}", commas(completed)));
    print(&format!("  Need processing                  : {}", commas(pending)));
    print(&format!("  Orphan images left untouched     : {}", commas(scan_stats.orphan_images)));
    Ok(())
}

/// `load_router_state()` over what the state file holds (`None` when there is none): its version, `items`, source and destinations
/// defaulted. A state file that is not an object fails as Python's `.setdefault` does.
pub fn load_router_state(saved: Option<Value>) -> Result<Value, PyError> {
    let mut state = match saved {
        None => Map::new(),
        Some(Value::Object(m)) => m,
        Some(other) => return Err(("AttributeError".into(), format!("'{}' object has no attribute 'setdefault'", py_type_name(&other)))),
    };
    state.entry("version").or_insert(json!(1));
    state.entry("items").or_insert(json!({}));
    state.entry("source_channel_id").or_insert(Value::Null);
    state.entry("destinations").or_insert(json!({}));
    Ok(Value::Object(state))
}
