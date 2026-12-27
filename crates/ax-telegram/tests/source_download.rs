//! Replays `source_download_cases.json` (recorded from Python on the Python fake Telegram by
//! `tools/parity/gen_source_download_vectors.py`) on the Rust fake over the same world: the result, the files left, every `getFile`
//! read, the count of each call, and what was reported.

mod winpath;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use winpath::*;

use ax_telegram::fake::FakeTelegram;
use ax_telegram::manager_progress::{DownloadProgress, ProgressSink};
use ax_telegram::range::{RangeError, RangePacing};
use ax_telegram::range_cache::RangeCache;
use ax_telegram::source_download::{check_downloaded, download_in_ranges, DownloadError, DownloadReport, DownloadRequest};
use ax_telegram::{TelegramApi, TelegramError};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

const CH: i64 = -1001000000001;
static DIRS: AtomicUsize = AtomicUsize::new(0);

#[derive(Default)]
struct Events(Mutex<Vec<Value>>);

impl Events {
    fn push(&self, v: Value) {
        self.0.lock().unwrap().push(v);
    }
}

impl ProgressSink for Events {
    fn print(&self, line: &str, end: &str) {
        self.push(json!(["print", line, end]));
    }
    fn runner_line(&self, _line: &str) {}
    fn telemetry(&self, _job_id: &str, _telemetry: &Value, _min_interval: f64) {}
    fn db_log(&self, _text: &str, _level: &str, _event: &str, _job_id: Option<&str>, _operation: &str, _details: &Value) {}
}

/// The case's reporter: a recording one, the manager's own, or none.
enum Reporter {
    Recording,
    Manager(Mutex<DownloadProgress>),
    None,
}

struct Pacing<'a> {
    events: &'a Events,
    reporter: &'a Reporter,
}

impl RangePacing for Pacing<'_> {
    fn status(&self, text: &str, seconds: u32) {
        match self.reporter {
            Reporter::Recording => self.events.push(json!(["status", text, seconds])),
            Reporter::Manager(p) => p.lock().unwrap().status(self.events, text, seconds as i64),
            Reporter::None => {}
        }
    }
    fn note_floodwait(&self, _seconds: u32, _channel: i64, _message: i64) -> bool {
        false
    }
    async fn sleep(&self, seconds: u32) {
        self.events.push(json!(["sleep", seconds]));
    }
    fn reference_refreshed(&self, _channel: i64, _message: i64) {}
}

struct Report<'a> {
    events: &'a Events,
    reporter: &'a Reporter,
}

impl DownloadReport for Report<'_> {
    fn progress(&mut self, done: i64, total: i64) {
        match self.reporter {
            Reporter::Recording => self.events.push(json!(["progress", done, total])),
            Reporter::Manager(p) => p.lock().unwrap().progress(self.events, done, total, 500.0),
            Reporter::None => {}
        }
    }
    fn complete(&mut self, total: i64) {
        match self.reporter {
            Reporter::Recording => self.events.push(json!(["complete", total])),
            Reporter::Manager(p) => p.lock().unwrap().complete(self.events, Some(total), 500.0),
            Reporter::None => {}
        }
    }
}

fn plain(e: DownloadError, root: &str) -> Value {
    match e {
        DownloadError::Range(RangeError::NoDocument) => json!({"error": "no_document"}),
        DownloadError::Range(RangeError::CacheWaitTimeout) => json!({"error": "cache_wait_timeout"}),
        DownloadError::Range(RangeError::ShortRead { got, expected, offset }) => {
            json!({"error": ["OSError", format!("Telegram aligned range short read {got}/{expected} at offset {offset}")]})
        }
        DownloadError::Range(RangeError::Telegram(TelegramError::FloodWait { seconds })) => json!({"error": "flood_wait", "seconds": seconds}),
        DownloadError::Range(RangeError::Telegram(other)) => json!({"error": other.kind()}),
        DownloadError::Io((class, text)) => json!({"error": [class, posix(&text, &[(root, "<root>")])]}),
    }
}

