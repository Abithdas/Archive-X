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

// ---------------------------------------------------------------------------------------------------------------------
// What goes into `extras` (`collect_extras`), and the download route.

/// An exception Python raised: its type and message.
pub type Raised = (String, String);

/// The facts `system_text` writes, as the host reads them.
#[derive(Debug, Clone)]
pub struct SystemFacts {
    /// `config.APP_VERSION` (`?` when there is none) and `config.APP_COMMIT` (empty when there is none).
    pub app_version: String,
    pub app_commit: String,
    /// `datetime.now().astimezone().isoformat(timespec="seconds")`.
    pub time: String,
    /// `platform.platform()` and `platform.machine()`.
    pub platform: String,
    pub machine: String,
    /// What follows `python      : `: the runtime's version and its program (`sys.version.split()[0]  sys.executable` in Python).
    pub runtime: String,
    /// `os.cpu_count()`.
    pub cpu_cores: Option<u64>,
    pub data_folder: String,
    pub log_folder: String,
    /// The data folder's disk, `(total, free)` bytes; none when it cannot be read.
    pub disk: Option<(f64, f64)>,
    /// The memory, `(available, total)` bytes; none when it cannot be read.
    pub memory: Option<(f64, f64)>,
    /// ffmpeg's path; none or empty when it was not found.
    pub ffmpeg: Option<String>,
    /// What `ffmpeg -version` wrote to its output, or the name of the exception that stopped it.
    pub ffmpeg_version: Result<String, String>,
}

/// `system_text`: the system's facts, one per line.
pub fn system_text(f: &SystemFacts) -> String {
    let commit = if f.app_commit.is_empty() { String::new() } else { format!(" ({})", f.app_commit) };
    let cores = f.cpu_cores.map_or("None".to_string(), |n| n.to_string());
    let mut lines = vec![
        format!("app version : {}{commit}", f.app_version),
        format!("time        : {}", f.time),
        format!("os          : {}  ({})", f.platform, f.machine),
        format!("python      : {}", f.runtime),
        format!("cpu cores   : {cores}"),
        format!("data folder : {}", f.data_folder),
        format!("log folder  : {}", f.log_folder),
    ];
    if let Some((total, free)) = f.disk {
        lines.push(format!("disk (data) : {:.1} GB free of {:.1} GB", free / 1e9, total / 1e9));
    }
    if let Some((available, total)) = f.memory {
        lines.push(format!("memory      : {:.1} GB free of {:.1} GB", available / 1e9, total / 1e9));
    }
    let ffmpeg = f.ffmpeg.as_deref().filter(|s| !s.is_empty());
    lines.push(format!("ffmpeg      : {}", ffmpeg.unwrap_or("not found")));
    if ffmpeg.is_some() {
        lines.push(match &f.ffmpeg_version {
            Ok(out) if out.is_empty() => "ffmpeg ver  : ?".to_string(),
            Ok(out) => format!("ffmpeg ver  : {}", crate::py::splitlines(out).first().copied().unwrap_or_default()),
            Err(kind) => format!("ffmpeg ver  : could not run ({kind})"),
        });
    }
    lines.join("\n") + "\n"
}

/// What `collect_extras` reads. Each read that fails is a line in `diagnostics/collection-errors.txt` instead of its part.
pub trait ExtrasHost {
    /// The system's facts for `system/system.txt` ([`system_text`]).
    fn system_facts(&mut self) -> Result<SystemFacts, Raised>;
    /// The process's environment, for `system/environment.txt` ([`environment_text`]).
    fn environ(&mut self) -> Vec<(String, String)>;
    /// `swallowed.snapshot(200)`.
    fn ignored_errors(&mut self) -> Result<Value, Raised>;
    /// `datetime.now().astimezone().isoformat(timespec="seconds")`.
    fn now_iso(&mut self) -> String;
    /// `browser_diagnostics_snapshot()`.
    fn browser_snapshot(&mut self) -> Result<Value, Raised>;
    /// `recent_structured_events(limit)`.
    fn recent_structured_events(&mut self, limit: i64) -> Result<Value, Raised>;
    /// `RouteUsage(config.LOG_DIR / "route-usage.json").snapshot()`.
    fn route_usage(&mut self) -> Result<Value, Raised>;
    /// `db_maintenance.health_snapshot(db)`.
    fn database_health(&mut self) -> Result<Value, Raised>;
    /// The canonical report's text, when the bundle holds one (`None`: no report asked for).
    fn report(&mut self) -> Option<Result<String, Raised>>;
    /// The latest `limit` rows of the events table, newest first: `(level, message, created_at)`.
    fn latest_events(&mut self, limit: i64) -> Result<Vec<(Value, Value, Value)>, Raised>;
}

