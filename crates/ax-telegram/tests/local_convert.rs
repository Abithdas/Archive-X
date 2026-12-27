//! Replays `local_convert_cases.json` (recorded from Python by `tools/parity/gen_local_convert_vectors.py`): FFmpeg's progress and
//! failure, ffprobe's answer read as a probe, and the conversion's choice of path, its fallback and its final check. A last test runs
//! a real process through `run_ffmpeg_with_progress`.

use std::cell::RefCell;
use std::path::Path;

use ax_telegram::local_convert::{convert_to_streamable_mp4, ffmpeg_failure, ffmpeg_progress_line, ffprobe_local, run_ffmpeg_with_progress, LocalConvertHost};
use ax_telegram::thumbnail_capture::PyError;
use serde_json::{json, Value};

const CASES: &str = include_str!("local_convert_cases.json");

fn raise(spec: &Value) -> PyError {
    (spec["class"].as_str().unwrap().into(), spec["text"].as_str().unwrap().into())
}

struct Host {
    case: Value,
    calls: RefCell<Vec<Value>>,
    internal: RefCell<Vec<Value>>,
    probes: RefCell<Vec<Value>>,
    finds: RefCell<Vec<Value>>,
}

impl Host {
    fn new(case: &Value) -> Self {
        Host {
            case: case.clone(),
            calls: RefCell::new(vec![]),
            internal: RefCell::new(case["internal"].as_array().cloned().unwrap_or_default()),
            probes: RefCell::new(case["probes"].as_array().cloned().unwrap_or_default()),
            finds: RefCell::new(case["ffmpeg"].as_array().cloned().unwrap_or(vec![json!("/bin/ffmpeg")])),
        }
    }
    fn call(&self, v: Value) {
        self.calls.borrow_mut().push(v);
    }
}

impl LocalConvertHost for Host {
    fn print(&self, line: &str) {
        self.call(json!(["print", line]));
    }
    fn probe_internal(&self, path: &Path) -> Result<Value, PyError> {
        self.call(json!(["probe_internal", path.to_str().unwrap()]));
        let spec = self.internal.borrow_mut().remove(0);
        match spec.get("error") {
            Some(e) => Err(raise(e)),
            None => Ok(spec),
        }
    }
    fn transcode(&self, input: &Path, output: &Path, preserve_video: bool) -> Result<(), PyError> {
        self.call(json!(["transcode", input.to_str().unwrap(), output.to_str().unwrap(), preserve_video]));
        self.case["faults"].get("transcode").map_or(Ok(()), |f| Err(raise(f)))
    }
    fn find_ffmpeg(&self) -> Option<String> {
        self.call(json!(["find_ffmpeg"]));
        let mut f = self.finds.borrow_mut();
        let v = if f.len() > 1 { f.remove(0) } else { f[0].clone() };
        v.as_str().map(str::to_string)
    }
    fn find_ffprobe(&self) -> Option<String> {
        match self.case.get("ffprobe") {
            Some(v) => v.as_str().map(str::to_string),
            None => Some("/bin/ffprobe".into()),
        }
    }
    fn run_ffprobe(&self, cmd: &[String]) -> Result<(i32, String, String), PyError> {
        self.call(json!(["ffprobe", cmd]));
        let spec = if self.case.get("probes").is_some() { self.probes.borrow_mut().remove(0) } else { self.case.clone() };
        let text = |k: &str| spec[k].as_str().unwrap_or("").to_string();
        Ok((spec["returncode"].as_i64().unwrap_or(0) as i32, text("out"), text("err")))
    }
    fn run_ffmpeg(&self, cmd: &[String], duration: f64, label: &str) -> Result<(), PyError> {
        self.call(json!(["run_ffmpeg", cmd, duration, label]));
        match self.case["faults"].get("ffmpeg") {
            Some(f) if f.get("label").and_then(Value::as_str).unwrap_or(label) == label => Err(raise(f)),
            _ => Ok(()),
        }
    }
    fn output_size(&self, _path: &Path) -> Option<u64> {
        match self.case.get("size") {
            None => Some(1),
            Some(v) => v.as_u64(),
        }
    }
}

