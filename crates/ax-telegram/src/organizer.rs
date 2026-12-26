//! The Media Manager's channel organizer, its names, state and full-channel audit (`media_manager/mm_channel_organizer.py`:
//! `organizer_image_filename`, `organizer_is_thumbnail_document`, `organizer_canonical_key`, `organizer_thumbnail_matches`,
//! `organizer_thumbnail_candidate`, `organizer_state_load`, `organizer_scan_full_channel`; with `mm_smart_router.py`'s
//! `message_mime_local`, `normalized_thumbnail_filename`, `thumbnail_filename_matches` and `video_candidate_message`, which it uses).
//!
//! The audit reads a whole channel, oldest first, and changes nothing. Each video is matched with its thumbnail: an image document whose
//! name is the video's (in any of the uploader's spellings, or the same plain name), the nearest by message id; else the very next
//! message when that is a picture. Videos left without one are repaired later, and pictures left over are orphans: named image documents
//! go to the trash, and Telegram photos are never moved (nothing tells a thumbnail from a photo someone posted).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use ax_config::pyfmt::py_strip;
use ax_core::split_names::stem_suffix;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::media_manager::{path_name, safe_video_name, source_thumbnail_filename_candidates, VIDEO_EXTENSIONS};
use crate::thumbnail_entry::thumbnail_name_for_video;

/// `ORGANIZER_STATE_VERSION`
pub const ORGANIZER_STATE_VERSION: i64 = 2;

/// The image extensions the organizer takes.
const ORGANIZER_IMAGE_EXTENSIONS: [&str; 6] = [".jpeg", ".jpg", ".png", ".webp", ".bmp", ".gif"];

/// `message.file` as far as the organizer reads it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OrgFile {
    pub name: Option<String>,
    pub mime: Option<String>,
}

/// What the organizer reads of a message.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OrgMsg {
    pub id: i64,
    /// `message.video`
    pub video: bool,
    /// `message.photo`
    pub photo: bool,
    /// `message.document`, with its attributes' type names.
    pub document: Option<Vec<String>>,
    /// `message.file` (`None` without one).
    pub file: Option<OrgFile>,
}

impl OrgMsg {
    fn raw_name(&self) -> &str {
        self.file.as_ref().and_then(|f| f.name.as_deref()).unwrap_or("")
    }

    /// `safe_video_name(message)`
    pub fn safe_video_name(&self) -> String {
        safe_video_name(self.file.as_ref().and_then(|f| f.name.as_deref()), self.id)
    }
}

fn lower_suffix(name: &str) -> String {
    stem_suffix(path_name(name)).1.to_lowercase()
}

/// `message_mime_local(message)`: the file's type in lower case ("" when unknown).
pub fn message_mime(m: &OrgMsg) -> String {
    m.file.as_ref().and_then(|f| f.mime.as_deref()).unwrap_or("").to_lowercase()
}

/// `organizer_image_filename(message)`: the file's name, stripped.
pub fn image_filename(m: &OrgMsg) -> String {
    py_strip(m.raw_name()).to_string()
}

/// `organizer_is_thumbnail_document(message)`: a document (not a photo) that is an image by its type or its name.
pub fn is_thumbnail_document(m: &OrgMsg) -> bool {
    if m.document.is_none() || m.photo {
        return false;
    }
    message_mime(m).starts_with("image/") || ORGANIZER_IMAGE_EXTENSIONS.contains(&lower_suffix(&image_filename(m).to_lowercase()).as_str())
}

/// `video_candidate_message(message)`: Telegram's video, or a document that is a video by its type, its name or its attributes.
pub fn video_candidate_message(m: &OrgMsg) -> bool {
    if m.video {
        return true;
    }
    let Some(attrs) = &m.document else { return false };
    if message_mime(m).starts_with("video/") {
        return true;
    }
    if VIDEO_EXTENSIONS.contains(&lower_suffix(&m.raw_name().to_lowercase()).as_str()) {
        return true;
    }
    attrs.iter().any(|a| a == "DocumentAttributeVideo")
}

