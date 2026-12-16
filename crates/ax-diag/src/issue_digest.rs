//! A short, ranked list of what is going wrong, made from the log, the failed jobs and the errors the code ignores, by plain rules (no
//! model): `core/issue_digest.py`.
//!
//! The caller reads what Python's `build` reads (the newest log events, the failed jobs with the other mode's marked, the ignored-error
//! snapshot) and passes it in, with the clock and the mode. In SFW no text from the log, a job or an ignored error is shown, and the
//! other mode's failed jobs are only counted.
//!
//! Python's `re` is matched, not the `regex` crate's idea of a word, a space or a letter case (see `ax_core::scene_parser`). A time
//! Python's `datetime.fromisoformat` reads in a way this port does not copy gives [`Unsure`]: the caller then asks Python.

use crate::py::{head, py_str, truthy};
use ax_ai::safety::redact_text;
use ax_core::scene_parser::{boundary, ci, py_strip, S, W};
use fancy_regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::OnceLock;

/// The digest cannot be made here the way Python makes it (an input this port does not read the same way): ask Python.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unsure;

pub type R<T> = Result<T, Unsure>;

/// A known problem: the pattern is Python's, as written in `SIGNATURES`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Signature {
    pub id: &'static str,
    pub area: &'static str,
    pub severity: &'static str,
    pub pattern: &'static str,
    pub title: &'static str,
    pub cause: &'static str,
    pub check: &'static str,
}