fn outcome(r: Result<Value, PyError>) -> Value {
    match r {
        Ok(v) => json!({"ok": v}),
        Err((class, text)) => {
            let text = if class == "JSONDecodeError" { String::new() } else { text };
            json!({"error": [class, text]})
        }
    }
}

fn compare(label: &str, host: &Host, expected: &Value, skip: &[&str]) {
    let calls = host.calls.borrow();
    let expected: Vec<&Value> = expected.as_array().unwrap().iter().filter(|c| !skip.contains(&c[0].as_str().unwrap())).collect();
    for (i, (g, e)) in calls.iter().zip(&expected).enumerate() {
        assert_eq!(g, *e, "{label}: call {i}");
    }
    assert_eq!(calls.len(), expected.len(), "{label}: number of calls");
}

#[test]
fn ffmpeg_progress_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["ffmpeg"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let duration = case["duration"].as_f64().unwrap();
        let mut got = vec![];
        if case["on_progress"] != false {
            let mut last = -1.0;
            for line in case["stdout"].as_array().unwrap() {
                let (tracked, reported) = ffmpeg_progress_line(line.as_str().unwrap(), duration, &mut last);
                if let Some(f) = tracked {
                    got.push(json!(["set_progress", f]));
                }
                if let Some(f) = reported {
                    got.push(json!(["progress", f]));
                }
            }
        }
        let want: Vec<&Value> = case["calls"].as_array().unwrap().iter().filter(|c| c[0] == "progress" || c[0] == "set_progress").collect();
        assert_eq!(got.iter().collect::<Vec<_>>(), want, "{label}");
        let code = case["returncode"].as_i64().unwrap_or(0) as i32;
        let result = if code == 0 {
            json!({"ok": true})
        } else {
            let lines: Vec<String> = case["stderr"].as_array().unwrap().iter().map(|l| l.as_str().unwrap().trim_end().to_string()).collect();
            let (class, text) = ffmpeg_failure(label, code, &lines);
            json!({"error": [class, text]})
        };
        assert_eq!(result, case["result"], "{label}");
    }
}

#[test]
fn ffprobe_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["probe"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let host = Host::new(case);
        let got = outcome(ffprobe_local(&host, Path::new(case["path"].as_str().unwrap_or("/in/v.mkv"))));
        assert_eq!(got, case["result"], "{label}");
        compare(label, &host, &case["calls"], &[]);
    }
}

#[test]
fn conversion_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["convert"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let host = Host::new(case);
        let got = outcome(convert_to_streamable_mp4(&host, Path::new("/in/v.mkv"), Path::new("/out/v.mp4")));
        compare(label, &host, &case["calls"], &[]);
        assert_eq!(got, case["result"], "{label}");
    }
}

#[test]
fn a_real_process_reports_and_fails() {
    let script = "printf 'out_time_us=500000\\nout_time=00:00:01.000000\\nprogress=end\\n'; echo first >&2; echo '  ' >&2; echo last >&2; exit 3";
    let cmd: Vec<String> = ["sh", "-c", script].map(str::to_string).to_vec();
    let mut reported = vec![];
    let mut tracked = vec![];
    let err = run_ffmpeg_with_progress(&cmd, 2.0, "REMUX", Some(&mut |f| reported.push(f)), &mut |f| tracked.push(f)).unwrap_err();
    assert_eq!(reported, vec![0.25, 0.5, 1.0]);
    assert_eq!(tracked, vec![0.25, 0.5]);
    assert_eq!(err, ("RuntimeError".to_string(), "Local media preparation failed (REMUX): FFmpeg first | last".to_string()));
    let ok: Vec<String> = ["sh", "-c", "echo out_time_us=1000000"].map(str::to_string).to_vec();
    assert_eq!(run_ffmpeg_with_progress(&ok, 0.0, "REMUX", None, &mut |_| panic!("no progress without a reporter")), Ok(()));
}
