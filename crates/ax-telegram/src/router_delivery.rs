//! The smart router's delivery preparation (`media_manager/mm_smart_router.py`: `_caption_values_with_provider_match`,
//! `_select_manager_thumbnail`, `ContactSheetUnavailable`, `_select_manager_thumbnail_with_retry`).
//!
//! Every video the router sends carries Archive X's 36-frame contact sheet, never a cover Telegram already had. For a local file the
//! sheet is made from the very bytes being sent; for a Telegram video it comes from the saved snapshots, or is made from Telegram when
//! that is allowed. A representative still is kept beside the sheet for the destination's library, which is never seeded from a grid.

use std::path::{Path, PathBuf};

use ax_config::pyfmt::{py_repr_str, py_strip, py_truthy, py_type_name};
use ax_core::pyjson::float_repr;
use ax_core::split_names::stem_suffix;
use serde_json::{Map, Value};

use crate::media_manager::path_name;
use crate::smart_router::RouterMsg;
use crate::thumbnail_capture::PyError;

/// `repr(value)`.
fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) if n.is_f64() => float_repr(n.as_f64().unwrap_or(0.0)),
        Value::Number(n) => n.to_string(),
        Value::String(s) => py_repr_str(s),
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(o) => format!("{{{}}}", o.iter().map(|(k, x)| format!("{}: {}", py_repr_str(k), py_repr(x))).collect::<Vec<_>>().join(", ")),
    }
}

/// `str(value)`.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// `str(a or b or ... or "").strip()`
fn text_of(values: &[Option<&Value>]) -> String {
    values.iter().flatten().find(|v| py_truthy(v)).map(|v| py_strip(&py_str(v)).to_string()).unwrap_or_default()
}

/// `for x in (value or [])`: a list's items, a text's characters, an object's keys; anything else truthy fails as Python's does.
fn py_iter(v: Option<&Value>) -> Result<Vec<Value>, PyError> {
    match v {
        None => Ok(vec![]),
        Some(v) if !py_truthy(v) => Ok(vec![]),
        Some(Value::Array(a)) => Ok(a.clone()),
        Some(Value::String(s)) => Ok(s.chars().map(|c| Value::String(c.to_string())).collect()),
        Some(Value::Object(o)) => Ok(o.keys().map(|k| Value::String(k.clone())).collect()),
        Some(other) => Err(("TypeError".into(), format!("'{}' object is not iterable", py_type_name(other)))),
    }
}

/// Distinct names in order, empty ones dropped.
fn push_unique(names: &mut Vec<Value>, name: String) {
    if !name.is_empty() && !names.iter().any(|n| n.as_str() == Some(name.as_str())) {
        names.push(Value::String(name));
    }
}

/// `_caption_values_with_provider_match(values, match)`: a provider's result laid over the caption's values, leaving alone what the
/// catalogue has locked (`title`, `site` for the studio, `performer`); tags and the date always come from the match when it has them.
pub fn caption_values_with_provider_match(values: &Map<String, Value>, m: Option<&Value>) -> Result<Map<String, Value>, PyError> {
    let Some(m) = m.filter(|m| py_truthy(m)) else { return Ok(values.clone()) };
    let Value::Object(m) = m else {
        return Err(("AttributeError".into(), format!("'{}' object has no attribute 'get'", py_type_name(m))));
    };
    let mut out = values.clone();
    let locks: Vec<String> = py_iter(values.get("mapping_locks"))?.iter().map(|x| py_strip(&py_str(x)).to_lowercase()).collect();
    let locked = |k: &str| locks.iter().any(|l| l == k);
    if !locked("title") {
        let title = text_of(&[m.get("title")]);
        if !title.is_empty() {
            out.insert("title".into(), Value::String(title));
        }
    }
    if !locked("site") {
        let studio = text_of(&[m.get("studio"), m.get("site")]);
        if !studio.is_empty() {
            out.insert("studio".into(), Value::String(studio));
        }
    }
    if !locked("performer") {
        let raw = [m.get("performer_details"), m.get("performers")].into_iter().flatten().find(|v| py_truthy(v));
        let mut names = vec![];
        for item in py_iter(raw)? {
            let name = match &item {
                Value::Object(o) => o.get("name").cloned().unwrap_or(Value::Null),
                other => other.clone(),
            };
            push_unique(&mut names, text_of(&[Some(&name)]));
        }
        if !names.is_empty() {
            out.insert("performers".into(), Value::Array(names));
        }
    }
    let mut tags = vec![];
    for tag in py_iter(m.get("tags"))? {
        push_unique(&mut tags, text_of(&[Some(&tag)]));
    }
    if !tags.is_empty() {
        out.insert("tags".into(), Value::Array(tags));
    }
    let date = text_of(&[m.get("date")]);
    if !date.is_empty() {
        out.insert("date".into(), Value::String(date));
    }
    Ok(out)
}

