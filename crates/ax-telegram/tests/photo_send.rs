//! Replays `photo_send_cases.json`, recorded from Python's `engines/photo_uploader.py` (`run`) by `tools/parity/gen_photo_send_vectors.py`:
//! the photo upload job on the fake Telegram, its logs, reports, saved states and result in order, the Photos library's rows, the
//! destination's messages and the files left.

mod winpath;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};
use winpath::*;

use ax_db::rusqlite::{types::ValueRef, Connection};
use ax_telegram::fake::{document_bytes, FakeTelegram};
use ax_telegram::local_videos::realpath;
use ax_telegram::photo_upload::*;
use ax_telegram::transfer_manager::TransferError;
use serde_json::{json, Map, Value};

const CASES: &str = include_str!("photo_send_cases.json");

const SCHEMA: &str = "CREATE TABLE photo_library_items (
    id INTEGER PRIMARY KEY AUTOINCREMENT, channel_id TEXT NOT NULL, message_id INTEGER NOT NULL, filename TEXT NOT NULL DEFAULT '',
    caption TEXT NOT NULL DEFAULT '', mime_type TEXT NOT NULL DEFAULT 'image/jpeg', size INTEGER NOT NULL DEFAULT 0,
    width INTEGER NOT NULL DEFAULT 0, height INTEGER NOT NULL DEFAULT 0, message_date TEXT,
    source_kind TEXT NOT NULL DEFAULT 'channel_scan', content_hash TEXT NOT NULL DEFAULT '', local_path TEXT NOT NULL DEFAULT '',
    local_sha256 TEXT NOT NULL DEFAULT '', cached_at TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, UNIQUE(channel_id, message_id))";
const COLUMNS: [&str; 16] = [
    "channel_id",
    "message_id",
    "filename",
    "caption",
    "mime_type",
    "size",
    "width",
    "height",
    "message_date",
    "source_kind",
    "content_hash",
    "local_path",
    "local_sha256",
    "cached_at",
    "created_at",
    "updated_at",
];

fn canon(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|k| (k.clone(), canon(&m[k]))).collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(canon).collect()),
        other => other.clone(),
    }
}

/// A FloodWait's text without its wording: Telethon names the request that waited ("A wait of 30 seconds is required (caused by
/// NoneType)" on the fake), the Rust error the error Telegram sent ("Telegram asked to wait 30 s (FLOOD_WAIT)"). Both read `<wait 30>`.
fn waits(text: &str) -> String {
    let mut out = text.to_string();
    for (head, tail) in [("A wait of ", " seconds is required (caused by NoneType)"), ("Telegram asked to wait ", " s (FLOOD_WAIT)")] {
        while let Some(at) = out.find(head) {
            let rest = &out[at + head.len()..];
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if !rest[digits.len()..].starts_with(tail) {
                break;
            }
            out = format!("{}<wait {digits}>{}", &out[..at], &rest[digits.len() + tail.len()..]);
        }
    }
    out
}

fn waits_in(v: &Value) -> Value {
    match v {
        Value::String(s) => json!(waits(s)),
        Value::Array(items) => Value::Array(items.iter().map(waits_in).collect()),
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), waits_in(x))).collect()),
        other => other.clone(),
    }
}

/// The case as NTFS records its times: to the 100 ns, so the recorded modification time comes back truncated there.
fn ntfs(v: &Value, mtime_ns: u64) -> Value {
    if !cfg!(windows) {
        return v.clone();
    }
    let (from, to) = (mtime_ns.to_string(), (mtime_ns / 100 * 100).to_string());
    match v {
        Value::Number(n) if n.as_u64() == Some(mtime_ns) => json!(mtime_ns / 100 * 100),
        Value::String(s) => json!(s.replace(&from, &to)),
        Value::Array(items) => Value::Array(items.iter().map(|x| ntfs(x, mtime_ns)).collect()),
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.replace(&from, &to), ntfs(x, mtime_ns))).collect()),
        other => other.clone(),
    }
}

fn norm(v: &Value, folder: &Path) -> Value {
    posix_value(v, &[(&folder.to_string_lossy(), "<folder>")])
}

fn back(v: &Value, folder: &Path) -> Value {
    let f = folder.to_string_lossy();
    match v {
        // inside JSON text (the job's detail) the folder is written as JSON writes it: on Windows each backslash escaped
        Value::String(s) if s.trim_start().starts_with('{') => {
            let escaped = serde_json::to_string(f.as_ref()).unwrap();
            json!(s.replace("<folder>", &escaped[1..escaped.len() - 1]))
        }
        // a path under it as Python's `str(path)` writes it on this system
        Value::String(s) => json!(native(s, "<folder>", f.as_ref())),
        Value::Array(items) => Value::Array(items.iter().map(|x| back(x, folder)).collect()),
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (native(k, "<folder>", f.as_ref()), back(x, folder))).collect()),
        other => other.clone(),
    }
}