/// `organizer_thumbnail_candidate(message)`: a photo, or a named image document.
pub fn thumbnail_candidate(m: &OrgMsg) -> bool {
    m.photo || (is_thumbnail_document(m) && !image_filename(m).is_empty())
}

fn patterns() -> &'static [Regex; 5] {
    static P: OnceLock<[Regex; 5]> = OnceLock::new();
    P.get_or_init(|| {
        let mut exts: Vec<&str> = VIDEO_EXTENSIONS.iter().map(|e| e.trim_start_matches('.')).collect();
        exts.sort_by_key(|e| std::cmp::Reverse(e.len()));
        let video = exts.iter().map(|e| regex::escape(e)).collect::<Vec<_>>().join("|");
        [
            // Python's `$` also matches before a last newline (a name like "clip\n.jpg"); the newline is kept for the last step.
            Regex::new(r"(?:[_ .-]*(?:thumbnail|thumb|poster|preview))(\n?)\z").unwrap(),
            Regex::new(&format!(r"[_ .-]+(?:{video})(\n?)\z")).unwrap(),
            Regex::new(r"\.[a-z0-9]{2,5}(\n?)\z").unwrap(),
            Regex::new(r"[^a-z0-9]+").unwrap(),
            Regex::new(r"[^a-z0-9]+").unwrap(),
        ]
    })
}

/// `organizer_canonical_key(name)`: the plain name of a thumbnail or video: lower case, its last part, without an image extension, a
/// last "thumbnail"/"thumb"/"poster"/"preview", a video extension written into the name (`clip.mp4.jpg`, `clip_mp4.jpg`) or another
/// short extension, in ASCII letters and digits joined by `_`.
pub fn canonical_key(name: &str) -> String {
    let value = py_strip(name).to_lowercase();
    if value.is_empty() {
        return String::new();
    }
    let mut value = path_name(&value).to_string();
    if let Some(ext) = ORGANIZER_IMAGE_EXTENSIONS.iter().find(|e| value.ends_with(*e)) {
        value.truncate(value.len() - ext.len());
    }
    let [word, video, short, other, _] = patterns();
    let value = word.replace(&value, "$1");
    let value = video.replace(&value, "$1");
    let value = short.replace(&value, "$1");
    other.replace_all(&value, "_").trim_matches('_').to_string()
}

/// `normalized_thumbnail_filename(name)`: lower case, without a last `.jpg`, in ASCII letters and digits joined by `_`.
pub fn normalized_thumbnail_filename(name: &str) -> String {
    let value = py_strip(name).to_lowercase();
    if value.is_empty() {
        return String::new();
    }
    let value = value.strip_suffix(".jpg").unwrap_or(&value);
    patterns()[4].replace_all(value, "_").trim_matches('_').to_string()
}

/// `thumbnail_filename_matches(video_name, actual_name)`: the picture's name is one the uploader gives the video's thumbnail, or the
/// video's own name with Telegram's punctuation, with or without its extension. `None` where Python raises (a video name with no last
/// part, which `safe_video_name` never makes).
pub fn thumbnail_filename_matches(video_name: &str, actual_name: &str) -> Option<bool> {
    let actual = normalized_thumbnail_filename(actual_name);
    if actual.is_empty() {
        return Some(false);
    }
    let mut expected: BTreeSet<String> = source_thumbnail_filename_candidates(video_name)?;
    expected.insert(thumbnail_name_for_video(video_name).to_lowercase());
    if expected.iter().filter(|x| !x.is_empty()).any(|x| normalized_thumbnail_filename(x) == actual) {
        return Some(true);
    }
    let (stem, suffix) = stem_suffix(path_name(video_name));
    let stem = normalized_thumbnail_filename(&format!("{stem}.jpg"));
    let ext = suffix.to_lowercase();
    let ext = ext.trim_start_matches('.');
    Some(actual == stem || (!ext.is_empty() && actual == format!("{stem}_{}", normalized_thumbnail_filename(ext))))
}

