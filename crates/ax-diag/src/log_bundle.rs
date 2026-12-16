//! The support bundle: every log and diagnostic the app has, redacted, in one zip whose name carries the date and time
//! (`core/log_bundle.py`). The format is Python's: the same entries in the same order (the extras, then the logs newest first, then
//! `README.txt` and `manifest.json`), the same texts, the same manifest.
//!
//! The host collects the extras (system facts, ignored errors, playback, route use, database health, the report, recent activity)
//! and passes them in by their path inside the zip, as Python's `collect_extras` does.
//!
//! Python's `re` is matched, not the `regex` crate's idea of a space or a letter case (see `ax_core::scene_parser`).

use crate::diagnostics::{compile, redaction_patterns};
use crate::py::dumps_indent;
use ax_core::scene_parser::{ci, words, S};
use fancy_regex::Regex;
use serde_json::{json, Map, Value};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_TOTAL_BYTES: u64 = 80 * 1024 * 1024;
pub const MAX_LOG_FILES: usize = 200;
const LOG_NAME_PARTS: [&str; 5] = [".log", ".txt", ".jsonl", ".out", ".err"];
const REDACTED: &str = "<REDACTED>";

/// `[A-Za-z]` as `re.IGNORECASE` reads it (İ, ı, ſ and the Kelvin sign stand for letters there).
const ALPHA_CI: &str = "A-Za-z\u{130}\u{131}\u{17f}\u{212a}";
/// Python's `$` without MULTILINE: the end, or just before a newline that ends the text.
const END: &str = r"(?=\n?\z)";

/// A local wall-clock time and its offset from UTC, as an aware `datetime` gives them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub offset_seconds: i32,
}