struct Host<'a> {
    case: &'a Value,
    folder: PathBuf,
    events: Mutex<Vec<Value>>,
    checkpoints: Mutex<i64>,
    reads: Mutex<HashMap<String, i64>>,
    now: String,
    wall: f64,
}

impl Host<'_> {
    fn push(&self, e: Value) {
        self.events.lock().unwrap().push(e);
    }

    fn rel(&self, p: &Path) -> String {
        p.strip_prefix(&self.folder).unwrap_or(p).to_string_lossy().replace('\\', "/")
    }

    fn what(&self, key: &str, p: &Path) -> Option<String> {
        self.case.get(key).and_then(|m| m.get(self.rel(p))).and_then(Value::as_str).map(str::to_string)
    }
}

impl PhotoHost for Host<'_> {
    fn validate_folder(&self, folder: &Path) -> Result<(), String> {
        self.push(json!(["validate", folder.to_string_lossy()]));
        match self.case.get("invalid").and_then(Value::as_str) {
            Some(text) => Err(text.to_string()),
            None => Ok(()),
        }
    }

    fn connected(&self) -> bool {
        !self.case.get("disconnected").and_then(Value::as_bool).unwrap_or(false)
    }

    fn load_state(&self, default: &Value) -> Value {
        if self.case.get("state").is_some() {
            back(&self.case["state_given"], &self.folder)
        } else {
            default.clone()
        }
    }

    fn save_state(&self, state: &Map<String, Value>) {
        self.push(json!(["save", state]));
    }

    fn log(&self, message: &str, level: &str, event: &str, details: Value) {
        self.push(json!(["log", message, level, event, details]));
    }

    fn report(&self, fields: Value) {
        self.push(json!(["report", fields]));
    }

    fn record_result(&self, status: &str, progress: i64, summary: &str) {
        self.push(json!(["result", status, progress, summary]));
    }

    fn checkpoint(&self) -> Result<(), TransferError> {
        let mut n = self.checkpoints.lock().unwrap();
        *n += 1;
        if self.case.get("cancel_at").and_then(Value::as_i64) == Some(*n) {
            return Err(TransferError::new("JobCancelled", "Cancelled by the test"));
        }
        if self.case.get("skip_at").and_then(Value::as_i64) == Some(*n) {
            return Err(TransferError::new("JobSkipped", "Skipped by the test"));
        }
        Ok(())
    }

    fn fingerprint(&self, path: &Path) -> Result<Fingerprint, String> {
        let name = self.rel(path);
        let n = {
            let mut reads = self.reads.lock().unwrap();
            let n = reads.entry(name.clone()).or_insert(0);
            *n += 1;
            *n
        };
        let what = self.case.get("fingerprint").and_then(|m| m.get(&name)).and_then(|m| m.get(n.to_string())).and_then(Value::as_str);
        if what == Some("raise") {
            return Err("File is no longer available".into());
        }
        let mut found = fingerprint_file(path)?;
        if what == Some("change") {
            found.sha256 = "0".repeat(64);
        }
        Ok(found)
    }

    fn cache_source(&self, photo: &Path, channel: &str, message_id: i64, expected_sha256: &str, filename: &str) -> Result<Value, TransferError> {
        self.push(json!(["cache", photo.to_string_lossy(), channel, message_id, expected_sha256, filename]));
        match self.what("cache", photo).as_deref() {
            Some("raise") => Err(TransferError::new("OSError", "[Errno 28] No space left on device")),
            Some("long") => Err(TransferError::new("OSError", format!("[Errno 28] No space left on device: {}", "q".repeat(700)))),
            Some("empty") => Ok(json!({})),
            _ => Ok(json!({"size": 7, "width": 4, "height": 3, "local_path": format!("<cache>/{message_id}"), "sha256": expected_sha256, "cached_at": self.now})),
        }
    }

    async fn delete_source(&self, photo: &Path) -> bool {
        self.push(json!(["delete", photo.to_string_lossy()]));
        match self.what("delete", photo).as_deref() {
            Some("refuse") => false,
            Some("lie") => true,
            other => {
                fs::remove_file(photo).unwrap();
                other != Some("quiet")
            }
        }
    }

    fn now_iso(&self) -> String {
        self.now.clone()
    }

    fn time(&self) -> f64 {
        self.wall
    }
}

