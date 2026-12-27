//! Uploading a folder of photos (`engines/photo_uploader.py`): which files are photos, what a folder holds, a photo's fingerprint and key,
//! how its name is compared with a document already in the channel, and the upload job itself (`run_photo_upload`): each photo sent as a
//! document, the destination read back (its bytes too, before a source may go), a delivery an earlier run made found and verified again
//! rather than sent twice, and a source deleted only once its copy is verified and cached.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use ax_config::pyfmt::{py_repr_str, py_strip, py_truthy, py_type_name};
use ax_core::split_names::stem_suffix;
use ax_db::rusqlite::{params, Connection};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::local_videos::realpath;
use crate::split::{py_int, py_str};
use crate::transfer_manager::TransferError;
use crate::{TelegramApi, TelegramError};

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

// ==============================================================================
// The upload job (`run`)
// ==============================================================================

/// What the photo upload asks of the app: the job's folder check, its saved state, logs and progress, the managed photo cache, and the
/// source's safe delete. The photos themselves are read straight from the disk; Telegram is the `TelegramApi`.
pub trait PhotoHost: Sync {
    /// `validate_local_upload_folder(db, folder)`: `Err` with the `ValueError`'s text.
    fn validate_folder(&self, folder: &Path) -> Result<(), String>;
    /// `ctx.telegram.client` is there and connected.
    fn connected(&self) -> bool;
    fn load_state(&self, default: &Value) -> Value;
    fn save_state(&self, state: &Map<String, Value>);
    /// `ctx.db.log(message, level, event=..., job_id=..., details=...)`
    fn log(&self, message: &str, level: &str, event: &str, details: Value);
    /// `ctx.report(**fields)`
    fn report(&self, fields: Value);
    /// `job_results.record(db, job_id, status=..., progress=..., summary=...)`
    fn record_result(&self, status: &str, progress: i64, summary: &str);
    /// `ctx.checkpoint()`: `Err` when the job is to stop (`JobCancelled`, ...).
    fn checkpoint(&self) -> Result<(), TransferError>;
    /// `_fingerprint_file(path)`: `Err` with its `RuntimeError`'s text.
    fn fingerprint(&self, path: &Path) -> Result<Fingerprint, String> {
        fingerprint_file(path)
    }
    /// `photo_cache.cache_local_source_file(photo, channel, message_id, expected_sha256=..., filename=...)`: the cached copy's details
    /// (`size`, `width`, `height`, `local_path`, `sha256`, `cached_at`).
    fn cache_source(&self, photo: &Path, channel: &str, message_id: i64, expected_sha256: &str, filename: &str) -> Result<Value, TransferError>;
    /// `uploader._delete_verified_source_file(photo, db.log)`: whether the helper says it deleted the file.
    fn delete_source(&self, photo: &Path) -> impl std::future::Future<Output = bool> + Send;
    /// `config.now_iso()`
    fn now_iso(&self) -> String;
    /// `time.time()`
    fn time(&self) -> f64;
}

/// `DestinationMessageMissing`: the destination message is definitely not there, so sending again cannot make a duplicate.
const MISSING: &str = "DestinationMessageMissing";

fn runtime(text: impl Into<String>) -> TransferError {
    TransferError::new("RuntimeError", text)
}

/// `int(value or 0)`, a value that does not convert read as 0 (`except (TypeError, ValueError)`).
fn int_lenient(v: Option<&Value>) -> i64 {
    match v {
        Some(v @ (Value::Bool(_) | Value::Number(_) | Value::String(_))) if py_truthy(v) => py_int(v).unwrap_or(0),
        _ => 0,
    }
}

/// `int(value or 0)`, Python's error when it does not convert.
fn int_strict(v: Option<&Value>) -> Result<i64, TransferError> {
    match v {
        Some(v) if py_truthy(v) => match v {
            Value::Array(_) | Value::Object(_) => {
                Err(TransferError::new("TypeError", format!("int() argument must be a string, a bytes-like object or a real number, not '{}'", py_type_name(v))))
            }
            _ => py_int(v).ok_or_else(|| TransferError::new("ValueError", format!("invalid literal for int() with base 10: {}", py_repr_str(&py_str(v))))),
        },
        _ => Ok(0),
    }
}

/// `str(value or "")`
fn text_of(v: Option<&Value>) -> String {
    v.filter(|v| py_truthy(v)).map(py_str).unwrap_or_default()
}

/// `str(value)[:n]`, by characters.
fn chars(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// `_message_document_name(message, document)` of a document Telegram answered.
fn telegram_name(doc: &crate::Document) -> String {
    document_name(Some(&doc.name), &[])
}

/// `mimetypes.guess_type(name)[0]`, an image type or `image/jpeg`.
pub fn photo_mime(name: &str) -> &'static str {
    let ext = stem_suffix(name).1.to_lowercase();
    match ext.as_str() {
        ".jpg" | ".jpeg" | ".jpe" => "image/jpeg",
        ".png" => "image/png",
        ".gif" => "image/gif",
        ".bmp" => "image/bmp",
        ".tif" | ".tiff" => "image/tiff",
        ".ico" => "image/vnd.microsoft.icon",
        ".webp" => "image/webp",
        ".avif" => "image/avif",
        ".heic" => "image/heic",
        ".heif" => "image/heif",
        _ => "image/jpeg",
    }
}

