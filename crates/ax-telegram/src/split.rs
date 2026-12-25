//! Split videos: recognizing volumes, finding whole groups in a channel, mapping a byte range of the whole file to its volumes, and
//! cutting a video into playable parts with FFmpeg (`core/split_files.py`).
//!
//! Two kinds of volume share the same registry rows:
//! - raw byte volumes of older builds, `Movie.mkv.001`, `Movie.mkv.002`;
//! - playable parts of current builds, `Movie.part01.mkv`: FFmpeg copies the streams and cuts at keyframes, so each part plays alone.
//!
//! The registry writes of a group (`store_split_group`, `finalize_split_group`, `load_split_group`) are `ax_db::split_groups`.

use std::path::{Path, PathBuf};

use ax_config::pyfmt::{py_float_str, py_int_str, py_repr_str, py_truthy};
use serde_json::{json, Map, Value};

use crate::media_names::{path_name, stem_suffix};

/// Why a split could not be read, mapped or made.
#[derive(Debug)]
pub enum SplitError {
    /// The volumes are missing, inconsistent or cannot be made (Python's `SplitFileError`).
    Invalid(String),
    /// A byte range outside the file, or a bad argument (Python's `ValueError`).
    Value(String),
    /// A tool could not be started, or a file could not be read or written.
    Io(std::io::Error),
}

impl SplitError {
    pub fn py_class(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "SplitFileError",
            Self::Value(_) => "ValueError",
            Self::Io(_) => "OSError",
        }
    }
}

impl std::fmt::Display for SplitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(t) | Self::Value(t) => f.write_str(t),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SplitError {}

impl From<std::io::Error> for SplitError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

fn invalid(text: impl Into<String>) -> SplitError {
    SplitError::Invalid(text.into())
}

/// A raw byte volume's name, parsed.
#[derive(Clone, Debug, PartialEq)]
pub struct SplitVolumeName {
    pub logical_filename: String,
    pub index: i64,
    pub suffix_width: usize,
}

/// `recognize_split_volume`: `<name>.<extension>.<3 or more digits>`, written as Archive X writes it (`.001`, never `.0001` for 1),
/// so `Show Part 01.mkv` or `Movie CD01.mkv` are not volumes.
pub fn recognize_split_volume(filename: &str) -> Option<SplitVolumeName> {
    let name = path_name(filename);
    let (logical, digits) = name.rsplit_once('.')?;
    if digits.len() < 3 || !digits.bytes().all(|b| b.is_ascii_digit()) || logical.contains('\n') {
        return None;
    }
    // the logical name needs an extension: a dot, then 1 to 32 of [A-Za-z0-9_-] beginning with a letter or digit, after something
    let (before, ext) = logical.rsplit_once('.')?;
    if !crate::media_names::is_volume_extension(ext) || before.is_empty() {
        return None;
    }
    let index: i64 = digits.parse().ok()?;
    if index < 1 || digits != format!("{index:03}") {
        return None;
    }
    Some(SplitVolumeName { logical_filename: logical.to_string(), index, suffix_width: digits.len() })
}

/// One volume on disk.
#[derive(Clone, Debug, PartialEq)]
pub struct SplitVolume {
    pub index: i64,
    pub path: PathBuf,
    pub size: i64,
}

/// A complete set of volumes, in order.
#[derive(Clone, Debug, PartialEq)]
pub struct SplitVolumeSet {
    pub logical_filename: String,
    pub volumes: Vec<SplitVolume>,
    pub total_size: i64,
}

/// `int(value)` of a JSON value: a whole number, a float cut toward zero, a bool, or a text Python's `int` reads.
pub fn py_int(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64)),
        Value::String(s) => py_int_str(s).ok(),
        _ => None,
    }
}

/// `float(value)` of a JSON value.
pub fn py_float(v: &Value) -> Option<f64> {
    match v {
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => py_float_str(s).ok(),
        _ => None,
    }
}

/// `str(value)` of a JSON value, as Python prints it.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