/// `collect_extras`: the diagnostic parts of the bundle by their path inside the zip, in Python's order.
pub fn collect_extras(host: &mut dyn ExtrasHost) -> Vec<(String, Value)> {
    let mut extras: Vec<(String, Value)> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut part = |name: &str, got: Result<Value, Raised>| match got {
        Ok(v) => extras.push((name.to_string(), v)),
        Err((kind, message)) => errors.push(format!("{name}: {kind}: {message}")),
    };
    part("system/system.txt", host.system_facts().map(|f| Value::String(system_text(&f))));
    let environ = host.environ();
    part("system/environment.txt", Ok(Value::String(environment_text(&environ))));
    part("diagnostics/ignored-errors.json", host.ignored_errors());
    let playback = (|| {
        let captured_at = host.now_iso();
        let browser = host.browser_snapshot()?;
        let recent = host.recent_structured_events(300)?;
        Ok(json!({"captured_at": captured_at, "browser": browser, "recent_events": recent}))
    })();
    part("diagnostics/playback-and-events.json", playback);
    part("diagnostics/route-usage.json", host.route_usage());
    part("diagnostics/database.json", host.database_health());
    if let Some(report) = host.report() {
        part("diagnostics/report.txt", report.map(Value::String));
    }
    let events = host.latest_events(5000).map(|rows| {
        let lines: Vec<String> = rows
            .iter()
            .rev()
            .map(|(level, message, created)| format!("[{}] [{}] {}", crate::py::py_str(created), crate::py::py_str(level), crate::py::py_str(message)))
            .collect();
        Value::String(lines.join("\n") + "\n")
    });
    part("activity/events.txt", events);
    if !errors.is_empty() {
        extras.push(("diagnostics/collection-errors.txt".into(), Value::String(errors.join("\n") + "\n")));
    }
    extras
}

/// The message of the report part when the report takes longer than the bundle waits for it (25 s).
pub const REPORT_TIMEOUT: &str = "the diagnostic report took longer than 25 s and was left out";

/// What the `logs.zip` route needs.
pub trait BundleRoutes {
    /// `content_mode.get_mode(db) == "sfw"`.
    fn is_sfw(&mut self) -> bool;
    /// `log_bundle.downloads_dir(config)`: the person's Downloads folder, else the app's exports folder (made when missing).
    fn downloads_dir(&mut self) -> std::io::Result<PathBuf>;
    /// `tempfile.mkdtemp(prefix="archive-x-logs-")`.
    fn temp_dir(&mut self) -> std::io::Result<PathBuf>;
    /// Flushes the event stream, collects the extras ([`collect_extras`]) and writes the bundle into `folder` ([`build_to_file`]),
    /// within 90 s; `Err` is the exception (a `TimeoutError` with no message when it took longer).
    fn build(&mut self, folder: &Path) -> Result<(PathBuf, Value), Raised>;
    /// `shutil.rmtree(folder, ignore_errors=True)`.
    fn remove_dir(&mut self, folder: &Path);
    /// The bundle's size in bytes.
    fn file_size(&mut self, path: &Path) -> std::io::Result<u64>;
}