/// `organizer_thumbnail_matches(video_name, image_name)`: the uploader's names, else the same plain name.
pub fn thumbnail_matches(video_name: &str, image_name: &str) -> bool {
    if image_name.is_empty() {
        return false;
    }
    // `safe_video_name` always ends in a video extension, so the video's name always has a last part.
    if thumbnail_filename_matches(video_name, image_name).unwrap_or(false) {
        return true;
    }
    let (vk, ik) = (canonical_key(video_name), canonical_key(image_name));
    !vk.is_empty() && vk == ik
}

/// `organizer_state_load()` over what the state file holds (`None` when there is none): an object with a version, `items` and
/// `orphan_items`.
pub fn state_load(saved: Option<Value>) -> Value {
    let mut state = match saved {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    };
    state.entry("version").or_insert(json!(ORGANIZER_STATE_VERSION));
    state.entry("items").or_insert(json!({}));
    state.entry("orphan_items").or_insert(json!({}));
    Value::Object(state)
}

/// `organizer_scan_full_channel`'s `stats`.
#[derive(Clone, Debug, PartialEq)]
pub struct AuditStats {
    pub messages_scanned: i64,
    pub videos: usize,
    pub matched: usize,
    pub missing: usize,
    pub orphan_named_docs: usize,
    pub orphan_photos: usize,
    pub orphan_images: usize,
    pub elapsed_seconds: f64,
}

/// What `organizer_scan_full_channel` answers.
#[derive(Clone, Debug, PartialEq)]
pub struct Audit {
    pub videos: Vec<OrgMsg>,
    pub images: Vec<OrgMsg>,
    /// Video id → its thumbnail, in the order they were matched.
    pub matches: Vec<(i64, OrgMsg)>,
    pub missing: Vec<OrgMsg>,
    pub orphan_named_docs: Vec<OrgMsg>,
    pub orphan_photos: Vec<OrgMsg>,
    pub stats: AuditStats,
}

impl Audit {
    /// `orphan_images`: the named documents, then the photos.
    pub fn orphan_images(&self) -> Vec<OrgMsg> {
        self.orphan_named_docs.iter().chain(&self.orphan_photos).cloned().collect()
    }
}