/// `row.get(a) or row.get(b) or ...`: the first truthy value.
fn first<'a>(row: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().filter_map(|k| row.get(*k)).find(|v| py_truthy(v))
}

/// `int(a or b or 0)`, with a value Python's `int` cannot read as `None`.
fn int_or(row: &Map<String, Value>, keys: &[&str]) -> Option<i64> {
    first(row, keys).map_or(Some(0), py_int)
}

/// `mimetypes.guess_type(name)[0]` from Python's own table (the one it has without reading the system's), for the containers a
/// split group holds. Python also reads the system's table, which differs between machines; Archive X keeps to its own.
pub fn guess_mime(name: &str) -> Option<&'static str> {
    let (_, suffix) = stem_suffix(path_name(name));
    let ext = suffix.to_lowercase();
    Some(match ext.as_str() {
        ".mp4" => "video/mp4",
        ".mov" | ".qt" => "video/quicktime",
        ".avi" => "video/x-msvideo",
        ".webm" => "video/webm",
        ".mpg" | ".mpeg" | ".mpe" | ".m1v" => "video/mpeg",
        ".mpa" => "video/mpeg",
        ".3gp" => "audio/3gpp",
        ".zip" => "application/zip",
        ".tar" => "application/x-tar",
        ".bin" => "application/octet-stream",
        ".jpg" | ".jpeg" | ".jpe" => "image/jpeg",
        ".png" => "image/png",
        ".gif" => "image/gif",
        ".txt" => "text/plain",
        ".pdf" => "application/pdf",
        ".mp3" => "audio/mpeg",
        _ => return None,
    })
}