fn files(root: &Path) -> Map<String, Value> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Value)>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                let data = std::fs::read(&p).unwrap();
                let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                out.push((rel, json!({"len": data.len(), "sha256": format!("{:x}", Sha256::digest(&data))})));
            }
        }
    }
    let mut out = vec![];
    walk(root, root, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.into_iter().collect()
}

#[tokio::test]
async fn every_download_matches_python() {
    let cases: Value = serde_json::from_str(include_str!("source_download_cases.json")).unwrap();
    for case in cases["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let tg = FakeTelegram::new(&case["world"]);
        let cache = RangeCache::new();
        let root = std::env::temp_dir().join(format!("ax-download-{}-{}", std::process::id(), DIRS.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root = unverbatim(root.canonicalize().unwrap());
        let r = root.to_string_lossy().to_string();
        let target = root.join(case["target"].as_str().unwrap());
        if let Some(text) = case["existing"].as_str() {
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(&target, text).unwrap();
        }
        let mut message = tg.messages(CH, &[10]).await.unwrap().remove(0).unwrap();
        let file_size = message.document.as_ref().map(|d| d.size).unwrap_or(0);
        let source = case["op"] == "source";
        let request = DownloadRequest { has_document: message.document.is_some(), file_size, to_path: source || case["to_path"] == true, thumb: !source && case["thumb"] == true };
        let has_reporter = case["reporter"] == true;
        let events = Events::default();
        let reporter = if has_reporter {
            Reporter::Recording
        } else if request.wants_reporter(false) {
            Reporter::Manager(Mutex::new(DownloadProgress::new(Some("clip.mp4"), false, None, 500.0)))
        } else {
            Reporter::None
        };
        if source {
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        }
        let got: Result<Option<PathBuf>, DownloadError> = if request.in_ranges() {
            let pacing = Pacing { events: &events, reporter: &reporter };
            let mut report = Report { events: &events, reporter: &reporter };
            let report: Option<&mut dyn DownloadReport> = if matches!(reporter, Reporter::None) { None } else { Some(&mut report) };
            download_in_ranges(&tg, &mut message, file_size, &target, &cache, &pacing, report).await.map(Some)
        } else {
            let mut keys = vec!["file"];
            if request.thumb {
                keys.push("thumb");
            }
            events.push(json!(["download_media", keys]));
            let how = case["fallback"].as_str().unwrap_or("file");
            let saved = if how == "nothing" || !request.to_path {
                None
            } else {
                let saved = if how == "elsewhere" { PathBuf::from(format!("{}.mp4", target.display())) } else { target.clone() };
                std::fs::create_dir_all(saved.parent().unwrap()).unwrap();
                std::fs::write(&saved, if how == "empty" { &b""[..] } else { b"own download" }).unwrap();
                Some(saved)
            };
            if has_reporter && request.completes_after_fallback() {
                events.push(json!(["complete", file_size]));
            }
            Ok(saved)
        };
        let result = match got {
            Ok(path) if source => match check_downloaded(path.as_deref(), &target, Some(10)) {
                Ok(p) => json!({"ok": posix(&p.to_string_lossy(), &[(&r, "<root>")])}),
                Err((class, text)) => json!({"error": [class, text]}),
            },
            Ok(path) => json!({"ok": path.map(|p| posix(&p.to_string_lossy(), &[(&r, "<root>")]))}),
            Err(e) => plain(e, &r),
        };
        assert_eq!(result, case["result"], "{name}");
        assert_eq!(Value::Object(files(&root)), case["files"], "{name}: files");
        let reads: Vec<Value> = tg.reads().into_iter().map(|(d, o, l)| json!([d, o, l])).collect();
        assert_eq!(json!(reads), case["reads"], "{name}: reads");
        assert_eq!(json!(tg.calls()), case["calls"], "{name}: calls");
        assert_eq!(json!(*events.0.lock().unwrap()), case["events"], "{name}: events");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