/// The answer of `GET /api/diagnostics/logs.zip`.
#[derive(Debug, Clone, PartialEq)]
pub enum BundleAnswer {
    /// A JSON answer: the status and the body's value (`{"detail": ...}` for an error).
    Json(u16, Value),
    /// A 500 the framework answers with `Internal Server Error`: what Python raised outside the route's own handling.
    ServerError,
    /// The bundle as a download (`application/zip`, `Cache-Control: no-store`, the file's name as the attachment's); `folder` is
    /// removed once it is sent.
    File { path: PathBuf, filename: String, folder: PathBuf },
}

/// The client addresses that are this PC.
const THIS_PC: [&str; 3] = ["127.0.0.1", "::1", "localhost"];

/// `GET /api/diagnostics/logs.zip?save=N`: the support bundle. Refused in SFW, as the logs are. `save` (not 0), from this PC only,
/// saves it into the Downloads folder and answers with where it went.
pub fn logs_zip(host: &mut dyn BundleRoutes, save: i64, client_host: &str) -> BundleAnswer {
    if host.is_sfw() {
        return BundleAnswer::Json(403, json!({"detail": "Logs can mention adult file and channel names. Switch to NSFW to export them."}));
    }
    let save = save != 0;
    if save && !THIS_PC.contains(&client_host) {
        return BundleAnswer::Json(403, json!({"detail": "Saving to a folder is only available on the PC that runs Archive X"}));
    }
    let Ok(folder) = (if save { host.downloads_dir() } else { host.temp_dir() }) else {
        return BundleAnswer::ServerError;
    };
    let (path, manifest) = match host.build(&folder) {
        Ok(made) => made,
        Err((kind, message)) => {
            if !save {
                host.remove_dir(&folder);
            }
            return BundleAnswer::Json(500, json!({"detail": format!("Could not make the log bundle: {kind}: {message}")}));
        }
    };
    let filename = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if save {
        let Ok(bytes) = host.file_size(&path) else {
            return BundleAnswer::ServerError;
        };
        let count = |key: &str| manifest[key].as_array().map_or(0, Vec::len);
        return BundleAnswer::Json(
            200,
            json!({"ok": true, "name": filename, "path": path.to_string_lossy(), "bytes": bytes, "files": count("files"), "skipped": count("skipped")}),
        );
    }
    BundleAnswer::File { path, filename, folder }
}

/// How long the route waits for the whole bundle, and for the report inside it.
pub const BUNDLE_WAIT_SECONDS: u64 = 90;
pub const REPORT_WAIT_SECONDS: u64 = 25;

/// The report part from what became of `collect_diagnostics(launch_id=None, requested_items=report::REPORT_ITEMS,
/// max_chars=report::REPORT_MAX_CHARS)` within [`REPORT_WAIT_SECONDS`]: `str(out.get("text") or "")`, or the timeout's error
/// (`None`: it took longer).
pub fn bundle_report_text(collected: Option<&Value>) -> Result<String, Raised> {
    match collected {
        None => Err(("TimeoutError".into(), REPORT_TIMEOUT.into())),
        Some(out) => Ok(out.get("text").filter(|t| crate::py::truthy(t)).map(crate::py::py_str).unwrap_or_default()),
    }
}

/// The headers of the bundle's download, as Starlette's `FileResponse` writes them: the media type, the attachment's name (quoted
/// as `filename*=utf-8''...` when it needs quoting) and `Cache-Control: no-store`.
pub fn file_headers(filename: &str) -> Vec<(String, String)> {
    let mut quoted = String::new();
    for b in filename.bytes() {
        if b.is_ascii_alphanumeric() || b"_.-~/".contains(&b) {
            quoted.push(b as char);
        } else {
            quoted.push_str(&format!("%{b:02X}"));
        }
    }
    let disposition = if quoted == filename { format!("attachment; filename=\"{filename}\"") } else { format!("attachment; filename*=utf-8''{quoted}") };
    vec![("content-type".into(), "application/zip".into()), ("content-disposition".into(), disposition), ("cache-control".into(), "no-store".into())]
}
