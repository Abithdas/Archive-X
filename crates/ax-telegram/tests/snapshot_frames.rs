//! The snapshot run replays what Python's did (`tools/parity/gen_snapshot_frames_vectors.py`).

mod winpath;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use winpath::*;

use ax_telegram::snapshot_frames::*;
use ax_telegram::thumbnail_capture::{timeout_text, PyError, Run};
use serde_json::{json, Map, Value};

fn cases() -> Value {
    serde_json::from_str(include_str!("snapshot_frames_cases.json")).unwrap()
}

fn jpeg_bytes(color: u64) -> Vec<u8> {
    let mut b = b"JPEG".to_vec();
    b.extend([(color % 256) as u8, (color / 256) as u8]);
    b.extend([0u8; 300]);
    b
}

struct State {
    runs: Vec<Value>,
    events: Vec<Value>,
    attempts: HashMap<usize, usize>,
    cancelled: bool,
    checks: u64,
    posters: Vec<Value>,
}

struct Host {
    base: String,
    case: Value,
    url: String,
    state: Mutex<State>,
}

impl Host {
    fn norm(&self, text: &str) -> String {
        posix(text, &[(&self.base, "<tmp>")])
    }
    fn event(&self, e: Value) {
        self.state.lock().unwrap().events.push(e);
    }
}

fn done(code: i32, stderr: &str) -> Run {
    Run::Done { code, stderr: stderr.as_bytes().to_vec(), output_size: None }
}