/// `discover_telegram_split_groups`: whole split groups among a channel's documents (rows with `id`, `name`, `size` and optionally
/// `record`). A new `.001` begins a new group, so a name uploaded twice gives two groups; a group needs two or more volumes,
/// numbered from 001 without a gap, posted in order and none empty. Its contact sheet is the first `<stem>.jpg` (or `.jpeg`) after
/// its last volume and before the next `.001` of the same name. Newest group first, as Python's dicts.
pub fn discover_telegram_split_groups(records: &[Value]) -> Vec<Value> {
    struct Volume {
        row: Map<String, Value>,
        id: i64,
        size: i64,
        parsed: SplitVolumeName,
    }
    struct Image {
        id: i64,
        name: String,
    }
    let mut volumes: Vec<Volume> = Vec::new();
    let mut images: Vec<Image> = Vec::new();
    for row in records.iter().filter_map(Value::as_object) {
        let (Some(id), Some(size)) = (int_or(row, &["id", "message_id"]), int_or(row, &["size", "size_bytes"])) else { continue };
        if id <= 0 {
            continue;
        }
        let name = path_name(&first(row, &["name", "filename"]).map(py_str).unwrap_or_default()).to_string();
        if let Some(parsed) = recognize_split_volume(&name) {
            let mut row = row.clone();
            row.insert("id".into(), json!(id));
            row.insert("name".into(), json!(name));
            row.insert("size".into(), json!(size));
            volumes.push(Volume { row, id, size, parsed });
        } else if [".jpg", ".jpeg"].contains(&ax_core::text::casefold(stem_suffix(&name).1).as_str()) && size > 0 {
            images.push(Image { id, name });
        }
    }
    // the groups of each name, names in the order first seen
    let mut names: Vec<String> = Vec::new();
    for v in &volumes {
        if !names.contains(&v.parsed.logical_filename) {
            names.push(v.parsed.logical_filename.clone());
        }
    }
    let mut groups: Vec<Value> = Vec::new();
    for logical in &names {
        let mut entries: Vec<&Volume> = volumes.iter().filter(|v| &v.parsed.logical_filename == logical).collect();
        entries.sort_by_key(|v| (v.id, v.parsed.index));
        let mut candidates: Vec<Vec<&Volume>> = Vec::new();
        let mut open = false;
        for entry in entries {
            if entry.parsed.index == 1 {
                candidates.push(vec![entry]);
                open = true;
            } else if open {
                let current = candidates.last_mut().expect("an open group");
                if entry.id > current.last().expect("a volume").id {
                    current.push(entry);
                }
            }
            // a .002 with no .001 before it stays alone
        }
        for (ci, candidate) in candidates.iter().enumerate() {
            let mut ordered = candidate.clone();
            ordered.sort_by_key(|v| v.parsed.index);
            let indices: Vec<i64> = ordered.iter().map(|v| v.parsed.index).collect();
            let ids: Vec<i64> = ordered.iter().map(|v| v.id).collect();
            let sizes: Vec<i64> = ordered.iter().map(|v| v.size).collect();
            let mut sorted_ids = ids.clone();
            sorted_ids.sort();
            if indices.len() < 2 || indices != (1..=indices.len() as i64).collect::<Vec<_>>() || sizes.iter().any(|s| *s <= 0) || ids != sorted_ids {
                continue;
            }
            let primary = &ordered[0].row;
            let last_part = *ids.iter().max().expect("volumes");
            let next_primary = candidates.iter().enumerate().filter(|(i, _)| *i != ci).map(|(_, c)| c[0].id).filter(|id| *id > last_part).min();
            let stem = stem_suffix(logical).0;
            let sheet_names = [ax_core::text::casefold(&format!("{stem}.jpg")), ax_core::text::casefold(&format!("{stem}.jpeg"))];
            let thumbnail = images
                .iter()
                .filter(|im| sheet_names.contains(&ax_core::text::casefold(&im.name)) && im.id > last_part && next_primary.is_none_or(|n| im.id < n))
                .map(|im| im.id)
                .min();
            let raw = primary.get("record").filter(|r| py_truthy(r)).and_then(Value::as_object).cloned().unwrap_or_default();
            let fact = |key: &str| first(primary, &[key]).or_else(|| first(&raw, &[key]));
            let mime = guess_mime(logical).map(str::to_string).unwrap_or_else(|| fact("mime").map(py_str).unwrap_or_else(|| "application/octet-stream".into()));
            let parts: Vec<Value> = ordered
                .iter()
                .map(|v| {
                    json!({
                        "part_index": v.parsed.index, "message_id": v.id, "logical_filename": logical,
                        "telegram_filename": py_str(&v.row["name"]), "size_bytes": v.size,
                        "record": v.row.get("record").filter(|r| py_truthy(r)).cloned().unwrap_or_else(|| json!({})),
                    })
                })
                .collect();
            let float = |key: &str| fact(key).and_then(py_float).unwrap_or(0.0);
            let int = |key: &str| fact(key).and_then(py_int).unwrap_or(0);
            let text = |key: &str| fact(key).map(py_str).unwrap_or_default();
            groups.push(json!({
                "id": ids[0], "name": logical, "size": sizes.iter().sum::<i64>(), "duration": float("duration"), "mime": mime,
                "caption": text("caption"), "thumbnail_message_id": thumbnail, "is_split_group": true, "_split_group_parts": parts,
                "_split_group_part_ids": ids, "_split_group_seen_part_ids": ids, "_split_group_part_count": ordered.len(),
                "width": int("width"), "height": int("height"), "fps": float("fps"), "bitrate": int("bitrate"), "codec": text("codec"),
                "audio_codec": text("audio_codec"),
            }));
        }
    }
    groups.sort_by_key(|g| std::cmp::Reverse(g["id"].as_i64().unwrap_or(0)));
    groups
}

/// A volume's share of a byte range of the whole file (both ends inclusive).
#[derive(Clone, Debug, PartialEq)]
pub struct SplitByteRange {
    pub part_index: i64,
    pub message_id: i64,
    pub logical_start: i64,
    pub logical_end: i64,
    pub local_start: i64,
    pub local_end: i64,
    pub telegram_filename: String,
}

