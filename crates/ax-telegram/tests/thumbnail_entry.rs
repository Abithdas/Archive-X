//! Replays `thumbnail_entry_cases.json` (recorded from Python by `tools/parity/gen_thumbnail_entry_vectors.py`): the thumbnail's
//! file name, the single still over its stand-in programs, and the per-message entry point's choice of path.

mod winpath;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use winpath::*;

use ax_telegram::media_manager::safe_video_name;
use ax_telegram::thumbnail_capture::{timeout_text, PyError};
use ax_telegram::thumbnail_entry::{create_thumbnail_for_message, single_still, thumbnail_name_for_video, EntryHost, StillHost};
use serde_json::{json, Value};

const CASES: &str = include_str!("thumbnail_entry_cases.json");

fn norm(base: &Path, text: &str) -> String {
    posix(text, &[(&base.display().to_string(), "<tmp>")])
}

fn spec_error(spec: &str) -> PyError {
    if spec == "flood" {
        return ("TelegramRangeFloodError".into(), "FLOOD_WAIT_9".into());
    }
    let (class, text) = spec.split_once(':').unwrap();
    (class.into(), text.into())
}

struct Still<'a> {
    case: &'a Value,
    probe_ok: &'a str,
    base: &'a Path,
    events: Mutex<Vec<Value>>,
}

impl Still<'_> {
    fn push(&self, v: Value) {
        self.events.lock().unwrap().push(v);
    }
    fn cmd(&self, cmd: &[String]) -> Vec<String> {
        cmd.iter().map(|c| norm(self.base, c)).collect()
    }
}

impl StillHost for Still<'_> {
    fn ffmpeg(&self) -> Option<String> {
        (self.case["no_ffmpeg"] != true).then(|| "ffmpeg-bin".into())
    }
    fn ffprobe(&self) -> Option<String> {
        (self.case["no_ffprobe"] != true).then(|| "ffprobe-bin".into())
    }
    fn start_bridge(&self) -> Result<String, PyError> {
        self.push(json!(["start"]));
        if self.case["bridge_fault"] == true {
            return Err(("OSError".into(), "address in use".into()));
        }
        Ok("http://127.0.0.1:5000/stream".into())
    }
    fn stop_bridge(&self) {
        self.push(json!(["stop"]));
    }
    fn probe(&self, cmd: &[String], timeout: u64) -> Result<(i32, Vec<u8>, Vec<u8>), PyError> {
        self.push(json!(["probe", self.cmd(cmd), timeout]));
        if self.case["probe_timeout"] == true {
            return Err(("TimeoutExpired".into(), timeout_text(cmd, timeout)));
        }
        let stdout = self.case["probe"].as_str().unwrap_or(self.probe_ok).to_string();
        Ok((self.case["probe_code"].as_i64().unwrap_or(0) as i32, stdout.into_bytes(), self.case["probe_err"].as_str().unwrap_or("").as_bytes().to_vec()))
    }
    fn run(&self, cmd: &[String], timeout: u64) -> Result<Option<(i32, Vec<u8>)>, PyError> {
        self.push(json!(["run", self.cmd(cmd), timeout]));
        if self.case["run"] == "timeout" {
            return Ok(None);
        }
        let fail = self.case["run"] == "fail";
        let size = match self.case.get("size") {
            None => Some(300),
            Some(Value::Null) => None,
            Some(v) => v.as_u64(),
        };
        if let (Some(size), false) = (size, fail) {
            let mut data = b"JPG".to_vec();
            data.resize((size as usize).max(3), 0);
            fs::write(cmd.last().unwrap(), data).unwrap();
        }
        Ok(Some((i32::from(fail), self.case["err"].as_str().unwrap_or("").as_bytes().to_vec())))
    }
    fn verify_image(&self, path: &Path) -> Result<(), PyError> {
        self.push(json!(["verify", norm(self.base, &path.display().to_string())]));
        if self.case["bad_image"] == true {
            return Err(("OSError".into(), "image file is truncated".into()));
        }
        Ok(())
    }
}

fn list_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in fs::read_dir(dir).unwrap().flatten() {
        out.push(e.path());
        if e.path().is_dir() {
            list_files(&e.path(), out);
        }
    }
}