impl LocalTime {
    fn date_time(&self, date_sep: &str, sep: &str, time_sep: &str) -> String {
        format!(
            "{:04}{date_sep}{:02}{date_sep}{:02}{sep}{:02}{time_sep}{:02}{time_sep}{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    /// `isoformat(timespec="seconds")`.
    pub fn isoformat(&self) -> String {
        let off = self.offset_seconds.unsigned_abs();
        let sign = if self.offset_seconds < 0 { '-' } else { '+' };
        let mut out = format!("{}{sign}{:02}:{:02}", self.date_time("-", "T", ":"), off / 3600, off / 60 % 60);
        if !off.is_multiple_of(60) {
            out.push_str(&format!(":{:02}", off % 60));
        }
        out
    }

    fn zip_time(&self) -> Option<zip::DateTime> {
        zip::DateTime::from_date_and_time(u16::try_from(self.year).ok()?, self.month, self.day, self.hour, self.minute, self.second).ok()
    }
}

/// `bundle_name`: `archive-x-logs-2026-11-14_08-12-45.zip` (the PC's local time).
pub fn bundle_name(now: &LocalTime) -> String {
    format!("archive-x-logs-{}.zip", now.date_time("-", "_", "-"))
}

struct Rules {
    evidence: Vec<Regex>,
    extra: Vec<Regex>,
    never: Regex,
    safe_env: Regex,
    secret_env: Regex,
}

fn rules() -> &'static Rules {
    static R: OnceLock<Rules> = OnceLock::new();
    R.get_or_init(|| {
        let not_space = r"[^\s\x1c-\x1f]";
        // `ai_evidence.redact_text`: the diagnostics rules, then three of its own
        let mut evidence = redaction_patterns();
        evidence.push(format!("(?i)({}{S}+)[{ALPHA_CI}0-9._~+/=-]{{16,}}", ci("bearer")));
        evidence.push(format!(r"(?i)({}{S}*[=:]{S}*)[^\n]+", ci("cookie")));
        evidence.push(format!(r"(?i)({}{S}*[=:]{S}*)[^,\s\x1c-\x1f]+", ci("authorization")));
        let extra = [
            format!(r#"(?i)([?&](?:{})=)[^&\s\x1c-\x1f"'<>]+"#, words(&["t", "token", "key", "sig", "signature", "secret", "hash", "auth"])),
            format!(r"(?i)({}{S}*:{S}*)[^\n]+", ci("set-cookie")),
            format!(r"(?i)({}(?:{}){S}*[:=]{S}*)[^\s\x1c-\x1f,]+", ci("x-archive-x-"), words(&["proxy-key", "launch-secret"])),
            format!(r"(?i)({}(?:{}){S}*={S}*){not_space}+", ci("ARCHIVE_X_"), words(&["PROXY_KEY", "LAUNCH_SECRET"])),
            format!(
                r#"(?i)("(?:{})"{S}*:{S}*")[^"]*(")"#,
                words(&["api_hash", "api_id_hash", "session_string", "string_session", "password", "secret", "token", "auth_key"])
            ),
        ];
        let never = format!(
            r"(?i)({}|\.{pem}{END}|\.{key}{END}|\.{pfx}{END}|\.{p12}{END}|\.{db}(-{wal}|-{shm})?{END}|\.{sqlite}3?{END}|\.{lock}{END})",
            words(&["session", "secret", "credential", "password", "cookie", "private"]),
            pem = ci("pem"),
            key = ci("key"),
            pfx = ci("pfx"),
            p12 = ci("p12"),
            db = ci("db"),
            wal = ci("wal"),
            shm = ci("shm"),
            sqlite = ci("sqlite"),
            lock = ci("lock"),
        );
        let safe_env = format!(
            "(?i)^({}|{}|{}|{}|{}{END}|{}{END})",
            ci("ARCHIVE_X_"),
            ci("TELEGRAM_ARCHIVE_"),
            ci("PROCESSOR_"),
            ci("NUMBER_OF_PROCESSORS"),
            ci("OS"),
            ci("COMPUTERNAME")
        );
        Rules {
            evidence: evidence.iter().map(|p| compile(p)).collect(),
            extra: extra.iter().map(|p| compile(p)).collect(),
            never: compile(&never),
            safe_env: compile(&safe_env),
            secret_env: compile(&format!("(?i)({})", words(&["KEY", "SECRET", "TOKEN", "PASSWORD", "HASH", "COOKIE", "SESSION"]))),
        }
    })
}

fn search(re: &Regex, text: &str) -> bool {
    re.is_match(text).unwrap_or(false)
}

/// `redact`: the assistant's evidence redaction (keys, passwords, tokens, phone numbers, cookies), then the signed stream addresses,
/// `Set-Cookie`, the launcher's secrets and secret-named JSON strings.
pub fn redact(text: &str) -> String {
    let r = rules();
    let mut out = text.to_string();
    for re in &r.evidence {
        out = re.replace_all(&out, format!("${{1}}{REDACTED}").as_str()).into_owned();
    }
    for (i, re) in r.extra.iter().enumerate() {
        let with = if i == r.extra.len() - 1 { format!("${{1}}{REDACTED}${{2}}") } else { format!("${{1}}{REDACTED}") };
        out = re.replace_all(&out, with.as_str()).into_owned();
    }
    out
}

/// A file left out of the bundle, and why.
fn skipped(name: impl Into<String>, reason: impl Into<String>) -> Value {
    json!({"name": name.into(), "reason": reason.into()})
}

fn modified(p: &Path) -> f64 {
    match std::fs::metadata(p).and_then(|m| m.modified()) {
        Ok(t) => match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_secs_f64(),
            Err(e) => -e.duration().as_secs_f64(),
        },
        Err(_) => 0.0,
    }
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/")
}

/// `os.walk(root)` to three folders down: each folder's files, in the file system's order, then its folders (not through links).
fn walk(dir: &Path, depth: usize, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        // `entry.is_dir()` follows a link; a broken one, or one that cannot be read, is a file
        if std::fs::metadata(&path).map(|m| m.is_dir()).unwrap_or(false) {
            dirs.push(path);
        } else {
            files.push(path);
        }
    }
    if depth >= 3 {
        return;
    }
    for d in dirs {
        if !std::fs::symlink_metadata(&d).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
            walk(&d, depth + 1, files);
        }
    }
}