/// What the audit asks of the app.
pub trait AuditHost {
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

/// The names a video's thumbnail is looked up under: its own plain name, with `.jpg` added, with `.jpg` for its extension, and with its
/// extension made part of the name. (Python tried them in a set's order; here they are tried in this one.)
fn candidate_keys(vname: &str) -> Vec<String> {
    let mut keys = vec![canonical_key(vname), canonical_key(&format!("{vname}.jpg"))];
    let (stem, suffix) = stem_suffix(path_name(vname));
    if !suffix.is_empty() {
        keys.push(canonical_key(&format!("{stem}.jpg")));
        keys.push(canonical_key(&format!("{stem}_{}.jpg", suffix.trim_start_matches('.'))));
    }
    let mut seen = HashSet::new();
    keys.retain(|k| !k.is_empty() && seen.insert(k.clone()));
    keys
}

/// `organizer_scan_full_channel(client, source)` over the channel's messages, oldest first (`None` for an empty slot).
pub fn scan_full_channel<H: AuditHost>(host: &H, messages: impl IntoIterator<Item = Option<OrgMsg>>) -> Audit {
    let say = |line: &str| host.print(line, "\n");
    say(&format!("\n{}", "=".repeat(100)));
    say(" TELEGRAM CHANNEL ORGANIZER — FULL CHANNEL AUDIT");
    say(&"=".repeat(100));
    say("Scanning: OLDEST -> NEWEST");
    say("Relevant messages are retained in memory; unrelated channel history is streamed and discarded.");
    say("Thumbnail matching uses indexed canonical names plus an immediate-next-message fallback.");

    let started = host.monotonic();
    let mut last_status = started;
    let (mut videos, mut images) = (vec![], vec![]);
    let mut scanned: i64 = 0;
    for m in messages {
        scanned += 1;
        let Some(m) = m else { continue };
        if video_candidate_message(&m) {
            videos.push(m);
        } else if is_thumbnail_document(&m) || m.photo {
            images.push(m);
        }
        let now = host.monotonic();
        if now - last_status >= 2.0 {
            host.print(&format!("\rScanned: {} | Videos: {} | Images/photos: {}", commas(scanned), count(videos.len()), count(images.len())), "");
            last_status = now;
        }
    }
    say("");

    let image_by_id: HashMap<i64, &OrgMsg> = images.iter().map(|m| (m.id, m)).collect();
    let mut used: HashSet<i64> = HashSet::new();
    let mut matches: Vec<(i64, &OrgMsg)> = vec![];
    let mut matched: HashSet<i64> = HashSet::new();
    let mut named_by_key: HashMap<String, Vec<&OrgMsg>> = HashMap::new();
    for image in images.iter().filter(|m| thumbnail_candidate(m)) {
        let key = canonical_key(&image_filename(image));
        if !key.is_empty() {
            named_by_key.entry(key).or_default().push(image);
        }
    }
    for video in &videos {
        let vname = video.safe_video_name();
        let candidates: Vec<&OrgMsg> = candidate_keys(&vname)
            .iter()
            .flat_map(|k| named_by_key.get(k).into_iter().flatten())
            .filter(|image| !used.contains(&image.id) && thumbnail_matches(&vname, &image_filename(image)))
            .copied()
            .collect();
        if let Some(chosen) = candidates.iter().min_by_key(|x| (x.id - video.id).abs()) {
            // A video id met twice keeps Python's dict: the later match replaces the earlier one in place.
            if matched.insert(video.id) {
                matches.push((video.id, chosen));
            } else if let Some(slot) = matches.iter_mut().find(|(v, _)| *v == video.id) {
                slot.1 = chosen;
            }
            used.insert(chosen.id);
        }
    }
    for video in &videos {
        if matched.contains(&video.id) {
            continue;
        }
        if let Some(next) = video.id.checked_add(1).and_then(|n| image_by_id.get(&n)) {
            if (is_thumbnail_document(next) || next.photo) && !used.contains(&next.id) {
                matched.insert(video.id);
                matches.push((video.id, next));
                used.insert(next.id);
            }
        }
    }
    let (mut orphan_named_docs, mut orphan_photos) = (vec![], vec![]);
    for image in images.iter().filter(|m| !used.contains(&m.id)) {
        if image.photo {
            orphan_photos.push(image.clone());
        } else if thumbnail_candidate(image) {
            orphan_named_docs.push(image.clone());
        }
    }
    let elapsed = host.monotonic() - started;
    let missing: Vec<OrgMsg> = videos.iter().filter(|v| !matched.contains(&v.id)).cloned().collect();
    say("\nSCAN COMPLETE");
    say(&format!("  Messages scanned             : {}", commas(scanned)));
    say(&format!("  Video/video-document found  : {}", count(videos.len())));
    say(&format!("  Videos with thumbnail       : {}", count(matches.len())));
    say(&format!("  Videos without thumbnail    : {}", count(missing.len())));
    say(&format!("  Orphan named image documents: {}", count(orphan_named_docs.len())));
    say(&format!("  Orphan Telegram photos      : {}", count(orphan_photos.len())));
    say(&format!("  Scan time                   : {elapsed:.1}s"));
    let stats = AuditStats {
        messages_scanned: scanned,
        videos: videos.len(),
        matched: matches.len(),
        missing: missing.len(),
        orphan_named_docs: orphan_named_docs.len(),
        orphan_photos: orphan_photos.len(),
        orphan_images: orphan_named_docs.len() + orphan_photos.len(),
        elapsed_seconds: elapsed,
    };
    let matches = matches.into_iter().map(|(v, m)| (v, m.clone())).collect();
    Audit { videos, images, matches, missing, orphan_named_docs, orphan_photos, stats }
}
