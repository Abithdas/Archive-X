//! The local half of uploading a folder of photos (`engines/photo_uploader.py`): which files are photos, what a folder holds, a photo's
//! fingerprint and key, and how its name is compared with a document already in the channel.
//!
//! The upload job itself (`run`: sending, verifying the destination, resuming) is not here yet.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use ax_config::pyfmt::{py_repr_str, py_strip};
use ax_core::split_names::stem_suffix;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::local_videos::realpath;

/// `PHOTO_EXTENSIONS`: raster and web formats, and camera RAW formats (sent as original documents too).
pub const PHOTO_EXTENSIONS: [&str; 57] = [
    ".jpg", ".jpeg", ".jpe", ".jfif", ".jif", ".jfi", ".png", ".webp", ".bmp", ".dib", ".tif", ".tiff", ".heic", ".heif", ".avif", ".gif", ".ico", ".jp2", ".j2k", ".jpf", ".jpx",
    ".jpm", ".mj2", ".jxl", ".raw", ".dng", ".cr2", ".cr3", ".nef", ".nrw", ".arw", ".orf", ".rw2", ".raf", ".pef", ".srw", ".x3f", ".erf", ".3fr", ".ari", ".cap", ".dcs", ".dcr",
    ".drf", ".eip", ".fff", ".gpr", ".iiq", ".k25", ".kdc", ".mdc", ".mef", ".mos", ".mrw", ".rwl", ".rwz", ".bay",
];

fn name_of(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// `Path(p).suffix.lower()`
fn suffix_lower(p: &Path) -> String {
    stem_suffix(&name_of(p)).1.to_lowercase()
}

fn is_photo(p: &Path) -> bool {
    PHOTO_EXTENSIONS.contains(&suffix_lower(p).as_str())
}

/// `_is_hidden_or_app_artifact(path, root)`: a part of the path below `root` (or of the whole path, when it is not below) starts with `.`.
pub fn is_hidden(path: &Path, root: &Path) -> bool {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.components().any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
}

/// `Path.is_file()`: a file, following a link.
fn is_file(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file())
}

/// `folder.iterdir()`, in the order the system lists the folder.
fn iterdir(folder: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(folder)? {
        out.push(entry?.path());
    }
    Ok(out)
}

/// `folder.rglob("*")`: everything below the folder, links to folders not followed, folders that cannot be read left out.
fn rglob(folder: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        let mut subdirs = Vec::new();
        for entry in entries.flatten() {
            let p = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                subdirs.push(p.clone());
            }
            out.push(p);
        }
        stack.extend(subdirs.into_iter().rev());
    }
    out
}

/// Python's order of paths: by their parts (`/a/b` before `/a-c`), letter case ignored on Windows.
fn path_order(p: &Path) -> Vec<String> {
    let text = p.to_string_lossy();
    let text = if cfg!(windows) { text.to_lowercase() } else { text.into_owned() };
    text.split(std::path::MAIN_SEPARATOR).map(str::to_string).collect()
}

/// `find_photos(folder, include_subfolders=)`: the photos of a folder, sorted by path so a resumed upload takes them in the same order.
pub fn find_photos(folder: &Path, include_subfolders: bool) -> std::io::Result<Vec<PathBuf>> {
    let all = if include_subfolders { rglob(folder) } else { iterdir(folder)? };
    let mut photos: Vec<PathBuf> = all.into_iter().filter(|p| is_file(p) && is_photo(p) && !is_hidden(p, folder)).collect();
    photos.sort_by_key(|p| path_order(p));
    Ok(photos)
}

/// The name of the `OSError` Python raises for an error.
pub fn os_error_kind(e: &std::io::Error) -> &'static str {
    use std::io::ErrorKind::*;
    match e.kind() {
        NotFound => "FileNotFoundError",
        PermissionDenied => "PermissionError",
        NotADirectory => "NotADirectoryError",
        _ => "OSError",
    }
}