/// A sheet's bytes and its type, as the snapshot service gives them.
pub type SheetBytes = (Vec<u8>, Option<String>);

/// What the contact-sheet choice asks of the app (`engines/thumbnail_cache.py`, `core/internal_media.py`, PIL).
pub trait SheetHost {
    /// `MEDIA_MANAGER_DB is not None`
    fn has_db(&self) -> bool;
    /// `local_playback_contact_sheet_cached_sync(path)`: the saved sheet of a local file, if there is one.
    fn local_sheet_cached(&self, video: &Path) -> Result<Option<PathBuf>, PyError>;
    /// `internal_media.probe(path)`
    fn probe(&self, video: &Path) -> Result<Value, PyError>;
    /// `ensure_local_playback_contact_sheet(db, path, metadata=, force=)`
    fn ensure_local_sheet(&self, video: &Path, metadata: &Value, force: bool) -> Result<PathBuf, PyError>;
    /// `local_playback_snapshot_path(path)`
    fn local_snapshot_path(&self, video: &Path) -> Result<PathBuf, PyError>;
    /// `playback_snapshot_sheet_from_saved_frames_sync(db, channel_id, message_id)`: the sheet and its type.
    fn saved_frames_sheet(&self, channel_id: i64, message_id: i64) -> Result<Option<SheetBytes>, PyError>;
    /// `ensure_playback_snapshot_sheet(db, adapter, channel_id, message_id, message=, force=)`: the sheet and its type.
    fn ensure_sheet(&self, channel_id: i64, message: &RouterMsg, force: bool) -> Result<Option<SheetBytes>, PyError>;
    /// `Image.open(path).verify()` passes.
    fn verify_image(&self, path: &Path) -> bool;
    /// `playback_snapshot_cached_sync(db, channel_id, message_id)`: the representative still.
    fn snapshot_cached(&self, channel_id: i64, message_id: i64) -> Result<Option<Vec<u8>>, PyError>;
    /// `print(line)`
    fn print(&self, line: &str);
}

/// `_select_manager_thumbnail`'s inputs.
#[derive(Clone, Debug, Default)]
pub struct SheetRequest<'a> {
    /// `canonical_peer_id(source)`
    pub channel_id: i64,
    pub source_video: Option<&'a RouterMsg>,
    pub generate_fallback: bool,
    pub local_video_path: Option<&'a Path>,
    pub display_name: Option<&'a str>,
    pub force_snapshot: bool,
}

/// The kind `_select_manager_thumbnail` names every sheet it gives.
pub const SHEET_KIND: &str = "playback-contact-sheet-36";

/// `{stem}_contact-sheet.jpg` and `{stem}_representative.jpg` for the chosen name: the display name, else the video's own name.
fn stem_for(r: &SheetRequest) -> Result<String, PyError> {
    let chosen = match r.display_name.filter(|n| !n.is_empty()) {
        Some(n) => n.to_string(),
        None => match r.source_video {
            Some(v) => v.msg.safe_video_name(),
            None => return Err(("AttributeError".into(), "'NoneType' object has no attribute 'id'".into())),
        },
    };
    let stem = stem_suffix(path_name(&chosen)).0;
    Ok(if stem.is_empty() { "video".into() } else { stem.to_string() })
}

fn io_error(e: std::io::Error, path: &Path) -> PyError {
    let class = if e.kind() == std::io::ErrorKind::NotFound { "FileNotFoundError" } else { "OSError" };
    (class.into(), format!("[Errno {}] {}: {}", e.raw_os_error().unwrap_or(0), e, py_repr_str(&path.to_string_lossy())))
}

fn copy_bytes(from: &Path, to: &Path) -> Result<Vec<u8>, PyError> {
    let data = std::fs::read(from).map_err(|e| io_error(e, from))?;
    std::fs::write(to, &data).map_err(|e| io_error(e, to))?;
    Ok(data)
}

