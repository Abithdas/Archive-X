//! The duplicate finder's full-channel scan (`media_manager/mm_channel_organizer.py`, "Duplicate scan": `dup_is_thumbnail_message`,
//! `dup_get_file_name`, `dup_safe_video_name`, `dup_thumbnail_name`, `dup_normalize_text`, `dup_canonical_key`, `dup_video_dimensions`,
//! `dup_image_dimensions`, `dup_video_signature`, `dup_thumbnail_signature`, `dup_pair_records`, `duplicate_scan`).
//!
//! The scan reads a whole channel, oldest first, and changes nothing. It sorts the messages into videos and pictures, then pairs each
//! video with its thumbnail: first by name (the picture's name made plain, against the video's name made plain four ways), the nearest
//! by message id, then the very next message. A duplicate is the same media again: the same plain name, size, width, height and (for a
//! video) length. Each group keeps its newest copy, and the older copies are moved: whole pairs first, then lone videos, then lone
//! pictures that are not part of a moved pair.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use ax_core::split_names::stem_suffix;
use regex::Regex;

use crate::duplicate_finder::{Action, Audit, Item};
use crate::media_manager::{path_name, VIDEO_EXTENSIONS};

/// The Media Manager's `IMAGE_EXTENSIONS`.
pub const IMAGE_EXTENSIONS: [&str; 6] = [".jpg", ".jpeg", ".png", ".webp", ".gif", ".bmp"];

/// One of a document's attributes: its width and height when it has them (a missing value is 0), and its length when it has one.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScanAttr {
    pub w: Option<i64>,
    pub h: Option<i64>,
    pub duration: Option<f64>,
}

/// `message.document`
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScanDoc {
    pub mime: String,
    pub attributes: Vec<ScanAttr>,
}

/// `message.video`: Telegram's video, with its own attributes and size.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScanVideo {
    pub attributes: Vec<ScanAttr>,
    pub w: i64,
    pub h: i64,
    pub duration: f64,
}

/// What the scan reads of a message.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScanMsg {
    pub id: i64,
    /// `is_video_message(message)`
    pub is_video: bool,
    /// `message.photo`, with its width and height (0 when it has none).
    pub photo: Option<(i64, i64)>,
    pub document: Option<ScanDoc>,
    pub video: Option<ScanVideo>,
    /// `message.file.name` ("" when unknown).
    pub file_name: String,
    /// `message_size(message)`
    pub size: i64,
}

impl ScanMsg {
    /// The message as the duplicate finder reads it.
    pub fn item(&self) -> Item {
        Item { id: self.id, video: self.is_video, photo: self.photo.is_some(), document: self.document.is_some(), file_name: Some(self.file_name.clone()), size: self.size }
    }
}

fn lower_suffix(name: &str) -> String {
    stem_suffix(path_name(name)).1.to_lowercase()
}

/// `dup_is_thumbnail_message(message)`: a photo, or a document that is not a video and is an image by its type or its name.
pub fn is_thumbnail_message(m: &ScanMsg) -> bool {
    if m.photo.is_some() {
        return true;
    }
    let Some(doc) = &m.document else { return false };
    let mime = doc.mime.to_lowercase();
    if mime.starts_with("video/") {
        return false;
    }
    mime.starts_with("image/") || IMAGE_EXTENSIONS.contains(&lower_suffix(&m.file_name.to_lowercase()).as_str())
}

/// `dup_safe_video_name(message)`: the file's name (`telegram_{id}.mp4` without one), with `.mp4` added unless it ends as a video.
pub fn safe_video_name(m: &ScanMsg) -> String {
    let mut name = if m.file_name.is_empty() { format!("telegram_{}.mp4", m.id) } else { m.file_name.clone() };
    if !VIDEO_EXTENSIONS.contains(&lower_suffix(&name).as_str()) {
        name.push_str(".mp4");
    }
    name
}

/// `dup_thumbnail_name(message)`: the file's name, or `telegram_photo_{id}.jpg`.
pub fn thumbnail_name(m: &ScanMsg) -> String {
    if m.file_name.is_empty() {
        format!("telegram_photo_{}.jpg", m.id)
    } else {
        m.file_name.clone()
    }
}

fn normalize_patterns() -> &'static [Regex; 3] {
    static P: OnceLock<[Regex; 3]> = OnceLock::new();
    // Python's `$` also matches before a last newline; the newline goes with the third pattern either way.
    P.get_or_init(|| {
        [Regex::new(r"\.[a-z0-9]{1,8}(\n?)\z").unwrap(), Regex::new(r"(?:[_ .-]*(?:thumbnail|thumb|poster|preview))(\n?)\z").unwrap(), Regex::new(r"[^a-z0-9]+").unwrap()]
    })
}