/// Python's text of an `OSError` for `path`: `FileNotFoundError: [Errno 2] No such file or directory: '…'` (on Windows
/// `[WinError 3] The system cannot find the path specified: '…'`).
fn os_error_text(e: &std::io::Error, path: &Path) -> String {
    let code = e.raw_os_error().unwrap_or(0);
    let message = e.to_string();
    // Rust adds " (os error N)"; Python's Windows text has no full stop at the end
    let message = message.strip_suffix(&format!(" (os error {code})")).unwrap_or(&message);
    let tag = if cfg!(windows) { format!("[WinError {code}] {}", message.trim_end_matches('.')) } else { format!("[Errno {code}] {message}") };
    format!("{}: {tag}: {}", os_error_kind(e), py_repr_str(&path.to_string_lossy()))
}

fn extension_key(p: &Path) -> String {
    let s = suffix_lower(p);
    if s.is_empty() {
        "(no extension)".into()
    } else {
        s
    }
}

/// `scan_photo_folder(folder)`: what a folder holds, directly and with its subfolders, so the page can say what a scan will take.
/// The samples are the first eight in the order the system lists them.
pub fn scan_photo_folder(folder: &Path) -> Value {
    let resolved = realpath(folder).to_string_lossy().into_owned();
    let supported: Vec<&str> = {
        let mut v = PHOTO_EXTENSIONS.to_vec();
        v.sort_unstable();
        v.dedup();
        v
    };
    let direct = match iterdir(folder) {
        Ok(d) => d,
        Err(e) => {
            return json!({
                "folder": resolved, "scan_error": os_error_text(&e, folder), "direct_count": 0, "recursive_count": 0, "nested_count": 0,
                "direct_file_count": 0, "recursive_file_count": 0, "direct_extensions": {}, "recursive_extensions": {},
                "direct_samples": [], "nested_samples": [], "supported_extensions": supported,
            })
        }
    };
    let direct_files: Vec<PathBuf> = direct.into_iter().filter(|p| is_file(p) && !is_hidden(p, folder)).collect();
    let recursive_files: Vec<PathBuf> = rglob(folder).into_iter().filter(|p| is_file(p) && !is_hidden(p, folder)).collect();
    let count = |files: &[PathBuf]| {
        let mut c: BTreeMap<String, i64> = BTreeMap::new();
        for f in files {
            *c.entry(extension_key(f)).or_default() += 1;
        }
        c
    };
    let direct_photos: Vec<&PathBuf> = direct_files.iter().filter(|p| is_photo(p)).collect();
    let recursive_photos: Vec<&PathBuf> = recursive_files.iter().filter(|p| is_photo(p)).collect();
    let direct_set: HashSet<PathBuf> = direct_photos.iter().map(|p| realpath(p)).collect();
    let nested: Vec<&PathBuf> = recursive_photos.iter().copied().filter(|p| !direct_set.contains(&realpath(p))).collect();
    json!({
        "folder": resolved,
        "direct_count": direct_photos.len(),
        "recursive_count": recursive_photos.len(),
        "nested_count": nested.len(),
        "direct_file_count": direct_files.len(),
        "recursive_file_count": recursive_files.len(),
        "direct_extensions": count(&direct_files),
        "recursive_extensions": count(&recursive_files),
        "direct_samples": direct_photos.iter().take(8).map(|p| name_of(p)).collect::<Vec<_>>(),
        "nested_samples": nested.iter().take(8).map(|p| p.strip_prefix(folder).unwrap_or(p).to_string_lossy().into_owned()).collect::<Vec<_>>(),
        "supported_extensions": supported,
    })
}

/// A photo's fingerprint (`_fingerprint_file`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint {
    pub path: String,
    pub size: u64,
    pub mtime_ns: i128,
    pub sha256: String,
}

impl Fingerprint {
    pub fn to_json(&self) -> Value {
        json!({"path": self.path, "size": self.size, "mtime_ns": self.mtime_ns as i64, "sha256": self.sha256})
    }
}