impl SplitByteRange {
    pub fn to_json(&self) -> Value {
        json!({
            "part_index": self.part_index, "message_id": self.message_id, "logical_start": self.logical_start,
            "logical_end": self.logical_end, "local_start": self.local_start, "local_end": self.local_end,
            "telegram_filename": self.telegram_filename,
        })
    }
}

/// `map_split_range`: the volumes, and the bytes of each, that hold `start..=end` of the whole file (`end` is cut to the last byte).
/// Refused when the volumes have gaps, a repeated or empty volume, or sizes that do not add up to `total_size`.
pub fn map_split_range(parts: &[Value], start: i64, end: i64, total_size: Option<i64>) -> Result<Vec<SplitByteRange>, SplitError> {
    let field = |p: &Value, k: &str| p.get(k).filter(|v| py_truthy(v)).map_or(Some(0), py_int);
    let mut rows: Vec<(&Value, i64)> = parts.iter().map(|p| (p, field(p, "part_index").unwrap_or(0))).collect();
    rows.sort_by_key(|(_, i)| *i);
    if rows.is_empty() {
        return Err(invalid("Split-file range has no registered volumes"));
    }
    if rows.iter().enumerate().any(|(i, (_, idx))| *idx != i as i64 + 1) {
        return Err(invalid("Split-file range has missing or duplicate volume indices"));
    }
    let sizes: Vec<i64> = rows.iter().map(|(p, _)| field(p, "size_bytes").unwrap_or(0)).collect();
    if sizes.iter().any(|s| *s <= 0) {
        return Err(invalid("Split-file range contains an empty or invalid volume"));
    }
    let summed: i64 = sizes.iter().sum();
    if let Some(total) = total_size {
        if summed != total {
            return Err(invalid(format!("Split-file part sizes total {summed}; expected logical size {total}")));
        }
    }
    let logical_size = total_size.unwrap_or(summed);
    if start < 0 || end < start || start >= logical_size {
        return Err(SplitError::Value("Invalid split-file byte range".into()));
    }
    let end = end.min(logical_size - 1);
    let mut starts = Vec::with_capacity(sizes.len());
    let mut acc = 0;
    for s in &sizes {
        starts.push(acc);
        acc += s;
    }
    let first_part = starts.partition_point(|s| *s <= start) - 1;
    let mut mapped = Vec::new();
    for i in first_part..rows.len() {
        let part_start = starts[i];
        let part_end = part_start + sizes[i] - 1;
        if part_start > end {
            break;
        }
        let (lo, hi) = (start.max(part_start), end.min(part_end));
        let (part, index) = rows[i];
        let message_id = field(part, "message_id").unwrap_or(0);
        if message_id <= 0 {
            let shown = part.get("part_index").map(py_str).unwrap_or_else(|| "None".into());
            return Err(invalid(format!("Split volume {shown} has no valid Telegram message ID")));
        }
        mapped.push(SplitByteRange {
            part_index: index,
            message_id,
            logical_start: lo,
            logical_end: hi,
            local_start: lo - part_start,
            local_end: hi - part_start,
            telegram_filename: path_name(&part.get("telegram_filename").filter(|v| py_truthy(v)).map(py_str).unwrap_or_default()).to_string(),
        });
    }
    let expected = end - start + 1;
    let actual: i64 = mapped.iter().map(|m| m.local_end - m.local_start + 1).sum();
    if actual != expected {
        return Err(invalid(format!("Split-file range maps to {actual} bytes; expected {expected}")));
    }
    Ok(mapped)
}

/// What a tool printed and how it ended.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Runs FFmpeg and FFprobe (a test gives one that answers from a script).
pub trait ToolRunner {
    fn run(&self, args: &[String]) -> std::io::Result<ToolOutput>;
}

/// The real tools.
pub struct SystemTools;

