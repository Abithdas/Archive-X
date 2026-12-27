//! The local uploader's prefetch of file details against what Python's `_prefetch_local_upload_manifest` did
//! (`tools/parity/gen_uploader_prefetch_vectors.py`).

mod winpath;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};
use winpath::*;

use ax_telegram::transfer_manager::TransferError;
use ax_telegram::uploader::*;
use serde_json::{json, Value};

const CASES: &str = include_str!("uploader_prefetch_cases.json");

fn norm_text(s: &str, folder: &Path) -> String {
    let real = ax_telegram::local_videos::realpath(folder).to_string_lossy().into_owned();
    let bases = [ax_core::text::casefold(&real), real, folder.to_string_lossy().into_owned()];
    // each spelling as written, in Python's repr and with `/` (`posix`), then `/` between parts
    posix(s, &bases.iter().map(|b| (b.as_str(), "<folder>")).collect::<Vec<_>>()).replace('\\', "/")
}

fn norm(v: &Value, folder: &Path) -> Value {
    match v {
        Value::String(s) => json!(norm_text(s, folder)),
        Value::Array(items) => json!(items.iter().map(|x| norm(x, folder)).collect::<Vec<_>>()),
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (norm_text(k, folder), norm(x, folder))).collect()),
        other => other.clone(),
    }
}

struct Host<'a> {
    files: &'a [Value],
    hd: &'a Value,
    step: f64,
    clock: Mutex<f64>,
    events: Mutex<Vec<Value>>,
    calls: Mutex<Vec<Value>>,
}

impl Host<'_> {
    fn file(&self, path: &Path) -> &Value {
        let name = path.file_name().unwrap().to_string_lossy();
        self.files.iter().find(|f| f["name"] == *name).unwrap()
    }
}

impl PrefetchHost for Host<'_> {
    fn report(&self, completed: i64, total: i64, current_item: &str, operation: &str) {
        self.events.lock().unwrap().push(json!(["report", [completed, total, current_item, operation]]));
    }

    fn save_state(&self, state: &Value) {
        self.events.lock().unwrap().push(json!(["save_state", state]));
    }

    fn now(&self) -> f64 {
        let mut clock = self.clock.lock().unwrap();
        let now = *clock;
        *clock += self.step;
        now
    }

    fn probe(&self, ffprobe: Option<&str>, path: &Path) -> Result<Value, TransferError> {
        self.calls.lock().unwrap().push(json!(["probe", [ffprobe, path.to_string_lossy()]]));
        match self.file(path).get("probe") {
            Some(v) if v == "fail" => Err(TransferError::new("RuntimeError", "ffprobe failed")),
            Some(v) => Ok(v.clone()),
            None => Ok(self.hd.clone()),
        }
    }

    fn oshash_file(&self, path: &Path) -> Result<String, TransferError> {
        self.calls.lock().unwrap().push(json!(["oshash_file", path.to_string_lossy()]));
        if self.file(path).get("oshash") == Some(&json!("fail")) {
            return Err(TransferError::new("OSError", "[Errno 5] Input/output error"));
        }
        Ok(format!("{}-oshash", path.file_stem().unwrap().to_string_lossy()))
    }

    fn display_rotation(&self, path: &Path) -> Result<i64, TransferError> {
        self.calls.lock().unwrap().push(json!(["display_rotation", path.to_string_lossy()]));
        match self.file(path).get("rotation") {
            Some(v) if v == "fail" => Err(TransferError::new("ValueError", "no display matrix")),
            Some(v) => Ok(v.as_i64().unwrap()),
            None => Ok(0),
        }
    }
}

fn sorted(items: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = items.iter().map(|v| v.to_string()).collect();
    out.sort();
    out
}

#[test]
fn file_details_prefetched_as_python_prefetches_them() {
    let c: Value = serde_json::from_str(CASES).unwrap();
    let mtime = UNIX_EPOCH + Duration::from_nanos(c["mtime"].as_u64().unwrap());
    for case in c["prefetches"].as_array().unwrap() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let label = &case["label"];
        let files = case.get("files").unwrap_or(&c["files"]).as_array().unwrap();
        let mut videos: Vec<PathBuf> = Vec::new();
        for f in files {
            let video = folder.join(f["name"].as_str().unwrap());
            if let Some(size) = f.get("size").and_then(Value::as_u64).or(if f.get("size").is_none() { Some(5) } else { None }) {
                fs::write(&video, vec![b'v'; size as usize]).unwrap();
                fs::File::options().write(true).open(&video).unwrap().set_modified(mtime).unwrap();
            }
            videos.push(video);
        }
        let a = folder.join("a.mp4").to_string_lossy().replace('\\', "\\\\");
        let given = case.get("state").map_or("{}".to_string(), |s| s.to_string()).replace("{a}", &a);
        let mut state = serde_json::from_str::<Value>(&given).unwrap().as_object().unwrap().clone();
        let host = Host {
            files,
            hd: &c["hd"],
            step: case.get("step").and_then(Value::as_f64).unwrap_or(1.0),
            clock: Mutex::new(0.0),
            events: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
        };
        let options = PrefetchOptions {
            ffprobe: Some("/usr/bin/ffprobe"),
            total: case.get("total").and_then(Value::as_i64).unwrap_or(videos.len() as i64),
            resolution_filter: case.get("filter").and_then(Value::as_str),
            orientation: case.get("orientation").and_then(Value::as_str),
            parallel: case.get("parallel").and_then(Value::as_u64).unwrap_or(LOCAL_PREFETCH_PARALLEL as u64) as usize,
        };
        let result = match prefetch_local_upload_manifest(&host, &videos, &mut state, &options) {
            Ok(m) => json!({"ok": m}),
            Err(e) => json!({"error": e.class, "text": e.text}),
        };
        assert_eq!(norm(&result, folder), case["result"], "{label}: result");
        let events = host.events.into_inner().unwrap();
        let want = case["events"].as_array().unwrap();
        for (i, (e, w)) in events.iter().zip(want).enumerate() {
            assert_eq!(&norm(e, folder), w, "{label}: event {i}");
        }
        assert_eq!(events.len(), want.len(), "{label}: events");
        let calls: Vec<Value> = host.calls.into_inner().unwrap().iter().map(|v| norm(v, folder)).collect();
        assert_eq!(sorted(&calls), sorted(case["calls"].as_array().unwrap()), "{label}: calls");
        assert_eq!(norm(&json!(state), folder), case["final_state"], "{label}: state");
    }
}

#[test]
fn media_sizes_read_as_python_writes_them() {
    for (size, text) in [(0, "0.0 B"), (5, "5.0 B"), (1023, "1023.0 B"), (1024, "1.0 KB"), (1536000, "1.5 MB"), (1 << 40, "1.0 TB"), (-2048, "-2.0 KB")] {
        assert_eq!(media_human_size(size), text, "{size}");
    }
}