/// `_select_manager_thumbnail(...)`: the contact sheet's bytes and where it was written in the temporary folder, or nothing when there
/// is none to give.
pub fn select_manager_thumbnail<H: SheetHost>(host: &H, r: &SheetRequest, tempdir: &Path) -> Result<Option<(Vec<u8>, PathBuf)>, PyError> {
    let stem = stem_for(r)?;
    let out = tempdir.join(format!("{stem}_contact-sheet.jpg"));
    let representative = tempdir.join(format!("{stem}_representative.jpg"));
    if let Some(local) = r.local_video_path {
        if !r.generate_fallback {
            let Some(sheet) = host.local_sheet_cached(local)? else { return Ok(None) };
            return Ok(Some((copy_bytes(&sheet, &out)?, out)));
        }
        let metadata = host.probe(local).unwrap_or_else(|_| Value::Object(Map::new()));
        let sheet = host.ensure_local_sheet(local, &metadata, r.force_snapshot)?;
        let data = copy_bytes(&sheet, &out)?;
        if let Ok(rep) = host.local_snapshot_path(local) {
            if rep.is_file() {
                let _ = copy_bytes(&rep, &representative);
            }
        }
        return Ok(Some((data, out)));
    }
    let Some(video) = r.source_video else { return Ok(None) };
    if !host.has_db() {
        return Err(("RuntimeError".into(), "Archive X database is required for 36-frame Telegram contact-sheet delivery".into()));
    }
    let message_id = video.msg.id;
    let sheet = if r.generate_fallback { host.ensure_sheet(r.channel_id, video, r.force_snapshot)? } else { host.saved_frames_sheet(r.channel_id, message_id)? };
    let Some((data, mime)) = sheet else { return Ok(None) };
    if data.is_empty() || !mime.unwrap_or_default().to_lowercase().starts_with("image/") {
        return Err(("RuntimeError".into(), "Contact-sheet service returned invalid image data".into()));
    }
    std::fs::write(&out, &data).map_err(|e| io_error(e, &out))?;
    if !host.verify_image(&out) {
        return Err(("RuntimeError".into(), "Generated Telegram contact sheet failed JPEG/image verification".into()));
    }
    if let Ok(Some(still)) = host.snapshot_cached(r.channel_id, message_id) {
        let _ = std::fs::write(&representative, still);
    }
    Ok(Some((data, out)))
}

/// The class `_select_manager_thumbnail_with_retry` raises when no sheet could be had.
pub const CONTACT_SHEET_UNAVAILABLE: &str = "ContactSheetUnavailable";

/// `_select_manager_thumbnail_with_retry(...)`: the sheet, tried twice when it may be made from Telegram; with saved snapshots only,
/// looked for once (an error then is passed on as it is).
pub fn select_manager_thumbnail_with_retry<H: SheetHost>(host: &H, r: &SheetRequest, tempdir: &Path) -> Result<(Vec<u8>, PathBuf), PyError> {
    if !r.generate_fallback {
        return match select_manager_thumbnail(host, r, tempdir)? {
            Some((data, path)) if !data.is_empty() => Ok((data, path)),
            _ => Err((
                CONTACT_SHEET_UNAVAILABLE.into(),
                "Needs snapshots: this video has no saved 36-frame snapshot set, and the transfer is set to skip such videos. \
                 Scan the channel (or choose 'Make missing snapshots from Telegram first') and run the transfer again."
                    .into(),
            )),
        };
    }
    let mut last: PyError = (String::new(), String::new());
    for attempt in 1..=2 {
        let got = select_manager_thumbnail(host, r, tempdir).and_then(|got| match got {
            Some((data, path)) if !data.is_empty() => Ok((data, path)),
            _ => Err(("RuntimeError".into(), "Archive X 36-frame contact sheet was not available".into())),
        });
        match got {
            Ok(sheet) => return Ok(sheet),
            Err(e) => {
                host.print(&format!("  Contact sheet attempt {attempt}/2 failed: {}: {}", e.0, e.1));
                last = e;
            }
        }
    }
    Err((CONTACT_SHEET_UNAVAILABLE.into(), format!("Needs snapshots: Archive X 36-frame contact sheet failed twice ({}: {})", last.0, last.1)))
}