/// The bytes of a document as `client.download_media` writes them: their length and SHA-256, read a whole MiB a request.
async fn download_digest<T: TelegramApi>(api: &T, doc: &crate::Document) -> Result<(i64, String), TransferError> {
    let location = doc.location();
    let mut digest = Sha256::new();
    let (mut offset, mut read) = (0i64, 0i64);
    while offset < doc.size {
        let chunk = api.get_file(&location, offset, crate::ONE_MIB).await?;
        read += chunk.len() as i64;
        digest.update(&chunk);
        offset += crate::ONE_MIB;
    }
    Ok((read, digest.finalize().iter().map(|b| format!("{b:02x}")).collect()))
}

/// `_verify_destination_document(client, destination, details, verify_content=...)`: the message read again must be the same document
/// of the source's size (and, with `verify_content`, of its SHA-256, downloaded); its name may differ, as Telegram rewrites names.
pub async fn verify_destination_document<T: TelegramApi>(api: &T, peer: i64, details: &Map<String, Value>, verify_content: bool) -> Result<crate::Message, TransferError> {
    let message_id = int_lenient(details.get("message_id"));
    if message_id <= 0 {
        return Err(runtime("Telegram did not return a usable destination message ID"));
    }
    let checked = api.messages(peer, &[message_id]).await?.into_iter().next().flatten();
    let Some(checked) = checked else { return Err(TransferError::new(MISSING, format!("Destination message {message_id} was not found"))) };
    if checked.id != message_id {
        return Err(runtime("Telegram returned a different destination message during verification"));
    }
    let Some(document) = checked.document.as_ref() else {
        return Err(runtime("Destination message exists but is not a Telegram document; source retained"));
    };
    let expected_size = int_lenient(details.get("size"));
    let actual_size = document.size;
    if expected_size <= 0 || actual_size != expected_size {
        return Err(runtime(format!("Destination document size did not match the source ({actual_size} vs {expected_size} bytes); source retained")));
    }
    let expected_document_id = py_strip(&text_of(details.get("document_id"))).to_string();
    let actual_document_id = if document.id != 0 { document.id.to_string() } else { String::new() };
    if !expected_document_id.is_empty() && !actual_document_id.is_empty() && actual_document_id != expected_document_id {
        return Err(runtime("Destination document identity changed during verification; source retained"));
    }
    if verify_content {
        let expected_digest = py_strip(&text_of(details.get("sha256"))).to_lowercase();
        if expected_digest.chars().count() != 64 {
            return Err(runtime("Source content fingerprint is unavailable; automatic cleanup was refused"));
        }
        let (read, digest) = download_digest(api, document).await?;
        if read != expected_size {
            return Err(runtime("Downloaded destination bytes did not match the source size; source retained"));
        }
        if digest != expected_digest {
            return Err(runtime("Destination document content did not match the source SHA-256; source retained"));
        }
    }
    Ok(checked)
}

/// `_collect_recent_destination_documents(...)`: the recent documents of the destination whose size and extension a source has, read once
/// so a run can reuse what an earlier one delivered. A failure while reading is logged and ends the scan with what it found; only
/// `JobCancelled` stops the job.
pub async fn collect_recent_destination_documents<T: TelegramApi, H: PhotoHost>(api: &T, host: &H, peer: i64, photos: &[PathBuf]) -> Result<Vec<crate::Message>, TransferError> {
    let mut sizes = HashSet::new();
    let mut extensions = HashSet::new();
    for photo in photos {
        if let Ok(meta) = fs::metadata(photo) {
            sizes.insert(meta.len() as i64);
            extensions.insert(ax_core::text::casefold(stem_suffix(&name_of(photo)).1));
        }
    }
    if sizes.is_empty() {
        return Ok(Vec::new());
    }
    let history_limit = 2000.min(300.max(photos.len() * 4));
    let mut candidates = Vec::new();
    let mut scanned = 0usize;
    let scan = async {
        let (mut left, mut cursor) = (history_limit, 0i64);
        while left > 0 {
            let page = api.history(peer, cursor, left.min(crate::HISTORY_PAGE)).await?;
            for message in &page {
                scanned += 1;
                if scanned.is_multiple_of(50) {
                    host.checkpoint()?;
                }
                let Some(document) = message.document.as_ref() else { continue };
                if !sizes.contains(&document.size) {
                    continue;
                }
                let name = telegram_name(document);
                if name.is_empty() || !extensions.contains(&ax_core::text::casefold(stem_suffix(&name).1)) {
                    continue;
                }
                candidates.push(message.clone());
            }
            if page.len() < crate::HISTORY_PAGE {
                break;
            }
            cursor = page.last().map(|m| m.id).unwrap_or(0);
            left -= page.len();
        }
        Ok::<(), TransferError>(())
    };
    if let Err(e) = scan.await {
        if e.class == "JobCancelled" {
            return Err(e);
        }
        host.log(
            &format!("Could not complete Telegram duplicate-preflight history scan after {scanned} message(s): {}; continuing without history reuse", e.named()),
            "WARN",
            "photo_upload.duplicate_preflight_failed",
            json!({"history_scanned": scanned, "candidate_count": candidates.len()}),
        );
        return Ok(candidates);
    }
    host.log(
        &format!(
            "Duplicate preflight inspected {scanned} recent Telegram message(s) and found {} document candidate(s) matching source file sizes and extensions",
            candidates.len()
        ),
        "INFO",
        "photo_upload.duplicate_preflight_completed",
        json!({"history_scanned": scanned, "candidate_count": candidates.len(), "source_file_count": photos.len(), "history_limit": history_limit}),
    );
    Ok(candidates)
}