/// `list_logs`: the log files under `log_dir`, newest first, at most `limit`, and the files left out with the reason.
pub fn list_logs(log_dir: &Path, limit: usize) -> (Vec<PathBuf>, Vec<Value>) {
    let mut found = Vec::new();
    let mut left_out = Vec::new();
    if !log_dir.is_dir() {
        return (found, left_out);
    }
    let mut all = Vec::new();
    walk(log_dir, 0, &mut all);
    let r = rules();
    for path in all {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let rel = relative(log_dir, &path);
        if search(&r.never, &name) || search(&r.never, &rel) {
            left_out.push(skipped(rel, "may hold credentials"));
        } else if !LOG_NAME_PARTS.iter().any(|part| name.to_lowercase().contains(part)) {
            left_out.push(skipped(rel, "not a text log"));
        } else {
            found.push(path);
        }
    }
    // `sort(reverse=True)` keeps files of the same time in the order found, as this does
    let mut timed: Vec<(f64, PathBuf)> = found.into_iter().map(|p| (modified(&p), p)).collect();
    timed.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut found: Vec<PathBuf> = timed.into_iter().map(|(_, p)| p).collect();
    for extra in found.iter().skip(limit) {
        left_out.push(skipped(relative(log_dir, extra), format!("more than {limit} log files (older ones left out)")));
    }
    found.truncate(limit);
    (found, left_out)
}

/// `read_tail`: the last `max_bytes` of a text file as text (from the next line start when cut), its size, and whether it was cut.
pub fn read_tail(path: &Path, max_bytes: u64) -> std::io::Result<(String, u64, bool)> {
    let size = std::fs::metadata(path)?.len();
    let mut f = std::fs::File::open(path)?;
    let cut = size > max_bytes;
    if cut {
        f.seek(SeekFrom::Start(size - max_bytes))?;
    }
    let mut data = Vec::new();
    f.read_to_end(&mut data)?;
    if cut {
        if let Some(at) = data.iter().position(|&b| b == b'\n') {
            data.drain(..=at);
        }
    }
    Ok((String::from_utf8_lossy(&data).into_owned(), size, cut))
}

/// `_text`: a text part as it is, anything else as `json.dumps(value, indent=2, ensure_ascii=False)`.
pub fn text_of(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => dumps_indent(other, 2, false),
    }
}

/// `f"{n:,}"`.
fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// The name of the `OSError` subclass Python raises for an error.
fn exception_name(e: &std::io::Error) -> &'static str {
    use std::io::ErrorKind::*;
    match e.kind() {
        NotFound => "FileNotFoundError",
        PermissionDenied => "PermissionError",
        IsADirectory => "IsADirectoryError",
        NotADirectory => "NotADirectoryError",
        TimedOut => "TimeoutError",
        _ => "OSError",
    }
}

const README: &str = "Archive X logs and diagnostics
==============================

Made on {created}  (Archive X {version})

Send this file when you report a problem. It stays on your PC until you send it; Archive X does not upload it.

What is inside
  logs/          the application's log files (up to the last {file_mb} MB of each)
  activity/      the \"Recent activity\" list
  diagnostics/   the diagnostic report, playback snapshot, database sizes and the errors the app ignored
  system/        versions, operating system, tools and free disk space
  manifest.json  every file with its size, whether it was cut, and everything left out

What was blanked or left out
  Passwords, API keys, tokens, cookies, phone numbers and the signed parts of stream addresses are replaced by <REDACTED>.
  Telegram sessions, certificates, keys, databases and cookie files are never included.
  File and folder names, channel names and video titles are NOT removed: they are often what shows the problem.
";

/// How a bundle is made.
#[derive(Debug, Clone)]
pub struct BundleOptions<'a> {
    /// When the bundle is made: its name, the README, the manifest and the entries' dates.
    pub now: LocalTime,
    /// The clock when the README and the manifest are written (`time.localtime()`, which Python's `writestr` stamps them with).
    pub written_at: LocalTime,
    pub app_version: &'a str,
    pub max_file_bytes: u64,
    pub max_total_bytes: u64,
}