impl ToolRunner for SystemTools {
    fn run(&self, args: &[String]) -> std::io::Result<ToolOutput> {
        let out = std::process::Command::new(&args[0]).args(&args[1..]).stdin(std::process::Stdio::null()).output()?;
        Ok(ToolOutput {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// `_size_packed_cut_times` once FFprobe has answered: keyframe times to cut at, so each part holds just under `target_bytes`, from
/// the video stream's index (`vprobe`) and every packet (`stream_index,pts_time,dts_time,size,flags`). Empty when there is too little
/// to go on; the caller then cuts by time.
pub fn pack_cut_times(vprobe: &str, packets: &str, target_bytes: f64) -> Vec<f64> {
    let first_line = if vprobe.is_empty() { "0" } else { vprobe.trim() };
    let Some(Ok(video_index)) = first_line.lines().next().map(py_int_str) else { return Vec::new() };
    let mut found: Vec<(f64, i64, bool)> = Vec::new();
    for line in packets.lines() {
        let f: Vec<&str> = line.split(',').collect();
        if f.len() < 5 {
            continue;
        }
        let Ok(idx) = py_int_str(f[0]) else { continue };
        let ts = if f[1].is_empty() || f[1] == "N/A" { f[2] } else { f[1] };
        let (Ok(t), Ok(size)) = (py_float_str(ts), py_int_str(f[3])) else { continue };
        found.push((t, size, idx == video_index && f[4].contains('K')));
    }
    if found.is_empty() {
        return Vec::new();
    }
    found.sort_by(|a, b| a.0.total_cmp(&b.0));
    let keyframes: Vec<f64> = found.iter().filter(|p| p.2).map(|p| p.0).collect();
    if keyframes.len() < 2 {
        return Vec::new();
    }
    // the bytes before each keyframe
    let mut before = vec![0i64; keyframes.len()];
    let (mut total, mut ki) = (0i64, 0usize);
    for (t, size, _) in &found {
        while ki < keyframes.len() && keyframes[ki] <= *t {
            before[ki] = total;
            ki += 1;
        }
        total += size;
    }
    while ki < keyframes.len() {
        before[ki] = total;
        ki += 1;
    }
    let mut cuts: Vec<f64> = Vec::new();
    let mut start_bytes = 0i64;
    let mut prev: Option<usize> = None;
    for k in 1..keyframes.len() {
        if let Some(p) = prev {
            if (before[k] - start_bytes) as f64 > target_bytes && keyframes[p] > cuts.last().copied().unwrap_or(0.0) {
                cuts.push(keyframes[p]);
                start_bytes = before[p];
            }
        }
        prev = Some(k);
    }
    cuts
}

/// `_size_packed_cut_times`: FFprobe asked for the video stream and the packets of `source`, then [`pack_cut_times`].
pub fn size_packed_cut_times(tools: &dyn ToolRunner, ffprobe: &str, source: &Path, target: f64) -> Vec<f64> {
    let src = source.display().to_string();
    let run = |args: &[&str]| -> Option<String> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        tools.run(&args).ok().filter(|o| o.code == 0).map(|o| o.stdout)
    };
    let Some(vprobe) = run(&[ffprobe, "-v", "error", "-select_streams", "v:0", "-show_entries", "stream=index", "-of", "csv=p=0", &src]) else {
        return Vec::new();
    };
    // Python reads the stream index before it asks for the packets
    let first_line = if vprobe.is_empty() { "0" } else { vprobe.trim() };
    if !first_line.lines().next().is_some_and(|l| py_int_str(l).is_ok()) {
        return Vec::new();
    }
    let Some(packets) = run(&[ffprobe, "-v", "error", "-show_entries", "packet=stream_index,pts_time,dts_time,size,flags", "-of", "csv=p=0", &src]) else {
        return Vec::new();
    };
    pack_cut_times(&vprobe, &packets, target)
}

/// Python's text of `subprocess.CalledProcessError`.
fn called_process_error(args: &[String], code: i32) -> String {
    let shown: Vec<String> = args.iter().map(|a| py_repr_str(a)).collect();
    format!("Command '[{}]' returned non-zero exit status {code}.", shown.join(", "))
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// `split_video_into_playable_parts`: cut a video into parts of at most `max_part_bytes`, each playable alone (`stem.part01.ext`; an
/// MP4 family source stays MP4, any other becomes Matroska), into `output_dir`. FFmpeg copies the streams and cuts at keyframes in one
/// pass, aiming at 92% of the limit; a part over the limit makes it try again with smaller parts (8 tries at most). The source is not
/// changed; the parts made are removed again when it fails. Finding FFmpeg is the caller's.
pub fn split_video_into_playable_parts(
    tools: &dyn ToolRunner,
    source: &Path,
    output_dir: &Path,
    max_part_bytes: i64,
    logical_filename: Option<&str>,
    ffmpeg: Option<&str>,
    ffprobe: Option<&str>,
) -> Result<SplitVolumeSet, SplitError> {
    let limit = max_part_bytes;
    if limit <= 0 {
        return Err(SplitError::Value("max_part_bytes must be positive".into()));
    }
    let meta = std::fs::metadata(source).ok().filter(|m| m.is_file() && m.len() > 0);
    let Some(meta) = meta else { return Err(invalid("Split-upload source must be a non-empty regular file")) };
    let source_name = file_name(source);
    let logical_name = path_name(logical_filename.filter(|n| !n.is_empty()).unwrap_or(&source_name)).to_string();
    if logical_name.is_empty() || logical_name == ".." {
        return Err(invalid("A safe logical filename is required for split upload"));
    }
    let (Some(ffmpeg), Some(ffprobe)) = (ffmpeg.filter(|f| !f.is_empty()), ffprobe.filter(|f| !f.is_empty())) else {
        return Err(invalid("FFmpeg is required for playable-part splitting but was not found"));
    };
    let src = source.display().to_string();
    let probe_args: Vec<String> = [ffprobe, "-v", "error", "-show_format", "-show_streams", "-of", "json", &src].iter().map(|a| a.to_string()).collect();
    let probe = tools.run(&probe_args)?;
    if probe.code != 0 {
        return Err(invalid(format!("FFprobe failed on {source_name}: {}", called_process_error(&probe_args, probe.code))));
    }
    let probe_text = if probe.stdout.is_empty() { "{}" } else { probe.stdout.as_str() };
    let probe: Value = serde_json::from_str(probe_text).map_err(|e| invalid(format!("FFprobe failed on {source_name}: {e}")))?;
    let duration = probe.get("format").and_then(|f| f.get("duration")).filter(|d| py_truthy(d)).map_or(Some(0.0), py_float).unwrap_or(0.0);
    if duration <= 0.0 {
        return Err(invalid(format!("Cannot split {source_name}: no duration detected")));
    }
    let has_video = probe.get("streams").and_then(Value::as_array).is_some_and(|s| s.iter().any(|st| st.get("codec_type") == Some(&json!("video"))));
    if !has_video {
        return Err(invalid(format!("Cannot split {source_name}: no video stream")));
    }
    let total_size = meta.len() as i64;
    let mp4 = [".mp4", ".m4v", ".mov"].contains(&stem_suffix(&source_name).1.to_lowercase().as_str());
    let ext = if mp4 { ".mp4" } else { ".mkv" };
    let stem = stem_suffix(&logical_name).0.to_string();
    std::fs::create_dir_all(output_dir)?;
    let (maps, mux): (&[&str], &[&str]) = if mp4 {
        (&["-map", "0:v:0", "-map", "0:a?", "-sn", "-dn"], &["-segment_format", "mp4", "-segment_format_options", "movflags=+faststart"])
    } else {
        (&["-map", "0:v", "-map", "0:a?", "-map", "0:s?", "-dn"], &["-segment_format", "matroska"])
    };
    let mut target = limit as f64 * 0.92;
    let mut segment_time = (duration * target / total_size.max(1) as f64).max(2.0);
    let mut created: Vec<PathBuf> = Vec::new();
    let mut attempt_all = || -> Result<(), SplitError> {
        let mut cut_times = size_packed_cut_times(tools, ffprobe, source, target);
        for attempt in 0..8 {
            let work = output_dir.join(format!(".segments_{attempt}"));
            std::fs::create_dir_all(&work)?;
            let pattern = work.join(format!("seg%05d{ext}"));
            let spec = if cut_times.is_empty() {
                vec!["-segment_time".to_string(), format!("{segment_time:.3}")]
            } else {
                vec!["-segment_times".to_string(), cut_times.iter().map(|t| format!("{t:.6}")).collect::<Vec<_>>().join(",")]
            };
            let mut cmd: Vec<String> = [ffmpeg, "-y", "-nostdin", "-loglevel", "error", "-i", &src].iter().map(|a| a.to_string()).collect();
            cmd.extend(maps.iter().map(|a| a.to_string()));
            cmd.extend(["-c", "copy", "-avoid_negative_ts", "make_zero", "-f", "segment"].iter().map(|a| a.to_string()));
            cmd.extend(spec);
            cmd.extend(["-reset_timestamps", "1", "-break_non_keyframes", "0"].iter().map(|a| a.to_string()));
            cmd.extend(mux.iter().map(|a| a.to_string()));
            cmd.push(pattern.display().to_string());
            let result = tools.run(&cmd)?;
            if result.code != 0 {
                let text: String = result.stderr.trim().chars().take(500).collect();
                return Err(invalid(format!("FFmpeg split failed: {text}")));
            }
            let mut segments: Vec<(PathBuf, i64)> = std::fs::read_dir(&work)?
                .filter_map(Result::ok)
                .filter_map(|e| e.metadata().ok().filter(|m| m.is_file() && m.len() > 0).map(|m| (e.path(), m.len() as i64)))
                .collect();
            segments.sort();
            if segments.is_empty() {
                return Err(invalid("FFmpeg produced no output parts"));
            }
            let biggest = segments.iter().map(|s| s.1).max().expect("segments");
            if biggest <= limit {
                for (i, (seg, _)) in segments.iter().enumerate() {
                    let last = output_dir.join(format!("{stem}.part{:02}{ext}", i + 1));
                    std::fs::rename(seg, &last)?;
                    created.push(last);
                }
                let _ = std::fs::remove_dir(&work);
                return Ok(());
            }
            // too large: one keyframe interval can be long, so smaller parts are asked for
            for (seg, _) in &segments {
                let _ = std::fs::remove_file(seg);
            }
            let _ = std::fs::remove_dir(&work);
            if !cut_times.is_empty() {
                target *= 0.95 * limit as f64 / biggest as f64;
                cut_times = size_packed_cut_times(tools, ffprobe, source, target);
                if !cut_times.is_empty() {
                    continue;
                }
            }
            let new_time = segment_time * (target / biggest as f64) * 0.9;
            if new_time < 1.0 || new_time >= segment_time {
                return Err(invalid(format!(
                    "Cannot split {source_name} into parts below {limit} bytes: a single keyframe interval is larger than the limit \
                     ({biggest} bytes). Re-encode with shorter keyframe spacing or use Optimize."
                )));
            }
            segment_time = new_time;
        }
        Err(invalid(format!("Could not split {source_name} under the {limit}-byte part limit")))
    };
    let outcome = attempt_all();
    if let Err(e) = outcome {
        for part in &created {
            let _ = std::fs::remove_file(part);
        }
        return Err(e);
    }
    let mut volumes = Vec::new();
    for (i, path) in created.iter().enumerate() {
        let size = match std::fs::metadata(path) {
            Ok(m) => m.len() as i64,
            Err(e) => {
                for part in &created {
                    let _ = std::fs::remove_file(part);
                }
                return Err(e.into());
            }
        };
        volumes.push(SplitVolume { index: i as i64 + 1, path: path.clone(), size });
    }
    Ok(SplitVolumeSet { logical_filename: logical_name, total_size: volumes.iter().map(|v| v.size).sum(), volumes })
}