/// `INSERT INTO photo_library_items ... ON CONFLICT DO UPDATE`: the verified destination message is the Photos library's item, mapped to
/// the managed cached copy when there is one.
pub const LIBRARY_UPSERT: &str = "INSERT INTO photo_library_items
       (channel_id,message_id,filename,caption,mime_type,size,width,height,message_date,source_kind,
        content_hash,local_path,local_sha256,cached_at,created_at,updated_at)
       VALUES(?,?,?,?,?,?,?,?,?, 'local_upload',?,?,?,?,?,?)
       ON CONFLICT(channel_id,message_id) DO UPDATE SET
         filename=excluded.filename,caption=excluded.caption,mime_type=excluded.mime_type,
         size=CASE WHEN excluded.size>0 THEN excluded.size ELSE photo_library_items.size END,
         width=CASE WHEN excluded.width>0 THEN excluded.width ELSE photo_library_items.width END,
         height=CASE WHEN excluded.height>0 THEN excluded.height ELSE photo_library_items.height END,
         source_kind='local_upload',content_hash=excluded.content_hash,
         local_path=CASE WHEN excluded.local_path<>'' THEN excluded.local_path ELSE photo_library_items.local_path END,
         local_sha256=CASE WHEN excluded.local_sha256<>'' THEN excluded.local_sha256 ELSE photo_library_items.local_sha256 END,
         cached_at=COALESCE(excluded.cached_at,photo_library_items.cached_at),updated_at=excluded.updated_at";

/// `path.stem`
fn stem_of(p: &Path) -> String {
    stem_suffix(&name_of(p)).0.to_string()
}

fn real(p: &Path) -> String {
    realpath(p).to_string_lossy().into_owned()
}

struct PhotoRun<'a, H> {
    host: &'a H,
    conn: &'a Connection,
    destination_id: String,
    delete_local: bool,
    total: usize,
    state: Map<String, Value>,
    verified: Map<String, Value>,
    pending: Map<String, Value>,
    failures: Map<String, Value>,
    delete_pending: Map<String, Value>,
    failed_this_run: i64,
    deleted_this_run: i64,
    reused_existing: i64,
    successful_keys: HashSet<String>,
}