#[rustfmt::skip]
pub const SIGNATURES: &[Signature] = &[
    Signature { id: "telegram-flood", area: "Telegram", severity: "medium", pattern: r"floodwait|flood wait|a wait of \d+ seconds", title: "Telegram asked the app to slow down", cause: "Too many requests in a short time; Telegram makes the app wait.", check: "Transfers: lanes show the wait. It ends by itself; fewer parallel transfers help." },
    Signature { id: "telegram-session", area: "Telegram", severity: "high", pattern: r"auth(?:orization)? key|session (?:revoked|expired)|sessionpassword|unauthorized|authkeyunregistered|not logged in", title: "Telegram sign-in was lost", cause: "The saved session was revoked or expired (logged out from another device, or the account asked for a password).", check: "Settings, Telegram: sign in again." },
    Signature { id: "telegram-connect", area: "Telegram", severity: "medium", pattern: r"connection (?:lost|reset|refused|timed out)|connecterror|timeout(?:error)? .*telegram|telegram.*timed out|network is unreachable", title: "Telegram could not be reached", cause: "No internet, a VPN or firewall in the way, or Telegram is slow.", check: "Check the internet; Settings, Telegram, connection." },
    Signature { id: "disk-full", area: "System", severity: "high", pattern: r"no space left|disk full|errno 28|not enough space", title: "The disk is full", cause: "The data or cache folder has no free space.", check: "Settings, Storage & Backup: clear the cache; free space on the drive." },
    Signature { id: "db-locked", area: "Database", severity: "high", pattern: r"database is locked|sqlite3?\.operationalerror.*busy|database table is locked", title: "The database was busy", cause: "Two things wrote at once, or a backup or an antivirus scan holds the file.", check: "Close other copies of Archive X; exclude the data folder from antivirus scans." },
    Signature { id: "permission", area: "System", severity: "medium", pattern: r"permission denied|winerror 5\b|access is denied|errno 13", title: "A file could not be opened (permission)", cause: "Another program holds the file, or the folder is protected.", check: "Check the file named in the evidence; close the program using it." },
    Signature { id: "ffmpeg", area: "Media tools", severity: "high", pattern: r"ffmpeg(?:\.exe)? (?:not found|is missing)|ffprobe (?:not found|is missing)|no such file.*ffmpeg|ffmpeg.*(?:not found|failed|exited with)", title: "ffmpeg did not run", cause: "ffmpeg is missing from the install, was blocked, or the file is damaged.", check: "Settings, Overview, Dependencies: is ffmpeg found?" },
    Signature { id: "captions-gpu", area: "Live captions", severity: "medium", pattern: r"cublas|cudnn|cudart|nvrtc|cuda.*(?:not|fail|error)", title: "The graphics card could not be used for captions", cause: "The NVIDIA libraries are missing or too old. Captions then run on the processor (slower).", check: "Nothing to do: it falls back by itself. Settings, Experience shows the speed." },
    Signature { id: "captions-failed", area: "Live captions", severity: "medium", pattern: r"live captions failed|caption engine failed|speech model", title: "Live captions failed", cause: "The speech model did not download or load, or ffmpeg could not read the audio.", check: "Settings, Experience, Live caption model; the line under the player says why." },
    Signature { id: "provider-key", area: "Metadata", severity: "medium", pattern: r"invalid api key|api key.*(?:refused|invalid|not accepted)|http (?:401|403)|does not recognise this key|unauthorized.*(?:tmdb|omdb|opensubtitles|stashdb|theporndb)", title: "A metadata provider refused the key", cause: "The key is wrong, not activated (OMDb emails a link) or was revoked.", check: "Settings, Metadata: Test the key." },
    Signature { id: "provider-rate", area: "Metadata", severity: "low", pattern: r"http 429|rate limit|too many requests", title: "A metadata provider is limiting requests", cause: "More requests than the free plan allows.", check: "It retries later; scan fewer videos at once." },
    Signature { id: "provider-down", area: "Metadata", severity: "low", pattern: r"(?:tmdb|omdb|tvmaze|stashdb|theporndb|opensubtitles).*(?:timed out|unreachable|http 5\d\d|connection)", title: "A metadata provider did not answer", cause: "The service is slow or down, or there is no internet.", check: "Try later; Settings, Metadata, Test." },
    Signature { id: "local-scan", area: "Local folders", severity: "medium", pattern: r"local folder (?:scan|re-check) failed|folder identification failed|movie and show identification failed", title: "A local folder scan or naming run failed", cause: "The folder was unplugged or renamed, or a file could not be read.", check: "Settings, Local files: is the folder there? The lane in Transfers shows the last step." },
    Signature { id: "update", area: "App update", severity: "low", pattern: r"updates: (?:check failed|install failed|unavailable)", title: "The app update did not work", cause: "No internet, or the release is not reachable.", check: "Settings, Overview, App update." },
    Signature { id: "port", area: "System", severity: "high", pattern: r"address already in use|only one usage of each socket|port \d+ .*in use", title: "A network port is already in use", cause: "Another copy of Archive X (or another program) holds it.", check: "Close the other copy and start again." },
    Signature { id: "memory", area: "System", severity: "high", pattern: r"memoryerror|out of memory|cannot allocate memory", title: "The app ran out of memory", cause: "A very large file or too many tasks at once.", check: "Close other programs; lower the parallel work in Settings." },
];

const SFW_CHECK: &str = "The log lines can name adult files and channels, so they are shown in NSFW mode only: switch to NSFW to read them.";
const LOG_CHECK: &str = "Read the two lines in the evidence; they are the real log lines.";
const IGNORED_CAUSE: &str = "The code catches this error and carries on, so nothing shows on screen; it keeps happening.";

/// A signature pattern as Python's `re.compile(pattern, re.I)` reads it: `\b` and `\s` on Python's word and space characters, and every
/// `i`, `s` and `k` also taking the letters `re.I` lets stand for them (see [`ci`]). The patterns use no character classes of their own.
fn python_pattern(pattern: &str) -> String {
    let mut out = String::from("(?i)");
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('b') => out.push_str(&boundary()),
                Some('s') => out.push_str(S),
                Some(e) => {
                    out.push('\\');
                    out.push(e);
                }
                None => out.push('\\'),
            },
            c => out.push_str(&ci(&c.to_string())),
        }
    }
    out
}