fn place(folder: &Path, files: &[Value], mtime_ns: u64) {
    for f in files {
        let path = folder.join(f["name"].as_str().unwrap());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let size = f["size"].as_i64().unwrap();
        let data = match f.get("doc").and_then(Value::as_i64) {
            Some(id) => document_bytes(id, 0, size),
            None => vec![b'x'; size as usize],
        };
        fs::write(&path, data).unwrap();
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_nanos(mtime_ns)).unwrap();
    }
}

fn library(conn: &Connection) -> Vec<Value> {
    let mut st = conn.prepare(&format!("SELECT {} FROM photo_library_items ORDER BY id", COLUMNS.join(","))).unwrap();
    let rows = st
        .query_map([], |r| {
            let mut m = Map::new();
            for (i, c) in COLUMNS.iter().enumerate() {
                let v = match r.get_ref(i)? {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(n) => json!(n),
                    ValueRef::Real(f) => json!(f),
                    ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                    ValueRef::Blob(_) => json!("<blob>"),
                };
                m.insert((*c).into(), v);
            }
            Ok(Value::Object(m))
        })
        .unwrap();
    rows.map(Result::unwrap).collect()
}

fn left(folder: &Path) -> Vec<String> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, root, out);
            } else {
                out.push(p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut out = Vec::new();
    walk(folder, folder, &mut out);
    out.sort();
    out
}

async fn replay(case: &Value, all: &Value) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let folder = realpath(dir.path()).join("photos");
    fs::create_dir(&folder).unwrap();
    place(&folder, case["files"].as_array().unwrap(), all["mtime_ns"].as_u64().unwrap());
    let conn = Connection::open_in_memory().unwrap();
    conn.execute(SCHEMA, []).unwrap();
    for row in case["library_given"].as_array().unwrap() {
        let values: Vec<ax_db::rusqlite::types::Value> = COLUMNS
            .iter()
            .map(|c| match &row[*c] {
                Value::Null => ax_db::rusqlite::types::Value::Null,
                Value::Number(n) => ax_db::rusqlite::types::Value::Integer(n.as_i64().unwrap()),
                Value::String(s) => ax_db::rusqlite::types::Value::Text(s.clone()),
                other => panic!("{other}"),
            })
            .collect();
        let marks = vec!["?"; COLUMNS.len()].join(",");
        conn.execute(&format!("INSERT INTO photo_library_items({}) VALUES({marks})", COLUMNS.join(",")), ax_db::rusqlite::params_from_iter(values))
            .unwrap();
    }
    let api = FakeTelegram::new(&case["world"]);
    let host = Host {
        case,
        folder: folder.clone(),
        events: Mutex::new(Vec::new()),
        checkpoints: Mutex::new(0),
        reads: Mutex::new(HashMap::new()),
        now: all["now"].as_str().unwrap().to_string(),
        wall: all["wall"].as_f64().unwrap(),
    };
    let job = back(&case["job"], &folder);
    let result = match run_photo_upload(&api, &conn, &host, &job).await {
        Ok(v) => json!({"ok": v}),
        Err(e) => json!({"error": e.class, "text": e.text}),
    };
    let dst = all["dst"].as_i64().unwrap();
    let held: Vec<Value> = api.held(dst).into_iter().map(|(id, doc, _)| json!([id, doc])).collect();
    let events = host.events.into_inner().unwrap();
    norm(&json!({"result": result, "events": events, "library": library(&conn), "held": held, "left": left(&folder)}), &folder)
}

#[tokio::test]
async fn photo_uploads_run_as_python_runs_them() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let cases = all["cases"].as_array().unwrap();
    assert!(cases.len() >= 80, "{}", cases.len());
    for case in cases {
        let label = case["label"].as_str().unwrap();
        // the saved state given names the file by its time too, so the case is read as NTFS keeps that time before the run
        let case = &ntfs(case, all["mtime_ns"].as_u64().unwrap());
        let got = replay(case, &all).await;
        for key in ["result", "held", "left", "library"] {
            assert_eq!(canon(&waits_in(&got[key])), canon(&waits_in(&case[key])), "{label:?}: {key}");
        }
        let (got_events, want_events) = (got["events"].as_array().unwrap(), case["events"].as_array().unwrap());
        for (i, (g, w)) in got_events.iter().zip(want_events).enumerate() {
            assert_eq!(canon(&waits_in(g)), canon(&waits_in(w)), "{label:?}: event {i}");
        }
        assert_eq!(got_events.len(), want_events.len(), "{label:?}: events");
    }
}