/// `build_bundle`: writes the zip to `dest` and returns the manifest that is also inside it. `extras` are the parts by their path
/// inside the zip, in order (`collect_extras`).
pub fn build_bundle<W: Write + Seek>(dest: W, log_dir: &Path, extras: &[(String, Value)], o: &BundleOptions) -> std::io::Result<Value> {
    let mut z = zip::ZipWriter::new(dest);
    let mut opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated).compression_level(Some(6));
    if let Some(t) = o.now.zip_time() {
        opts = opts.last_modified_time(t);
    }
    let mut files = Vec::new();
    let mut left_out = Vec::new();
    let mut total: u64 = 0;
    let mut add = |z: &mut zip::ZipWriter<W>, name: &str, text: &str, original: Option<u64>, cut: bool, left_out: &mut Vec<Value>| -> std::io::Result<()> {
        let data = redact(text).into_bytes();
        let n = data.len() as u64;
        if total + n > o.max_total_bytes {
            left_out.push(skipped(name, "bundle size limit reached"));
            return Ok(());
        }
        z.start_file(name, opts).map_err(std::io::Error::other)?;
        z.write_all(&data)?;
        total += n;
        files.push(json!({"name": name, "bytes": n, "original_bytes": original.unwrap_or(n), "cut": cut}));
        Ok(())
    };
    for (name, value) in extras {
        if let Err(e) = add(&mut z, name, &text_of(value), None, false, &mut left_out) {
            left_out.push(skipped(name.as_str(), format!("{}: {e}", exception_name(&e))));
        }
    }
    let (logs, skipped_logs) = list_logs(log_dir, MAX_LOG_FILES);
    left_out.extend(skipped_logs);
    for path in logs {
        let rel = format!("logs/{}", relative(log_dir, &path));
        let (mut text, size, cut) = match read_tail(&path, o.max_file_bytes) {
            Ok(t) => t,
            Err(e) => {
                left_out.push(skipped(rel, format!("unreadable: {}", exception_name(&e))));
                continue;
            }
        };
        if cut {
            text = format!("[... earlier {} bytes of this log are left out ...]\n{text}", thousands(size - o.max_file_bytes));
        }
        add(&mut z, &rel, &text, Some(size), cut, &mut left_out)?;
    }
    let mut manifest = Map::new();
    manifest.insert("created".into(), o.now.isoformat().into());
    manifest.insert("app_version".into(), o.app_version.into());
    manifest.insert("redacted".into(), true.into());
    manifest.insert("files".into(), Value::Array(files));
    manifest.insert("skipped".into(), Value::Array(left_out));
    manifest.insert("total_bytes".into(), total.into());
    let manifest = Value::Object(manifest);
    let readme = README
        .replace("{created}", &o.now.date_time("-", " ", ":"))
        .replace("{version}", if o.app_version.is_empty() { "?" } else { o.app_version })
        .replace("{file_mb}", &(o.max_file_bytes / (1024 * 1024)).to_string());
    let mut plain = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .compression_level(Some(6))
        .unix_permissions(0o600);
    if let Some(t) = o.written_at.zip_time() {
        plain = plain.last_modified_time(t);
    }
    z.start_file("README.txt", plain).map_err(std::io::Error::other)?;
    z.write_all(readme.as_bytes())?;
    z.start_file("manifest.json", plain).map_err(std::io::Error::other)?;
    z.write_all(dumps_indent(&manifest, 2, false).as_bytes())?;
    z.finish().map_err(std::io::Error::other)?;
    Ok(manifest)
}

/// `environment_text`: the settings of this run (`ARCHIVE_X_*`, `TELEGRAM_ARCHIVE_*`, a few system ones), sorted by name, with values
/// whose name looks like a secret's blanked.
pub fn environment_text(environ: &[(String, String)]) -> String {
    let r = rules();
    let mut sorted: Vec<&(String, String)> = environ.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::new();
    for (key, value) in sorted {
        if search(&r.safe_env, key) {
            let shown = if search(&r.secret_env, key) { REDACTED } else { value };
            out.push_str(&format!("{key}={shown}\n"));
        }
    }
    if out.is_empty() {
        out.push('\n');
    }
    out
}

/// `unique_path`: `folder/name`, or `name-2`, `name-3`, … when it is taken.
pub fn unique_path(folder: &Path, name: &str) -> PathBuf {
    let p = Path::new(name);
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let suffix = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let mut path = folder.join(name);
    let mut n = 2;
    while path.exists() {
        path = folder.join(format!("{stem}-{n}{suffix}"));
        n += 1;
    }
    path
}

/// `build_to_file`: writes the bundle into `folder` under a name with the date and time (through a `.zip.part` file, so a half-made
/// bundle never has the real name); returns its path and manifest.
pub fn build_to_file(folder: &Path, log_dir: &Path, extras: &[(String, Value)], o: &BundleOptions) -> std::io::Result<(PathBuf, Value)> {
    let path = unique_path(folder, &bundle_name(&o.now));
    let tmp = path.with_extension("zip.part");
    let result = (|| {
        let manifest = build_bundle(std::fs::File::create(&tmp)?, log_dir, extras, o)?;
        std::fs::rename(&tmp, &path)?;
        Ok(manifest)
    })();
    if tmp.exists() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map(|m| (path, m))
}