/// `dup_normalize_text(value)`: lower case, without a last extension or a last "thumbnail"/"thumb"/"poster"/"preview", and only
/// ASCII letters and digits.
pub fn normalize_text(value: &str) -> String {
    let [ext, word, other] = normalize_patterns();
    let value = value.to_lowercase();
    let value = ext.replace(&value, "$1");
    let value = word.replace(&value, "$1");
    other.replace_all(&value, "").into_owned()
}

/// `dup_canonical_key(filename)`: the plain form of a path's last part.
pub fn canonical_key(filename: &str) -> String {
    normalize_text(path_name(filename))
}

/// `dup_video_dimensions(message)`: width, height and length, from the document's attributes (else the video's), the last one that has
/// them, then the video's own.
pub fn video_dimensions(m: &ScanMsg) -> (i64, i64, f64) {
    let (mut width, mut height, mut duration) = (0, 0, 0.0);
    let doc_attrs = m.document.as_ref().map(|d| d.attributes.as_slice()).unwrap_or(&[]);
    let attrs = if doc_attrs.is_empty() { m.video.as_ref().map(|v| v.attributes.as_slice()).unwrap_or(&[]) } else { doc_attrs };
    for a in attrs {
        if let (Some(w), Some(h)) = (a.w, a.h) {
            width = w;
            height = h;
        }
        if let Some(d) = a.duration {
            duration = d;
        }
    }
    if let Some(v) = &m.video {
        if width == 0 {
            width = v.w;
        }
        if height == 0 {
            height = v.h;
        }
        if duration == 0.0 {
            duration = v.duration;
        }
    }
    (width, height, duration)
}

/// `dup_image_dimensions(message)`: the photo's size, else the first document attribute with one, else nothing.
pub fn image_dimensions(m: &ScanMsg) -> (i64, i64) {
    if let Some(size) = m.photo {
        return size;
    }
    m.document.iter().flat_map(|d| &d.attributes).find_map(|a| Some((a.w?, a.h?))).unwrap_or((0, 0))
}

/// `dup_video_signature(message)`: what makes two videos the same.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct VideoSig {
    pub key: String,
    pub size: i64,
    pub width: i64,
    pub height: i64,
    /// `round(duration, 2)`, written out.
    pub duration: String,
}

/// `dup_thumbnail_signature(message)`: what makes two pictures the same (a photo has no name, so all photos share one).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ThumbSig {
    pub key: String,
    pub size: i64,
    pub width: i64,
    pub height: i64,
}

/// `round(x, 2)` as a key: Rust's `{:.2}` rounds the float's exact value half to even, as Python's `round` does.
fn round2(x: f64) -> String {
    let s = format!("{x:.2}");
    if s == "-0.00" {
        "0.00".into()
    } else {
        s
    }
}

pub fn video_signature(m: &ScanMsg) -> VideoSig {
    let (width, height, duration) = video_dimensions(m);
    VideoSig { key: canonical_key(&safe_video_name(m)), size: m.size, width, height, duration: round2(duration) }
}

pub fn thumbnail_signature(m: &ScanMsg) -> ThumbSig {
    let (width, height) = image_dimensions(m);
    let key = if m.photo.is_some() { "__telegram_photo__".into() } else { canonical_key(&thumbnail_name(m)) };
    ThumbSig { key, size: m.size, width, height }
}

/// The plain names a video's thumbnail may carry: the video's own, with `.jpg` added, with `.jpg` in place of its extension, and with
/// its extension made part of the name (`clip_mp4.jpg`).
fn video_keys(video: &ScanMsg) -> Vec<String> {
    let name = safe_video_name(video);
    let (stem, suffix) = stem_suffix(path_name(&name));
    let mut keys = vec![canonical_key(&name), canonical_key(&format!("{name}.jpg")), canonical_key(&format!("{stem}.jpg"))];
    if !suffix.is_empty() {
        keys.push(canonical_key(&format!("{stem}_{}.jpg", suffix.trim_start_matches('.'))).replace(' ', ""));
    }
    let mut seen = HashSet::new();
    keys.retain(|k| !k.is_empty() && seen.insert(k.clone()));
    keys
}