impl<H: PhotoHost> PhotoRun<'_, H> {
    /// `state.update({...}); ctx.save_state(state)`
    fn save(&mut self) {
        self.state.insert("schema".into(), json!(2));
        self.state.insert("verified".into(), Value::Object(self.verified.clone()));
        self.state.insert("pending".into(), Value::Object(self.pending.clone()));
        self.state.insert("failed".into(), Value::Object(self.failures.clone()));
        self.state.insert("delete_pending".into(), Value::Object(self.delete_pending.clone()));
        self.host.save_state(&self.state);
    }

    fn report_item(&self, index: usize, name: &str, operation: &str) {
        self.host
            .report(json!({"completed": index + 1, "total": self.total, "current_item": name, "operation": format!("{operation} · {}/{}", index + 1, self.total), "force": true}));
    }

    /// `record_failure(photo, key, message, index)`
    fn record_failure(&mut self, photo: &Path, key: Option<&str>, message: &str, index: usize) {
        self.failures.insert(photo.to_string_lossy().into_owned(), json!(chars(message, 700)));
        self.failed_this_run += 1;
        self.save();
        let name = name_of(photo);
        self.host.log(
            &format!("Photo upload/verification failed for {name}: {message}"),
            "WARN",
            "photo_upload.file_failed",
            json!({"filename": name, "destination_channel": self.destination_id, "checkpoint_key": key.unwrap_or("")}),
        );
        self.report_item(index, &name, "Needs attention");
    }

    /// `finish_verified(photo, key, fingerprint, entry, index)`: the verification saved before anything that cannot be undone, the
    /// library item recorded (with its cached copy), and the source deleted when the option asks and the file is still the one sent.
    async fn finish_verified(&mut self, photo: &Path, key: &str, fingerprint: &Fingerprint, entry: Map<String, Value>, index: usize) -> Result<bool, TransferError> {
        let photo_text = photo.to_string_lossy().into_owned();
        let name = name_of(photo);
        self.verified.insert(key.into(), Value::Object(entry.clone()));
        self.pending.shift_remove(key);
        self.failures.shift_remove(&photo_text);
        self.save();
        self.successful_keys.insert(key.into());

        let message_id = int_strict(entry.get("message_id"))?;
        let sha = text_of(entry.get("sha256")).to_string();
        let sha = if sha.is_empty() { fingerprint.sha256.clone() } else { sha };
        let mut cache_error = None;
        if message_id > 0 {
            let mime = photo_mime(&name);
            let cache_info = match self.host.cache_source(photo, &self.destination_id, message_id, &sha, &name) {
                Ok(info) => info.as_object().cloned().unwrap_or_default(),
                Err(e) => {
                    let text = format!("Telegram delivery is verified, but the local photo cache could not be created: {}", e.named());
                    self.host.log(
                        &text,
                        "WARN",
                        "photo_upload.local_cache_failed",
                        json!({"filename": name, "destination_channel": self.destination_id, "destination_message_id": message_id, "source_path": real(photo)}),
                    );
                    cache_error = Some(text);
                    Map::new()
                }
            };
            let now = self.host.now_iso();
            let first_size = [cache_info.get("size"), entry.get("size")].into_iter().flatten().find(|v| py_truthy(v)).map(|v| int_lenient(Some(v)));
            let size = first_size.unwrap_or(fingerprint.size as i64);
            let caption = chars(&stem_of(photo), 1024);
            let cached_at = cache_info.get("cached_at").filter(|v| !v.is_null()).map(py_str);
            self.conn
                .execute(
                    LIBRARY_UPSERT,
                    params![
                        self.destination_id,
                        message_id,
                        name,
                        caption,
                        mime,
                        size,
                        int_lenient(cache_info.get("width")),
                        int_lenient(cache_info.get("height")),
                        self.host.now_iso(),
                        sha,
                        text_of(cache_info.get("local_path")),
                        text_of(cache_info.get("sha256")),
                        cached_at,
                        now,
                        now
                    ],
                )
                .map_err(|e| TransferError::new("OperationalError", e.to_string()))?;
        }

        if let Some(cache_error) = cache_error {
            let reason = format!("{cache_error}; source retained so it can be retried safely");
            self.delete_pending.insert(key.into(), json!(reason));
            self.record_failure(photo, Some(key), &reason, index);
            return Ok(false);
        }
        let destination_message_id = int_strict(entry.get("message_id"))?;
        if !self.delete_local {
            self.delete_pending.shift_remove(key);
            self.failures.shift_remove(&photo_text);
            self.save();
            self.host.log(
                &format!("Local source intentionally retained because delete-after-verification is disabled: {photo_text}"),
                "INFO",
                "photo_upload.source_retained_by_option",
                json!({"source_path": real(photo), "filename": name, "destination_channel": self.destination_id,
                       "destination_message_id": destination_message_id, "source_exists_after_cleanup": photo.exists()}),
            );
            return Ok(false);
        }
        let current = match self.host.fingerprint(photo) {
            Ok(fp) => fp,
            Err(e) => {
                let reason = format!("Destination verified, but the source could not be rechecked and was retained: {e}");
                self.delete_pending.insert(key.into(), json!(reason));
                self.record_failure(photo, Some(key), &reason, index);
                return Ok(false);
            }
        };
        if photo_key(&current) != key || current.sha256 != fingerprint.sha256 {
            let reason = "Destination verified, but the source changed after upload; the local file was retained";
            self.delete_pending.insert(key.into(), json!(reason));
            self.record_failure(photo, Some(key), reason, index);
            return Ok(false);
        }
        let size_bytes = int_strict(entry.get("size"))?;
        self.host.log(
            &format!("Starting local source cleanup after verified Telegram document delivery: {photo_text}"),
            "INFO",
            "photo_upload.source_delete_started",
            json!({"source_path": real(photo), "filename": name, "destination_channel": self.destination_id,
                   "destination_message_id": destination_message_id, "size_bytes": size_bytes}),
        );
        let said = self.host.delete_source(photo).await;
        // the original path checked again: a helper's answer alone never counts as a delete
        let still_exists = photo.exists();
        let deleted = said && !still_exists;
        if deleted {
            self.delete_pending.shift_remove(key);
            self.failures.shift_remove(&photo_text);
            self.deleted_this_run += 1;
            self.host.log(
                &format!("Deleted local photo after verifying its Telegram document delivery: {photo_text}"),
                "SUCCESS",
                "photo_upload.source_deleted",
                json!({"source_path": real(photo), "filename": name, "destination_channel": self.destination_id,
                       "destination_message_id": destination_message_id, "document_id": text_of(entry.get("document_id")),
                       "size_bytes": size_bytes, "source_exists_after_cleanup": false}),
            );
        } else {
            let reason = format!("Telegram document was verified, but Archive X could not delete the local source; it was retained at {photo_text}");
            self.delete_pending.insert(key.into(), json!(reason));
            self.failures.insert(photo_text.clone(), json!(reason));
            self.host.log(
                &format!("Verified photo source could not be deleted; original_exists={}: {photo_text}", if still_exists { "True" } else { "False" }),
                "WARN",
                "photo_upload.source_delete_pending",
                json!({"source_path": real(photo), "filename": name, "destination_channel": self.destination_id,
                       "destination_message_id": destination_message_id, "source_exists_after_cleanup": still_exists, "delete_pending_reason": reason}),
            );
        }
        self.save();
        Ok(deleted)
    }

    /// `find_existing_delivery(photo, fingerprint)`: a document an earlier run sent, found by its size and a name like the source's, and
    /// reused only once its bytes match. A candidate that cannot be checked stops the photo rather than risk a second copy.
    async fn find_existing<T: TelegramApi>(
        &mut self,
        api: &T,
        peer: i64,
        recent: &[crate::Message],
        photo: &Path,
        fp: &Fingerprint,
    ) -> Result<Option<(Map<String, Value>, crate::Message)>, TransferError> {
        let size = fp.size as i64;
        let name = name_of(photo);
        let mut candidates: Vec<(f64, &crate::Message)> = Vec::new();
        for message in recent {
            let Some(document) = message.document.as_ref() else { continue };
            if document.size != size {
                continue;
            }
            let score = filename_similarity(&name, &telegram_name(document));
            if score >= 0.72 {
                candidates.push((score, message));
            }
        }
        // newest first among equal scores, as the history was read
        candidates.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let mut uncertain = Vec::new();
        for (score, message) in candidates {
            if message.id <= 0 {
                continue;
            }
            let document = message.document.as_ref().expect("a candidate is a document");
            let mut entry = Map::new();
            entry.insert("message_id".into(), json!(message.id));
            entry.insert("document_id".into(), json!(if document.id != 0 { document.id.to_string() } else { String::new() }));
            entry.insert("filename".into(), json!(name));
            entry.insert("telegram_filename".into(), json!(telegram_name(document)));
            entry.insert("size".into(), json!(size));
            entry.insert("sha256".into(), json!(fp.sha256));
            entry.insert("mtime_ns".into(), json!(fp.mtime_ns as i64));
            entry.insert("sent_at".into(), json!(self.host.time() as i64));
            entry.insert("recovered_from_history".into(), json!(true));
            let checked = match verify_destination_document(api, peer, &entry, true).await {
                Ok(checked) => checked,
                Err(e) if e.class == MISSING => continue,
                Err(e) => {
                    // another file's bytes: not this photo. A failed read is not an answer.
                    let text = &e.text;
                    if text.contains("content did not match the source SHA-256")
                        || text.contains("downloaded destination bytes did not match the source size")
                        || text.contains("document size did not match the source")
                    {
                        continue;
                    }
                    uncertain.push(format!("message {}: {}", message.id, e.named()));
                    continue;
                }
            };
            let mut recovered = entry.clone();
            let id = if checked.id != 0 { checked.id } else { message.id };
            recovered.insert("message_id".into(), json!(id));
            self.reused_existing += 1;
            let similarity = format!("{score:.3}").parse::<f64>().unwrap_or(score);
            self.host.log(
                &format!("Recovered an already-delivered Telegram document without uploading a duplicate: {name} (message {id}; content SHA-256 verified)"),
                "SUCCESS",
                "photo_upload.existing_delivery_reused",
                json!({"filename": name, "source_path": real(photo), "destination_channel": self.destination_id, "destination_message_id": id,
                       "telegram_filename": recovered.get("telegram_filename").cloned().unwrap_or(json!("")), "filename_similarity": similarity,
                       "content_sha256_verified": true}),
            );
            return Ok(Some((recovered, checked)));
        }
        if !uncertain.is_empty() {
            return Err(runtime(format!(
                "A possible prior Telegram upload has the same size/name pattern, but its content could not be verified. Archive X skipped re-uploading to avoid creating a duplicate. {}",
                uncertain.iter().take(2).cloned().collect::<Vec<_>>().join("; ")
            )));
        }
        Ok(None)
    }

    /// The fresh send of one photo, its destination saved before it is verified so a restart reads it back instead of sending again.
    async fn send<T: TelegramApi>(&mut self, api: &T, peer: i64, photo: &Path, key: &str, fp: &Fingerprint, index: usize) -> Result<(), TransferError> {
        let name = name_of(photo);
        let again = self.host.fingerprint(photo).map_err(runtime)?;
        if photo_key(&again) != key {
            return Err(runtime("Source file changed before upload; source retained"));
        }
        let bytes =
            fs::read(photo).map_err(|e| TransferError::new(os_error_kind(&e), os_error_text(&e, photo).split_once(": ").map(|(_, t)| t.to_string()).unwrap_or_default()))?;
        let sent = api.send_document(peer, &name, &bytes, &chars(&stem_of(photo), 1024)).await?;
        let message_id = sent.id;
        if message_id <= 0 {
            return Err(runtime("Telegram upload returned no destination message ID; source retained"));
        }
        let document_id = sent.document.as_ref().filter(|d| d.id != 0).map(|d| d.id.to_string()).unwrap_or_default();
        let mut entry = Map::new();
        entry.insert("message_id".into(), json!(message_id));
        entry.insert("document_id".into(), json!(document_id));
        entry.insert("filename".into(), json!(name));
        entry.insert("size".into(), json!(fp.size));
        entry.insert("sha256".into(), json!(fp.sha256));
        entry.insert("mtime_ns".into(), json!(fp.mtime_ns as i64));
        entry.insert("sent_at".into(), json!(self.host.time() as i64));
        self.pending.insert(key.into(), Value::Object(entry.clone()));
        self.save();
        self.host.log(
            &format!("Telegram accepted photo as a document; verifying destination: {name}"),
            "INFO",
            "photo_upload.document_sent_pending_verification",
            json!({"filename": name, "destination_channel": self.destination_id, "message_id": message_id, "document_id": document_id, "size_bytes": fp.size}),
        );
        let checked = verify_destination_document(api, peer, &entry, self.delete_local).await?;
        entry.insert("message_id".into(), json!(if checked.id != 0 { checked.id } else { message_id }));
        let shown = checked.document.as_ref().map(telegram_name).unwrap_or_default();
        if !shown.is_empty() && normal_filename(&shown) != normal_filename(&name) {
            self.host.log(
                &format!("Telegram normalized the attachment filename; delivery verification continued using message ID, size, and content integrity checks: {name} -> {shown}"),
                "INFO",
                "photo_upload.telegram_filename_normalized",
                json!({"source_filename": name, "telegram_filename": shown, "destination_channel": self.destination_id,
                       "destination_message_id": message_id, "content_sha256_verified": self.delete_local}),
            );
        }
        self.finish_verified(photo, key, fp, entry, index).await?;
        Ok(())
    }
}