#[test]
fn thumbnail_names_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for pair in all["names"].as_array().unwrap() {
        assert_eq!(thumbnail_name_for_video(pair[0].as_str().unwrap()), pair[1].as_str().unwrap(), "{pair}");
    }
}

#[test]
fn single_still_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let cases = all["stills"].as_array().unwrap();
    assert!(cases.len() >= 28);
    for case in cases {
        let label = case["label"].as_str().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let out = if case["nested"] == true { base.join("a").join("b").join("still.jpg") } else { base.join("still.jpg") };
        let host = Still { case, probe_ok: all["probe_ok"].as_str().unwrap(), base, events: Mutex::new(vec![]) };
        let got = single_still(&host, &out, case["target"].as_f64(), case["metadata"].as_object());
        match &got {
            Ok(path) => assert_eq!(Some(norm(base, &path.display().to_string()).as_str()), case["ok"].as_str(), "{label}"),
            Err((class, text)) => {
                assert_eq!(Some(class.as_str()), case["error"].as_str(), "{label}: {text}");
                assert_eq!(norm(base, text), case["text"].as_str().unwrap(), "{label}");
            }
        }
        assert_eq!(Value::Array(host.events.lock().unwrap().clone()), case["events"], "{label}: events");
        let mut files = vec![];
        list_files(base, &mut files);
        let mut files: Vec<String> = files.iter().map(|p| norm(base, &p.display().to_string())).collect();
        files.sort();
        assert_eq!(json!(files), case["files"], "{label}: files");
    }
}

struct Entry<'a> {
    case: &'a Value,
    base: &'a Path,
    events: Mutex<Vec<Value>>,
    stills: Mutex<Vec<Value>>,
}

impl Entry<'_> {
    fn push(&self, v: Value) {
        self.events.lock().unwrap().push(v);
    }
}

impl EntryHost for Entry<'_> {
    fn unavailable_reason(&self) -> Option<String> {
        self.case["unavailable"].as_str().map(str::to_string)
    }
    fn size(&self) -> i64 {
        self.push(json!(["source", self.case["id"].as_i64().unwrap_or(7)]));
        self.case["size"].as_i64().unwrap_or(1000)
    }
    fn video_name(&self) -> String {
        safe_video_name(self.case["file"].as_str(), self.case["id"].as_i64().unwrap_or(7))
    }
    fn pillow(&self) -> bool {
        self.case["pillow"] != false
    }
    fn still(&self, name: &str, out: &Path) -> Result<(), PyError> {
        self.push(json!(["still", name, norm(self.base, &out.display().to_string())]));
        let mut stills = self.stills.lock().unwrap();
        if stills.is_empty() {
            Ok(())
        } else {
            Err(spec_error(stills.remove(0).as_str().unwrap()))
        }
    }
    fn smart(&self, name: &str, out: &Path) -> Result<bool, PyError> {
        self.push(json!(["smart", name, norm(self.base, &out.display().to_string())]));
        match &self.case["smart"] {
            Value::Bool(b) => Ok(*b),
            Value::String(spec) => Err(spec_error(spec)),
            _ => Ok(true),
        }
    }
    fn print(&self, line: &str) {
        self.push(json!(["print", norm(self.base, line)]));
    }
    fn close(&self) {
        self.push(json!(["close"]));
    }
}

#[test]
fn entry_point_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let cases = all["entries"].as_array().unwrap();
    assert!(cases.len() >= 20);
    for case in cases {
        let label = case["label"].as_str().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let host = Entry { case, base, events: Mutex::new(vec![]), stills: Mutex::new(case["still"].as_array().cloned().unwrap_or_default()) };
        assert_eq!(host.video_name(), case["safe_name"].as_str().unwrap(), "{label}: name");
        let got = create_thumbnail_for_message(&host, base);
        match &got {
            Ok(path) => assert_eq!(Some(norm(base, &path.display().to_string()).as_str()), case["ok"].as_str(), "{label}"),
            Err((class, text)) => {
                assert_eq!(Some(class.as_str()), case["error"].as_str(), "{label}: {text}");
                assert_eq!(norm(base, text), case["text"].as_str().unwrap(), "{label}");
            }
        }
        assert_eq!(Value::Array(host.events.lock().unwrap().clone()), case["events"], "{label}: events");
    }
}