/// `dup_pair_records(videos, thumbnails)`: each video's thumbnail (video id → picture), and the pictures taken. By name first, the
/// nearest by message id (Python tried the names in a set's order, so between two pictures as near on either side under different names
/// it had no fixed choice; here the names are tried in the order above); then the very next message.
pub fn pair_records<'a>(videos: &[&'a ScanMsg], thumbnails: &[&'a ScanMsg]) -> (Vec<(i64, &'a ScanMsg)>, HashSet<i64>) {
    let mut ordered: Vec<&ScanMsg> = videos.to_vec();
    ordered.sort_by_key(|m| m.id);
    let mut used = HashSet::new();
    let mut pairs: Vec<(i64, &ScanMsg)> = vec![];
    let mut by_key: HashMap<String, Vec<&ScanMsg>> = HashMap::new();
    for t in thumbnails {
        let key = canonical_key(&thumbnail_name(t));
        if !key.is_empty() {
            by_key.entry(key).or_default().push(t);
        }
    }
    for video in &ordered {
        let candidates: Vec<&ScanMsg> = video_keys(video).iter().flat_map(|k| by_key.get(k).into_iter().flatten()).filter(|t| !used.contains(&t.id)).copied().collect();
        if let Some(chosen) = candidates.iter().min_by_key(|t| (t.id - video.id).abs()) {
            pairs.push((video.id, chosen));
            used.insert(chosen.id);
        }
    }
    let by_id: HashMap<i64, &ScanMsg> = thumbnails.iter().map(|t| (t.id, *t)).collect();
    let mut paired: HashSet<i64> = pairs.iter().map(|(v, _)| *v).collect();
    for video in &ordered {
        if !paired.insert(video.id) {
            continue;
        }
        if let Some(next) = video.id.checked_add(1).and_then(|n| by_id.get(&n)) {
            if !used.contains(&next.id) {
                pairs.push((video.id, next));
                used.insert(next.id);
            }
        }
    }
    (pairs, used)
}

/// `duplicate_scan`'s `stats`.
#[derive(Clone, Debug, PartialEq)]
pub struct ScanStats {
    pub messages_scanned: i64,
    pub videos: usize,
    pub thumbnails: usize,
    pub pairs: usize,
    pub pair_duplicates: usize,
    pub video_only_duplicates: usize,
    pub thumbnail_only_duplicates: usize,
    pub source_messages_to_move: usize,
    pub elapsed_seconds: f64,
}

/// What `duplicate_scan` answers.
#[derive(Clone, Debug, PartialEq)]
pub struct ScanResult {
    pub videos: Vec<ScanMsg>,
    pub thumbnails: Vec<ScanMsg>,
    /// Video id → its thumbnail.
    pub pairs: Vec<(i64, ScanMsg)>,
    pub actions: Vec<Action>,
    pub stats: ScanStats,
}

impl ScanResult {
    /// What the duplicate finder takes from the scan.
    pub fn audit(&self) -> Audit {
        Audit { actions: self.actions.clone(), messages_scanned: self.stats.messages_scanned }
    }
}

/// What the scan asks of the app.
pub trait ScanHost {
    /// `print(line)` (`end` is the line's ending: "\n", or "" for the progress line).
    fn print(&self, line: &str, end: &str);
    /// `time.monotonic()`
    fn monotonic(&self) -> f64;
}

/// Groups in the order their first member came.
fn group_by<K: Eq + std::hash::Hash + Clone, T: Copy>(items: impl IntoIterator<Item = (K, T)>) -> Vec<Vec<T>> {
    let mut index: HashMap<K, usize> = HashMap::new();
    let mut groups: Vec<Vec<T>> = vec![];
    for (k, item) in items {
        let i = *index.entry(k).or_insert_with(|| {
            groups.push(vec![]);
            groups.len() - 1
        });
        groups[i].push(item);
    }
    groups
}