struct Compiled {
    signatures: Vec<(&'static Signature, Regex)>,
    path: Regex,
    id: Regex,
    digits: Regex,
    spaces: Regex,
    non_word: Regex,
}

fn compiled() -> &'static Compiled {
    static C: OnceLock<Compiled> = OnceLock::new();
    C.get_or_init(|| {
        let re = |p: &str| Regex::new(p).unwrap_or_else(|e| panic!("pattern {p}: {e}"));
        let word = r"[\p{L}\p{N}_.\-]";
        Compiled {
            signatures: SIGNATURES.iter().map(|s| (s, re(&python_pattern(s.pattern)))).collect(),
            path: re(&format!(r#"[A-Za-z]:\\[^\s\x1c-\x1f'"]+|/(?:{word}+/)+{word}+"#)),
            id: re(r"(?i)0x[0-9a-f]+|[0-9a-f]{8,}"),
            digits: re(r"\d+"),
            spaces: re(&format!("{S}+")),
            non_word: re(&format!("[^{}]+", &W[1..W.len() - 1])),
        }
    })
}

fn search(re: &Regex, text: &str) -> bool {
    re.is_match(text).unwrap_or(false)
}

fn sub(re: &Regex, text: &str, with: &str) -> String {
    re.replace_all(text, with).into_owned()
}

/// The first signature whose pattern is found in the text.
fn hit(text: &str) -> Option<&'static Signature> {
    compiled().signatures.iter().find(|(_, re)| search(re, text)).map(|(s, _)| *s)
}

/// The line with what changes from one occurrence to the next (numbers, ids, paths) removed, so that the same problem groups together.
pub fn norm(text: &str) -> String {
    let c = compiled();
    let t = sub(&c.path, text, "<path>");
    let t = sub(&c.id, &t, "<id>");
    let t = sub(&c.digits, &t, "#");
    let t = sub(&c.spaces, &t, " ");
    head(py_strip(&t), 140).to_string()
}

fn evidence(line: &str) -> String {
    head(&redact_text(line).replace('\n', " "), 170).to_string()
}

fn is_leap(y: i64) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 if is_leap(y) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// ASCII digits at `text[from..to]` as a number.
fn digits(text: &[u8], from: usize, to: usize) -> Option<i64> {
    let part = text.get(from..to)?;
    part.iter().all(u8::is_ascii_digit).then(|| part.iter().fold(0, |n, d| n * 10 + i64::from(d - b'0')))
}

/// `datetime.fromisoformat(text)` read as UTC whatever its offset (`.replace(tzinfo=utc).timestamp()`): `Ok(None)` when Python raises
/// `ValueError`, `Err` for a form this port does not read (week dates, the basic form without dashes, other separators, …).
fn fromisoformat_utc(text: &str) -> R<Option<f64>> {
    let n = text.chars().count();
    if n < 7 {
        return Ok(None);
    }
    if !text.is_ascii() {
        return Err(Unsure);
    }
    let b = text.as_bytes();
    if digits(b, 0, 4).is_none() || (n == 7 && !text.contains('W')) {
        return Ok(None); // the year is four ASCII digits; seven characters are a week date or nothing
    }
    let (Some(year), Some(month), Some(day)) = (digits(b, 0, 4), digits(b, 5, 7), digits(b, 8, 10)) else { return Err(Unsure) };
    if b[4] != b'-' || b.get(7) != Some(&b'-') {
        return Err(Unsure);
    }
    let mut seconds = 0;
    let mut micro = 0;
    if n > 10 {
        // the separator is one character; the time is HH:MM, HH:MM:SS or HH:MM:SS.f (1 to 6 digits), with an optional ±HH:MM
        let t = &b[11..];
        let mut time = t;
        if let Some(at) = t.iter().position(|&c| c == b'+' || c == b'-') {
            let tz = &t[at + 1..];
            let (Some(h), Some(m)) = (digits(tz, 0, 2), digits(tz, 3, 5)) else { return Err(Unsure) };
            if tz.len() != 5 || tz[2] != b':' || h > 23 || m > 59 {
                return Err(Unsure);
            }
            time = &t[..at];
        }
        let (Some(h), Some(mi)) = (digits(time, 0, 2), digits(time, 3, 5)) else { return Err(Unsure) };
        if time.get(2) != Some(&b':') {
            return Err(Unsure);
        }
        let mut s = 0;
        if time.len() > 5 {
            let Some(sec) = digits(time, 6, 8) else { return Err(Unsure) };
            if time[5] != b':' {
                return Err(Unsure);
            }
            s = sec;
            if time.len() > 8 {
                let f = &time[9..];
                if time[8] != b'.' || f.is_empty() || f.len() > 6 || !f.iter().all(u8::is_ascii_digit) {
                    return Err(Unsure);
                }
                micro = digits(f, 0, f.len()).unwrap_or(0) * 10_i64.pow(6 - f.len() as u32);
            }
        }
        if h == 24 {
            return Err(Unsure); // newer Pythons read 24:00 as the next midnight
        }
        if h > 23 || mi > 59 || s > 59 {
            return Ok(None);
        }
        seconds = h * 3600 + mi * 60 + s;
    }
    if !(1..=9999).contains(&year) || !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return Ok(None);
    }
    // `timestamp()` is the microseconds since 1970 divided by a million: exact here while they fit in a float's 53 bits
    let total = (days_from_civil(year, month, day) * 86_400 + seconds) * 1_000_000 + micro;
    if total.unsigned_abs() > 1 << 53 {
        return Err(Unsure);
    }
    Ok(Some(total as f64 / 1e6))
}