impl SnapshotHost for Host {
    fn ffmpeg(&self) -> Option<String> {
        (self.case.get("no_ffmpeg").is_none()).then(|| "ffmpeg-bin".into())
    }
    fn ffprobe(&self) -> Option<String> {
        self.event(json!(["find_ffprobe"]));
        (self.case.get("no_ffprobe").is_none()).then(|| "ffprobe-bin".into())
    }
    fn start_bridge(&self, max_response: i64) -> Result<String, PyError> {
        self.event(json!(["start", max_response]));
        if self.case.get("bridge_fault").is_some() {
            return Err(("OSError".into(), "address in use".into()));
        }
        Ok(self.url.clone())
    }
    fn stop_bridge(&self) {
        self.event(json!(["stop"]));
    }
    fn telegram_file_name(&self) -> Option<String> {
        self.case.get("telegram_name").and_then(Value::as_str).map(String::from)
    }
    fn probe(&self, cmd: &[String], timeout: u64) -> Result<(i32, Vec<u8>, Vec<u8>), PyError> {
        self.state.lock().unwrap().runs.push(json!([cmd.iter().map(|c| self.norm(c)).collect::<Vec<_>>(), timeout]));
        match self.case.get("probe_run") {
            Some(Value::String(t)) if t == "timeout" => Err(("TimeoutExpired".into(), timeout_text(cmd, timeout))),
            Some(Value::Array(r)) => Ok((r[0].as_i64().unwrap() as i32, r[1].as_str().unwrap().as_bytes().to_vec(), r[2].as_str().unwrap().as_bytes().to_vec())),
            _ => {
                let probe = self.case.get("probe").cloned().unwrap_or_else(|| {
                    json!({"streams": [{"codec_type": "video", "codec_name": "h264", "width": 1280, "height": 720, "avg_frame_rate": "25/1", "duration": "50"}],
                           "format": {"format_name": "matroska,webm"}})
                });
                Ok((0, probe.to_string().into_bytes(), Vec::new()))
            }
        }
    }
    fn run(&self, cmd: &[String], timeout: u64) -> Result<Run, PyError> {
        let mut st = self.state.lock().unwrap();
        st.runs.push(json!([cmd.iter().map(|c| self.norm(c)).collect::<Vec<_>>(), timeout]));
        let last = cmd.last().unwrap().clone();
        if last.contains("%02d") {
            match self.case.get("sequential") {
                Some(Value::String(t)) if t == "timeout" => return Ok(Run::Timeout),
                Some(Value::Array(r)) => return Ok(done(r[0].as_i64().unwrap() as i32, r[1].as_str().unwrap())),
                _ => {}
            }
            let bad = self.case.get("sequential_bad").and_then(Value::as_u64);
            for i in 0..36u64 {
                let p = last.replace("%02d", &format!("{:02}", i + 1));
                fs::write(p, if bad == Some(i) { b"BAD".to_vec() } else { jpeg_bytes(i) }).unwrap();
            }
            return Ok(done(0, ""));
        }
        let path = PathBuf::from(&last);
        let idx: usize = path.file_stem().unwrap().to_str().unwrap()["frame_".len()..].parse::<usize>().unwrap() - 1;
        let attempt = *st.attempts.get(&idx).unwrap_or(&0);
        st.attempts.insert(idx, attempt + 1);
        let plan = self.case.get("frames").and_then(|f| f.get(idx.to_string())).and_then(Value::as_array).cloned().unwrap_or_default();
        let action = plan.get(attempt).and_then(Value::as_str).unwrap_or("ok").to_string();
        if action == "timeout" {
            return Ok(Run::Timeout);
        }
        if action == "watchdog" {
            st.cancelled = true;
            return Err(("RuntimeError".into(), "Snapshot FFmpeg stopped by the per-video watchdog".into()));
        }
        if let Some(rest) = action.strip_prefix("fail") {
            let rest = if let Some(r) = rest.strip_suffix("+cancel") {
                st.cancelled = true;
                r
            } else {
                rest
            };
            let text = rest.strip_prefix(':').unwrap_or("decode error\n");
            return Ok(done(1, text));
        }
        if action == "nofile" {
            return Ok(done(0, ""));
        }
        let colors = self.case.get("colors").and_then(Value::as_u64);
        let bytes = if action == "bad" { b"BAD".to_vec() } else { jpeg_bytes(colors.map_or(idx as u64, |c| idx as u64 % c)) };
        fs::write(&path, bytes).unwrap();
        Ok(done(0, ""))
    }
    fn check(&self) -> Result<(), PyError> {
        let mut st = self.state.lock().unwrap();
        st.checks += 1;
        if let Some(at) = self.case.get("cancel_at").and_then(Value::as_u64) {
            if st.checks > at {
                st.cancelled = true;
                return Err(("RuntimeError".into(), "Snapshot watchdog: no progress".into()));
            }
        }
        Ok(())
    }
    fn cancelled(&self) -> bool {
        self.state.lock().unwrap().cancelled
    }
    fn validate_jpeg(&self, path: &Path) -> Result<(), PyError> {
        match fs::read(path) {
            Ok(b) if b.len() >= 256 && b.starts_with(b"BAD") => Err(("ValueError".into(), "broken JPEG".into())),
            Ok(b) if b.len() >= 256 => Ok(()),
            _ => Err(("RuntimeError".into(), "snapshot JPEG is missing or too small".into())),
        }
    }
    fn count_distinct(&self, frames_dir: &Path) -> usize {
        let mut seen = std::collections::HashSet::new();
        for e in fs::read_dir(frames_dir).unwrap().flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with("frame_") && n.ends_with(".jpg") {
                seen.insert(fs::read(e.path()).unwrap());
            }
        }
        seen.len()
    }
    fn poster(&self, path: &Path) -> Option<Result<bool, PyError>> {
        self.case.get("poster")?;
        let data = fs::read(path).unwrap();
        let frame = if data.starts_with(b"JPEG") { i64::from(data[4]) + 256 * i64::from(data[5]) } else { -1 };
        let mut st = self.state.lock().unwrap();
        let answer = if st.posters.is_empty() { json!(true) } else { st.posters.remove(0) };
        st.events.push(json!(["poster", frame]));
        Some(match answer {
            Value::String(s) if s == "raise" => Err(("ValueError".into(), format!("poster window closed: {}", "x".repeat(300)))),
            Value::Bool(false) => Ok(false),
            _ => Ok(true),
        })
    }
    fn progress(&self, done: usize, total: usize) -> Option<()> {
        self.case.get("progress")?;
        self.event(json!(["progress", done, total]));
        Some(())
    }
    fn log(&self, line: &str) {
        self.event(json!(["log", self.norm(line)]));
    }
    fn print(&self, line: &str) {
        self.event(json!(["print", self.norm(line)]));
    }
}

fn files(base: &Path, root: &str) -> Vec<Value> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out)
            } else {
                out.push(p)
            }
        }
    }
    let mut all = Vec::new();
    walk(base, &mut all);
    let mut rows: Vec<(String, String)> = all
        .iter()
        .map(|p| {
            let b = fs::read(p).unwrap();
            (posix(&p.to_string_lossy(), &[(root, "<tmp>")]), b[..b.len().min(6)].iter().map(|x| format!("{x:02x}")).collect())
        })
        .collect();
    rows.sort();
    rows.into_iter().map(|(a, b)| json!([a, b])).collect()
}