fn commas(n: impl Into<i64>) -> String {
    let n: i64 = n.into();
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

/// `duplicate_scan(client, source)` over the channel's messages, oldest first.
pub fn duplicate_scan<H: ScanHost>(host: &H, messages: impl IntoIterator<Item = ScanMsg>) -> ScanResult {
    let say = |line: &str| host.print(line, "\n");
    say(&format!("\n{}", "=".repeat(100)));
    say(" TELEGRAM DUPLICATE FINDER — FULL CHANNEL SCAN");
    say(&"=".repeat(100));
    say("Scan direction: TOP -> BOTTOM (oldest -> newest)");
    say("Step 1: identify video/thumbnail pairs.");
    say("Step 2: classify duplicate pairs, duplicate videos, and duplicate thumbnails.");
    say("No source message is changed during scanning.");

    let started = host.monotonic();
    let mut last_print = started;
    let (mut videos, mut thumbnails) = (vec![], vec![]);
    let mut scanned: i64 = 0;
    for m in messages {
        scanned += 1;
        if m.is_video {
            videos.push(m);
        } else if is_thumbnail_message(&m) {
            thumbnails.push(m);
        }
        let now = host.monotonic();
        if now - last_print >= 1.0 {
            host.print(&format!("\rScanned {} messages | videos {} | thumbnails/photos {}", commas(scanned), count(videos.len()), count(thumbnails.len())), "");
            last_print = now;
        }
    }

    let video_refs: Vec<&ScanMsg> = videos.iter().collect();
    let thumb_refs: Vec<&ScanMsg> = thumbnails.iter().collect();
    let (pairs, _used) = pair_records(&video_refs, &thumb_refs);
    let pair_of: HashMap<i64, &ScanMsg> = pairs.iter().copied().collect();

    let video_groups = group_by(videos.iter().map(|v| (video_signature(v), v)));
    let thumb_groups = group_by(thumbnails.iter().map(|t| (thumbnail_signature(t), t)));
    let pair_groups = group_by(videos.iter().filter_map(|v| pair_of.get(&v.id).map(|t| ((video_signature(v), thumbnail_signature(t)), (v, *t)))));

    let mut actions: Vec<Action> = vec![];
    let (mut pair_videos, mut pair_thumbs) = (HashSet::new(), HashSet::new());
    for mut group in pair_groups.into_iter().filter(|g| g.len() >= 2) {
        group.sort_by_key(|(v, t)| (v.id, t.id));
        for (v, t) in &group[..group.len() - 1] {
            actions.push(Action {
                kind: "PAIR_DUPLICATE".into(),
                message_ids: vec![v.id, t.id],
                video: Some(v.item()),
                thumbnail: Some(t.item()),
                reason: "older duplicate video + thumbnail pair".into(),
            });
            pair_videos.insert(v.id);
            pair_thumbs.insert(t.id);
        }
    }
    for mut group in video_groups.into_iter().filter(|g| g.len() >= 2) {
        group.sort_by_key(|v| v.id);
        for v in group[..group.len() - 1].iter().filter(|v| !pair_videos.contains(&v.id)) {
            actions.push(Action {
                kind: "VIDEO_ONLY_DUPLICATE".into(),
                message_ids: vec![v.id],
                video: Some(v.item()),
                thumbnail: None,
                reason: "older duplicate video; no duplicate thumbnail pair".into(),
            });
        }
    }
    for mut group in thumb_groups.into_iter().filter(|g| g.len() >= 2) {
        group.sort_by_key(|t| t.id);
        for t in group[..group.len() - 1].iter().filter(|t| !pair_thumbs.contains(&t.id)) {
            actions.push(Action {
                kind: "THUMBNAIL_ONLY_DUPLICATE".into(),
                message_ids: vec![t.id],
                video: None,
                thumbnail: Some(t.item()),
                reason: "older duplicate thumbnail; no duplicate pair".into(),
            });
        }
    }
    // One action a set of messages: the first, in the order of their lowest id.
    actions.sort_by_key(|a| a.message_ids.iter().copied().min());
    let mut seen = HashSet::new();
    actions.retain(|a| {
        let mut ids = a.message_ids.clone();
        ids.sort_unstable();
        seen.insert(ids)
    });

    let elapsed = host.monotonic() - started;
    let of = |kind: &str| actions.iter().filter(|a| a.kind == kind).count();
    let (pair_count, video_only, thumb_only) = (of("PAIR_DUPLICATE"), of("VIDEO_ONLY_DUPLICATE"), of("THUMBNAIL_ONLY_DUPLICATE"));
    let to_move: usize = actions.iter().map(|a| a.message_ids.len()).sum();
    say("\n\nSCAN COMPLETE");
    say(&format!("  Messages scanned       : {}", commas(scanned)));
    say(&format!("  Videos/video-documents : {}", count(videos.len())));
    say(&format!("  Images/photos          : {}", count(thumbnails.len())));
    say(&format!("  Valid video-thumbnail pairs: {}", count(pairs.len())));
    say(&format!("  Duplicate pairs to move: {}", count(pair_count)));
    say(&format!("  Duplicate videos only  : {}", count(video_only)));
    say(&format!("  Duplicate thumbnails only: {}", count(thumb_only)));
    say(&format!("  Source messages to move: {}", count(to_move)));
    say(&format!("  Scan time              : {elapsed:.1}s"));

    let stats = ScanStats {
        messages_scanned: scanned,
        videos: videos.len(),
        thumbnails: thumbnails.len(),
        pairs: pairs.len(),
        pair_duplicates: pair_count,
        video_only_duplicates: video_only,
        thumbnail_only_duplicates: thumb_only,
        source_messages_to_move: to_move,
        elapsed_seconds: elapsed,
    };
    let pairs = pairs.into_iter().map(|(v, t)| (v, t.clone())).collect();
    ScanResult { videos, thumbnails, pairs, actions, stats }
}