/// `_ts`: the time a value names, 0 when it names none.
pub fn ts(value: Option<&Value>) -> R<f64> {
    match value {
        Some(v) if truthy(v) => Ok(fromisoformat_utc(&py_str(v).replace('Z', "+00:00"))?.unwrap_or(0.0)),
        _ => Ok(0.0),
    }
}

/// `_iso`: the UTC time, to the second.
fn iso(t: f64) -> R<String> {
    // `datetime.fromtimestamp`: the fraction rounds to a microsecond (half to even), which can carry into the next second
    let whole = t.trunc();
    let micro = ((t - whole) * 1e6).round_ties_even();
    let secs = whole as i64
        + if micro >= 1e6 {
            1
        } else if micro < 0.0 {
            -1
        } else {
            0
        };
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    if !(1000..=9999).contains(&y) {
        return Err(Unsure); // strftime does not pad years below 1000 the same way everywhere
    }
    let r = secs.rem_euclid(86_400);
    Ok(format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", r / 3600, r / 60 % 60, r % 60))
}

/// `_ago`.
fn ago(sec: f64) -> String {
    let sec = sec.trunc().max(0.0) as i64;
    match sec {
        s if s < 60 => "just now".into(),
        s if s < 3600 => format!("{} min ago", s / 60),
        s if s < 86_400 => format!("{} h ago", s / 3600),
        s => format!("{} d ago", s / 86_400),
    }
}

fn severity_rank(s: &str) -> u8 {
    match s {
        "high" => 0,
        "medium" => 1,
        _ => 2,
    }
}

/// A job that failed, as `SELECT job_type, error, updated_at … ORDER BY updated_at DESC LIMIT 40` reads it, and whether it belongs to
/// the other content mode (`job_mode.split_by_mode`).
#[derive(Debug, Clone)]
pub struct FailedJob {
    pub job_type: Value,
    pub error: Value,
    pub updated_at: Value,
    pub other_mode: bool,
}

struct Group {
    base: Map<String, Value>,
    count: i64,
    first: f64,
    last: f64,
    evidence: Vec<String>,
}

struct Groups {
    sfw: bool,
    now: f64,
    list: Vec<Group>,
    by_key: HashMap<String, usize>,
}

impl Groups {
    fn add(&mut self, key: String, base: impl FnOnce() -> Map<String, Value>, line: &str, when: f64) -> &mut Group {
        let now = self.now;
        let at = *self.by_key.entry(key).or_insert_with(|| {
            let start = if when != 0.0 { when } else { now };
            self.list.push(Group { base: base(), count: 0, first: start, last: start, evidence: Vec::new() });
            self.list.len() - 1
        });
        let g = &mut self.list[at];
        g.count += 1;
        if when != 0.0 {
            g.first = g.first.min(when);
            g.last = g.last.max(when);
        }
        let ev = if self.sfw { String::new() } else { evidence(line) };
        if !ev.is_empty() && !g.evidence.contains(&ev) && g.evidence.len() < 2 {
            g.evidence.push(ev);
        }
        g
    }
}

fn base(id: String, area: &str, severity: &str, title: String, cause: &str, check: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("id".into(), id.into());
    m.insert("area".into(), area.into());
    m.insert("severity".into(), severity.into());
    m.insert("title".into(), title.into());
    m.insert("cause".into(), cause.into());
    m.insert("check".into(), check.into());
    m
}

fn signature_base(s: &Signature) -> Map<String, Value> {
    base(s.id.into(), s.area, s.severity, s.title.into(), s.cause, s.check)
}

/// `str(value).lower()` with the runs of non-word characters made `-`, cut to 36 characters.
fn slug(text: &str) -> String {
    head(&sub(&compiled().non_word, &text.to_lowercase(), "-"), 36).to_string()
}

/// `text[:limit]` with Python's slice bounds (a negative limit leaves out that many from the end).
fn take<T>(mut list: Vec<T>, limit: i64) -> Vec<T> {
    let n = list.len() as i64;
    let end = if limit < 0 { (n + limit).max(0) } else { limit.min(n) };
    list.truncate(end as usize);
    list
}

/// `issue_digest.build(db, limit=limit, now=now, sfw=sfw)` for the newest log events, the failed jobs and the ignored-error snapshot
/// (`swallowed.snapshot(20)`).
pub fn build(events: &[Value], jobs: &[FailedJob], ignored: &[Value], now: f64, limit: i64, sfw: bool) -> R<Value> {
    let mut groups = Groups { sfw, now, list: Vec::new(), by_key: HashMap::new() };
    let (mut errors, mut warnings) = (0, 0);
    for e in events {
        let Value::Object(e) = e else { return Err(Unsure) };
        let level = e.get("level").filter(|v| truthy(v)).map(py_str).unwrap_or_default().to_uppercase();
        let msg = e.get("message").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
        let is_error = matches!(level.as_str(), "ERROR" | "CRITICAL" | "FATAL");
        let is_warning = matches!(level.as_str(), "WARN" | "WARNING");
        if !is_error && !is_warning && !compiled().signatures.iter().any(|(s, re)| s.severity == "high" && search(re, &msg)) {
            continue;
        }
        errors += i64::from(is_error);
        warnings += i64::from(is_warning);
        let when = ts(crate::py::or(e.get("created_at"), e.get("ts")))?;
        if let Some(s) = hit(&msg) {
            groups.add(s.id.into(), || signature_base(s), &msg, when);
        } else if sfw {
            let (key, id, severity, title) =
                if is_error { ("log:sfw:errors", "log-errors", "medium", "Errors in the log") } else { ("log:sfw:warnings", "log-warnings", "low", "Warnings in the log") };
            groups.add(key.into(), || base(id.into(), "Log", severity, title.into(), "", SFW_CHECK), &msg, when);
        } else {
            let normed = norm(&msg);
            let id = format!("log-{}", slug(&normed).trim_matches('-'));
            let severity = if is_error { "medium" } else { "low" };
            let title = head(&normed, 90).to_string();
            groups.add(format!("log:{normed}"), || base(id, "Log", severity, title, "", LOG_CHECK), &msg, when);
        }
    }

    let mut other_mode_failed_jobs = 0;
    for j in jobs {
        if sfw && j.other_mode {
            other_mode_failed_jobs += 1;
            continue;
        }
        let text = if truthy(&j.error) { py_str(&j.error) } else { "no reason recorded".into() };
        let job_type = py_str(&j.job_type);
        let line = format!("{job_type}: {text}");
        let when = ts(Some(&j.updated_at))?;
        match hit(&text) {
            Some(s) => groups.add(s.id.into(), || signature_base(s), &line, when),
            None => {
                let check = if sfw { SFW_CHECK } else { "Operations: open the failed job; its error is in the evidence." };
                let title = format!("{job_type} jobs failed");
                let id = format!("job-{}", job_type.to_lowercase());
                groups.add(format!("jobfail:{job_type}"), || base(id, "Jobs", "medium", title, "", check), &line, when)
            }
        };
    }

    for s in ignored {
        let field = |k: &str| s.get(k).ok_or(Unsure);
        let count = field("count")?.as_i64().ok_or(Unsure)?;
        if count < 3 {
            continue;
        }
        let Value::String(place) = field("where")? else { return Err(Unsure) };
        let error = py_str(field("error")?);
        let last = field("last")?.as_f64().ok_or(Unsure)?;
        let line = format!("{error}: {}", py_str(field("message")?));
        let severity = if count < 25 { "low" } else { "medium" };
        let make = || {
            base(
                format!("ignored-{}", slug(place)),
                "Ignored errors",
                severity,
                format!("{error} in {place}"),
                IGNORED_CAUSE,
                &format!("Look at the code named '{place}'."),
            )
        };
        let g = groups.add(format!("ignored:{place}:{error}"), make, &line, last);
        g.count = g.count.max(count);
    }

    let mut list = groups.list;
    // `sorted` is stable, and so is this
    list.sort_by(|a, b| {
        let rank = |g: &Group| severity_rank(g.base["severity"].as_str().unwrap_or(""));
        rank(a).cmp(&rank(b)).then(b.count.cmp(&a.count)).then(b.last.total_cmp(&a.last))
    });
    let mut issues = Vec::new();
    for g in take(list, limit) {
        let mut out = g.base;
        let last_seen = iso(g.last)?;
        let seen = ts(Some(&Value::String(last_seen.clone())))?;
        out.insert("count".into(), g.count.into());
        out.insert("evidence".into(), g.evidence.into());
        out.insert("first_seen".into(), iso(g.first)?.into());
        out.insert("last_seen".into(), last_seen.into());
        out.insert("ago".into(), ago(now - if seen != 0.0 { seen } else { now }).into());
        issues.push(Value::Object(out));
    }
    let mut looked_at = json!({"log_events": events.len(), "errors": errors, "warnings": warnings});
    if sfw {
        looked_at["other_mode_failed_jobs"] = other_mode_failed_jobs.into();
    }
    let mut out = json!({"generated_at": iso(now)?, "looked_at": looked_at, "ok": issues.is_empty(), "issues": issues});
    if sfw {
        out["text_hidden"] = true.into();
    }
    Ok(out)
}

/// `issue_digest.as_text(digest)`: the digest as plain text a small model can read whole.
pub fn as_text(digest: &Value) -> String {
    let n = |k: &str| digest["looked_at"][k].to_string();
    let s = |v: &Value| v.as_str().unwrap_or("").to_string();
    let mut head = format!(
        "Archive X issue digest, {}. Looked at {} log events ({} errors, {} warnings).",
        s(&digest["generated_at"]),
        n("log_events"),
        n("errors"),
        n("warnings")
    );
    if digest.get("text_hidden").is_some_and(truthy) {
        head.push_str(" SFW mode: the log lines are left out.");
    }
    let issues = digest["issues"].as_array().map(Vec::as_slice).unwrap_or_default();
    if issues.is_empty() {
        return head + "\nNo problems found in the recent log, failed jobs or ignored errors.";
    }
    let mut out = vec![head, format!("{} issue(s), worst first:", issues.len())];
    for (i, g) in issues.iter().enumerate() {
        out.push(format!(
            "{}. [{}] {}: {} (x{}, last {}) id={}",
            i + 1,
            s(&g["severity"]).to_uppercase(),
            s(&g["area"]),
            s(&g["title"]),
            g["count"],
            s(&g["ago"]),
            s(&g["id"])
        ));
        if truthy(&g["cause"]) {
            out.push(format!("   usual cause: {}", s(&g["cause"])));
        }
        out.push(format!("   check: {}", s(&g["check"])));
        for ev in g["evidence"].as_array().map(Vec::as_slice).unwrap_or_default() {
            out.push(format!("   log: {}", s(ev)));
        }
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_round_trip() {
        for z in [-719_162, -1, 0, 1, 10_957, 20_833, 2_932_896] {
            let (y, m, d) = civil_from_days(z);
            assert_eq!(days_from_civil(y, m, d), z);
        }
    }
}