fn mtime_ns(meta: &fs::Metadata) -> i128 {
    match meta.modified() {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i128,
            Err(e) => -(e.duration().as_nanos() as i128),
        },
        Err(_) => 0,
    }
}

/// `_sha256_path(path)`
pub fn sha256_path(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut digest = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    Ok(digest.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// `_fingerprint_file(path)`: the photo's real path, size, modified time and SHA-256, refused when the file is gone, empty, or changed
/// while it was read (Python's `RuntimeError` texts).
pub fn fingerprint_file(path: &Path) -> Result<Fingerprint, String> {
    if !is_file(path) {
        return Err("File is no longer available".into());
    }
    let before = fs::metadata(path).map_err(|e| e.to_string())?;
    if before.len() == 0 {
        return Err("File is empty".into());
    }
    let sha256 = sha256_path(path).map_err(|e| e.to_string())?;
    let after = fs::metadata(path).map_err(|e| e.to_string())?;
    if before.len() != after.len() || mtime_ns(&before) != mtime_ns(&after) {
        return Err("File changed while Archive X was checking it".into());
    }
    Ok(Fingerprint { path: realpath(path).to_string_lossy().into_owned(), size: after.len(), mtime_ns: mtime_ns(&after), sha256 })
}

/// `_photo_key(path, fingerprint)`: `path|size|mtime_ns|sha256`, so a stale file of the same name never matches.
pub fn photo_key(fingerprint: &Fingerprint) -> String {
    format!("{}|{}|{}|{}", fingerprint.path, fingerprint.size, fingerprint.mtime_ns, fingerprint.sha256)
}

/// `_message_document_name(message, document)`: the message's file name, else the first file name among the document's attributes, as a
/// name and not a path (on Windows or Unix).
pub fn document_name(file_name: Option<&str>, attribute_names: &[Option<&str>]) -> String {
    let name = file_name.filter(|n| !n.is_empty()).or_else(|| attribute_names.iter().flatten().copied().find(|n| !n.is_empty()));
    match name {
        Some(n) => n.replace('\\', "/").rsplit('/').next().unwrap_or("").to_string(),
        None => String::new(),
    }
}

/// `_normal_filename(value)`: NFC, white space around taken off.
pub fn normal_filename(value: &str) -> String {
    let nfc: String = value.nfc().collect();
    py_strip(&nfc).to_string()
}

/// `_filename_signature(value)`: the extension (case folded) and the name before it as Telegram may show it (NFKC, case folded, letters
/// and digits only).
pub fn filename_signature(value: &str) -> (String, String) {
    let replaced = value.replace('\\', "/");
    let name = py_strip(replaced.rsplit('/').next().unwrap_or(""));
    let suffix = ax_core::text::casefold(stem_suffix(name).1);
    // Python cuts as many characters as the folded extension has
    let keep = name.chars().count().saturating_sub(if suffix.is_empty() { 0 } else { suffix.chars().count() });
    let stem: String = name.chars().take(keep).collect();
    let normalized = ax_core::text::casefold(&stem.nfkc().collect::<String>());
    let compact: String = normalized.chars().filter(|c| ax_core::text::is_alnum(*c)).collect();
    (suffix, compact)
}

/// `_filename_similarity(left, right)`: how much of the shorter name the two names share from the start (0 when an extension differs or
/// a name is shorter than ten letters and digits). A match of content is still needed to reuse a document.
pub fn filename_similarity(left: &str, right: &str) -> f64 {
    let (left_ext, a) = filename_signature(left);
    let (right_ext, b) = filename_signature(right);
    let (la, lb) = (a.chars().count(), b.chars().count());
    if a.is_empty() || b.is_empty() || left_ext != right_ext || la.min(lb) < 10 {
        return 0.0;
    }
    let common = a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count();
    common as f64 / la.min(lb) as f64
}