fn run_case(case: &Value, url: &str, workers: Option<Value>) -> (Value, Value, Value, Value, Option<Value>) {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().to_path_buf();
    let root = base.to_string_lossy().into_owned();
    let out_dir = base.join("out");
    let frames_dir = base.join("frames");
    fs::create_dir(&out_dir).unwrap();
    if let Some(old) = case.get("old").and_then(Value::as_array) {
        fs::create_dir(&frames_dir).unwrap();
        for n in old {
            fs::write(frames_dir.join(n.as_str().unwrap()), b"old").unwrap();
        }
    }
    let output =
        if case.get("output_middle").is_some() { frames_dir.join("frame_19.jpg") } else { out_dir.join(case.get("output").and_then(Value::as_str).unwrap_or("thumb.jpg")) };
    let host = Host {
        base: root.clone(),
        case: case.clone(),
        url: url.into(),
        state: Mutex::new(State {
            runs: Vec::new(),
            events: Vec::new(),
            attempts: HashMap::new(),
            cancelled: false,
            checks: 0,
            posters: case.get("poster").and_then(Value::as_array).cloned().unwrap_or_default(),
        }),
    };
    let mut metadata: Option<Map<String, Value>> = case.get("metadata").and_then(Value::as_object).cloned();
    let workers = workers.unwrap_or_else(|| case.get("workers").cloned().unwrap_or(json!(1)));
    let quality = case.get("quality").cloned().unwrap_or(json!(95));
    let frames = case.get("frames_dir").is_some().then_some(frames_dir.as_path());
    let opts = SnapshotOptions {
        display_name: case["name"].as_str().unwrap(),
        output: &output,
        frames_dir: frames,
        worker_count: Some(&workers),
        frame_width: case.get("width").and_then(Value::as_i64),
        frame_quality: Some(&quality),
    };
    let result = match snapshot_frames(&host, &opts, metadata.as_mut()) {
        Ok(p) => json!({"ok": posix(&p.to_string_lossy(), &[(&root, "<tmp>")])}),
        Err((class, text)) => json!({"error": class, "text": posix(&text, &[(&root, "<tmp>")])}),
    };
    let st = host.state.into_inner().unwrap();
    (result, Value::Array(st.runs), Value::Array(st.events), Value::Array(files(&base, &root)), metadata.map(Value::Object))
}

fn want(case: &Value) -> Value {
    let mut w = case.clone();
    w.as_object_mut().unwrap().retain(|k, _| k == "ok" || k == "error" || k == "text");
    w
}

#[test]
fn snapshot_runs_are_pythons() {
    let c = cases();
    let url = c["url"].as_str().unwrap();
    for case in c["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let (result, runs, events, files, metadata) = run_case(case, url, None);
        assert_eq!(result, want(case), "{label}");
        assert_eq!(runs, case["runs"], "{label}");
        assert_eq!(events, case["events"], "{label}");
        assert_eq!(files, case["files"], "{label}");
        assert_eq!(metadata.unwrap_or(Value::Null), case["metadata_after"], "{label}");
    }
}

#[test]
fn two_workers_capture_the_same_frames() {
    let c = cases();
    let url = c["url"].as_str().unwrap();
    for case in c["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        // two workers finish in any order: the answer and the files are the same, the runs the same set
        if case.get("workers").is_some()
            || case.get("cancel_at").is_some()
            || case.get("poster").is_some()
            || case.get("frames").is_some_and(|f| f.to_string().contains("cancel") || f.to_string().contains("watchdog"))
        {
            continue;
        }
        let (result, runs, _, files, _) = run_case(case, url, Some(json!(2)));
        // which failure comes back first depends on which capture finishes first, in Python as here
        if case.get("frames").is_some() && case.get("error").is_some() {
            assert_eq!(result["error"], case["error"], "{label}");
        } else {
            assert_eq!(result, want(case), "{label}");
        }
        assert_eq!(files, case["files"], "{label}");
        let mut a: Vec<String> = runs.as_array().unwrap().iter().map(Value::to_string).collect();
        let mut b: Vec<String> = case["runs"].as_array().unwrap().iter().map(Value::to_string).collect();
        a.sort();
        b.sort();
        assert_eq!(a, b, "{label}");
    }
}

#[test]
fn py_g_is_pythons() {
    for (v, want) in [
        (36.0 / 72.0, "0.5"),
        (36.0 / 0.1, "360"),
        (0.001, "0.001"),
        (36.0 / 7.0, "5.14285714286"),
        (1e-5, "1e-05"),
        (123456789012345.0, "1.23456789012e+14"),
        (0.0001, "0.0001"),
        (100000000000.0, "100000000000"),
        (1e12, "1e+12"),
    ] {
        assert_eq!(py_g(v, 12), want, "{v}");
    }
}