/// `{str(k): str(v)}` of a saved map, or `{}`.
fn text_map(v: Option<&Value>) -> Map<String, Value> {
    match v {
        Some(Value::Object(m)) => m.iter().map(|(k, v)| (k.clone(), json!(py_str(v)))).collect(),
        _ => Map::new(),
    }
}

fn sorted_value(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|k| (k.clone(), sorted_value(&m[k]))).collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted_value).collect()),
        other => other.clone(),
    }
}

/// `Path(text).expanduser()`
fn expand_user(text: &str) -> PathBuf {
    let p = crate::uploader::py_path(text);
    let mut parts = p.components();
    match parts.next() {
        Some(std::path::Component::Normal(first)) if first == "~" => match std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) {
            Some(home) => PathBuf::from(home).join(parts.as_path()),
            None => p.clone(),
        },
        _ => p.clone(),
    }
}

/// `photo_uploader.run(ctx)`: every photo of the folder sent to the destination as a document, and its source deleted only after the
/// delivery is verified (message, document, size and, before a delete, the downloaded bytes' SHA-256) and the photo is in the library.
/// A saved delivery is verified again rather than sent twice, and so is one the destination's recent history shows. The job's result:
/// `uploaded`, `failed`, `deleted`, `delete_pending`, `total`.
///
/// Python reports a photo's upload progress from Telethon's callback; `TelegramApi::send_document` has none, so the reports come per
/// photo until the real client gives one.
pub async fn run_photo_upload<T: TelegramApi, H: PhotoHost>(api: &T, conn: &Connection, host: &H, job: &Value) -> Result<Value, TransferError> {
    let cfg = match job.get("detail") {
        Some(Value::String(s)) if !s.is_empty() => serde_json::from_str(s).unwrap_or(json!({})),
        _ => json!({}),
    };
    let Value::Object(cfg) = cfg else { return Err(TransferError::new("AttributeError", format!("'{}' object has no attribute 'get'", py_type_name(&cfg)))) };
    let folder_value = py_strip(&text_of(cfg.get("folder"))).to_string();
    if folder_value.is_empty() {
        return Err(runtime("Choose a photo source folder before uploading."));
    }
    let folder = expand_user(&folder_value);
    let folder_text = folder.to_string_lossy().into_owned();
    if !folder.is_dir() {
        return Err(runtime(format!("Photo source folder does not exist: {folder_text}")));
    }
    host.validate_folder(&folder).map_err(runtime)?;
    let destination_id = py_strip(
        &[cfg.get("destination_channel"), job.get("destination_channel")]
            .into_iter()
            .flatten()
            .find(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default(),
    )
    .to_string();
    if destination_id.is_empty() {
        return Err(runtime("Choose a destination Telegram channel before uploading photos."));
    }
    if !host.connected() {
        return Err(runtime("Telegram is not connected."));
    }
    let include_subfolders = cfg.get("include_subfolders").is_some_and(py_truthy);
    let delete_local = cfg.get("delete_local_after_delivery").is_none_or(py_truthy);
    let photos = find_photos(&folder, include_subfolders).map_err(|e| TransferError::new(os_error_kind(&e), e.to_string()))?;
    let scan = if photos.is_empty() || !include_subfolders { scan_photo_folder(&folder) } else { json!({}) };
    let nested = int_lenient(scan.get("nested_count"));
    if photos.is_empty() {
        let message = if !include_subfolders && nested > 0 {
            format!(
                "No supported photo files found directly in {folder_text}; the selected folder contains {nested} supported photo(s) in subfolders. Enable Include subfolders to upload them."
            )
        } else {
            format!(
                "No supported photo files found in {folder_text}; inspected {} file(s); extension inventory={}",
                scan.get("recursive_file_count").map(py_str).unwrap_or_else(|| "0".into()),
                ax_core::pyjson::dumps(&sorted_value(scan.get("recursive_extensions").unwrap_or(&json!({}))), false)
            )
        };
        host.log(&message, "WARN", "photo_upload.no_files", json!({"folder": folder_text, "include_subfolders": include_subfolders, "scan": scan}));
        host.report(json!({"completed": 0, "total": 0, "progress": 0, "current_item": "", "operation": "No supported photos found", "force": true}));
        host.record_result("COMPLETED_WITH_ERRORS", 0, &chars(&message, 1000));
        return Ok(json!({"uploaded": 0, "failed": 0, "deleted": 0, "delete_pending": 0, "total": 0}));
    }
    if !include_subfolders && nested > 0 {
        host.log(
            &format!(
                "Photo folder scan: {} supported photo(s) directly in the selected folder; {nested} additional supported photo(s) are in subfolders not included in this job.",
                photos.len()
            ),
            "WARN",
            "photo_upload.subfolders_not_included",
            json!({"folder": folder_text, "direct_count": photos.len(), "nested_count": nested, "nested_samples": scan.get("nested_samples").cloned().unwrap_or(json!([]))}),
        );
    }

    // `client.get_entity(int(destination_id))`: a name instead of an id waits for the real client, which can look one up
    let channel_id = crate::split::py_int(&json!(destination_id))
        .filter(|_| !destination_id.contains('.'))
        .ok_or_else(|| TransferError::new("ValueError", format!("invalid literal for int() with base 10: {}", py_repr_str(&destination_id))))?;
    let channel = api.channel(channel_id).await.map_err(|e| match e {
        TelegramError::NotFound(what) => TransferError::new("ValueError", format!("Could not find the input entity for {what}")),
        other => TransferError::from(other),
    })?;
    let peer = crate::marked(channel.id);

    let default = json!({"schema": 2, "verified": {}, "pending": {}, "failed": {}, "delete_pending": {}});
    let mut state = match host.load_state(&default) {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    let verified = match state.get("verified") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    let pending = match state.get("pending") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    let failures = text_map(state.get("failed"));
    let delete_pending = text_map(state.get("delete_pending"));
    let legacy_uploaded = state.shift_remove("uploaded");
    let mut run = PhotoRun {
        host,
        conn,
        destination_id: destination_id.clone(),
        delete_local,
        total: photos.len(),
        state,
        verified,
        pending,
        failures,
        delete_pending,
        failed_this_run: 0,
        deleted_this_run: 0,
        reused_existing: 0,
        successful_keys: HashSet::new(),
    };
    for (k, v) in [
        ("schema", json!(2)),
        ("verified", Value::Object(run.verified.clone())),
        ("pending", Value::Object(run.pending.clone())),
        ("failed", Value::Object(run.failures.clone())),
        ("delete_pending", Value::Object(run.delete_pending.clone())),
    ] {
        run.state.insert(k.into(), v);
    }
    if legacy_uploaded.as_ref().is_some_and(py_truthy) && run.verified.is_empty() {
        // a key alone, without the destination message, is no proof to delete a source or skip a verification
        host.log(
            "Photo upload has legacy checkpoints without Telegram message IDs; those entries will be re-uploaded and verified safely.",
            "WARN",
            "photo_upload.legacy_checkpoint_untrusted",
            Value::Null,
        );
        host.save_state(&run.state);
    }

    let mut already_verified = 0i64;
    let mut scanned_keys: HashSet<String> = HashSet::new();
    let total = photos.len();
    host.report(json!({"completed": 0, "total": total, "current_item": "", "operation": "Checking photo folder", "force": true}));
    host.log(
        &format!(
            "Photo document upload started: {total} image(s) from {folder_text} to {destination_id}; delete source after verification={}",
            if delete_local { "True" } else { "False" }
        ),
        "INFO",
        "photo_upload.started",
        json!({"photo_count": total, "include_subfolders": include_subfolders, "delete_local_after_delivery": delete_local, "upload_mode": "DOCUMENT"}),
    );
    host.report(
        json!({"completed": 0, "total": total, "progress": 0, "current_item": "", "operation": "Checking recent Telegram history for already-uploaded photos", "force": true}),
    );
    let recent = collect_recent_destination_documents(api, host, peer, &photos).await?;

    for (index, photo) in photos.iter().enumerate() {
        host.checkpoint()?;
        let fp = match host.fingerprint(photo) {
            Ok(fp) => fp,
            Err(e) => {
                run.record_failure(photo, None, &format!("Could not inspect source file safely: {e}"), index);
                continue;
            }
        };
        let key = photo_key(&fp);
        scanned_keys.insert(key.clone());
        let name = name_of(photo);

        if let Some(saved) = run.verified.get(&key).cloned() {
            let saved_map = match &saved {
                Value::Object(m) => Ok(m.clone()),
                v if !py_truthy(v) => Ok(Map::new()),
                other => Err(TransferError::new("AttributeError", format!("'{}' object has no attribute 'get'", py_type_name(other)))),
            };
            let checked = match saved_map {
                Ok(m) => verify_destination_document(api, peer, &m, delete_local).await.map(|c| (c, m)),
                Err(e) => Err(e),
            };
            match checked {
                Err(e) if e.class == MISSING => {
                    // definitely not there: safe to send again, and no source is deleted on this path
                    run.verified.shift_remove(&key);
                    run.save();
                }
                Err(e) => {
                    run.record_failure(photo, Some(&key), &format!("Saved destination verification could not be repeated: {e}"), index);
                    continue;
                }
                Ok((checked, mut entry)) => {
                    let id = if checked.id != 0 { checked.id } else { int_strict(entry.get("message_id"))? };
                    entry.insert("message_id".into(), json!(id));
                    already_verified += 1;
                    run.finish_verified(photo, &key, &fp, entry, index).await?;
                    run.report_item(index, &name, "Verified document");
                    continue;
                }
            }
        }

        if let Some(Value::Object(existing)) = run.pending.get(&key).cloned() {
            if int_strict(existing.get("message_id"))? > 0 {
                match verify_destination_document(api, peer, &existing, delete_local).await {
                    Err(e) if e.class == MISSING => {
                        run.pending.shift_remove(&key);
                        run.save();
                    }
                    Err(e) => {
                        run.record_failure(photo, Some(&key), &format!("Pending Telegram delivery could not be verified; source retained: {e}"), index);
                        continue;
                    }
                    Ok(checked) => {
                        let mut entry = existing.clone();
                        let id = if checked.id != 0 { checked.id } else { int_strict(existing.get("message_id"))? };
                        entry.insert("message_id".into(), json!(id));
                        run.finish_verified(photo, &key, &fp, entry, index).await?;
                        run.report_item(index, &name, "Recovered and verified document");
                        continue;
                    }
                }
            }
        }

        match run.find_existing(api, peer, &recent, photo, &fp).await {
            Err(e) => {
                run.record_failure(
                    photo,
                    Some(&key),
                    &format!("Possible prior Telegram delivery could not be safely verified; skipped re-upload to avoid a duplicate: {}", e.named()),
                    index,
                );
                continue;
            }
            Ok(Some((entry, _checked))) => {
                run.finish_verified(photo, &key, &fp, entry, index).await?;
                run.report_item(index, &name, "Reused existing Telegram document");
                continue;
            }
            Ok(None) => {}
        }

        if let Err(e) = run.send(api, peer, photo, &key, &fp, index).await {
            run.record_failure(photo, Some(&key), &chars(&e.named(), 700), index);
        }
        run.report_item(index, &name, "Processed document");
    }

    let successful = run.successful_keys.len();
    let total_failures = photos.iter().filter(|p| run.failures.contains_key(p.to_string_lossy().as_ref())).count();
    let pending_delete = scanned_keys.iter().filter(|k| run.delete_pending.contains_key(k.as_str())).count();
    let summary = format!(
        "{successful}/{total} photos verified as Telegram documents; {} local source file(s) deleted; {total_failures} issue(s); {pending_delete} source deletion(s) pending; {} prior Telegram document(s) reused without re-upload; delete-after-verification={}",
        run.deleted_this_run,
        run.reused_existing,
        if delete_local { "enabled" } else { "disabled" }
    );
    let troubled = total_failures > 0 || pending_delete > 0;
    host.record_result(if troubled { "COMPLETED_WITH_ERRORS" } else { "COMPLETED" }, 100, &summary);
    host.report(json!({"completed": total, "total": total, "progress": 100, "current_item": "", "operation": summary, "force": true}));
    host.log(
        &format!("Photo document upload finished: {summary}"),
        if troubled { "WARN" } else { "SUCCESS" },
        if troubled { "photo_upload.completed_with_errors" } else { "photo_upload.completed" },
        json!({"uploaded_verified": successful, "failed": total_failures, "deleted_this_run": run.deleted_this_run, "delete_pending": pending_delete,
               "total": total, "already_verified_count": already_verified, "failed_this_run": run.failed_this_run,
               "reused_existing_count": run.reused_existing, "upload_mode": "DOCUMENT", "delete_local_after_delivery": delete_local}),
    );
    Ok(json!({"uploaded": successful, "failed": total_failures, "deleted": run.deleted_this_run, "delete_pending": pending_delete, "total": total}))
}
