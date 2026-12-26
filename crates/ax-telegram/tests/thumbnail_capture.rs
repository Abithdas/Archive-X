//! The thumbnail engine's FFmpeg side replays what Python's did (`tools/parity/gen_thumbnail_capture_vectors.py`).

use std::fmt;
use std::path::Path;
use std::sync::Mutex;

use ax_telegram::send_retry::Fault;
use ax_telegram::thumbnail_capture::*;
use serde_json::{json, Value};

fn cases() -> Value {
    serde_json::from_str(include_str!("thumbnail_capture_cases.json")).unwrap()
}

fn unhex(v: &Value) -> Vec<u8> {
    let t = v.as_str().unwrap_or("");
    (0..t.len()).step_by(2).map(|i| u8::from_str_radix(&t[i..i + 2], 16).unwrap()).collect()
}

fn err_json(e: &PyError) -> Value {
    json!({"error": e.0, "text": e.1})
}

/// NaN and infinity as the cases write them.
fn float_text(f: f64) -> Value {
    if f.is_nan() {
        json!("nan")
    } else if f.is_infinite() {
        json!(if f > 0.0 { "inf" } else { "-inf" })
    } else {
        json!(f)
    }
}

#[test]
fn probes_are_read_as_python_reads_them() {
    let c = cases();
    let url = c["url"].as_str().unwrap();
    for p in c["probes"].as_array().unwrap() {
        let code = p["code"].as_i64().unwrap() as i32;
        let got = match remote_video_metadata(code, &unhex(&p["stdout"]), &unhex(&p["stderr"])) {
            Ok(m) => json!({"ok": {"width": m.width, "height": m.height, "codec": m.codec, "fps": float_text(m.fps), "duration": float_text(m.duration),
                                   "start_time": float_text(m.start_time), "format_name": m.format_name}}),
            Err(e) => err_json(&e),
        };
        let mut want = p.clone();
        want.as_object_mut().unwrap().retain(|k, _| k == "ok" || k == "error" || k == "text");
        assert_eq!(got, want, "{p}");
        assert_eq!(json!([[probe_command("ffprobe-bin", url), PROBE_TIMEOUT]]), p["calls"], "{p}");
    }
}

#[test]
fn captures_run_pythons_commands_and_answer_as_python() {
    let c = cases();
    let url = c["url"].as_str().unwrap();
    for k in c["captures"].as_array().unwrap() {
        let target = k["target"].as_f64().unwrap();
        let capture = Capture {
            ffmpeg: "ffmpeg-bin",
            url,
            target,
            tw: k["tw"].as_i64().unwrap(),
            th: k["th"].as_i64().unwrap(),
            output: Path::new("<output>"),
            quality: k.get("quality").and_then(Value::as_i64).unwrap_or(90),
            qscale: k.get("qscale").and_then(Value::as_str),
        };
        let fast = k["fast"].as_bool().unwrap();
        let cmd = if fast {
            fast_capture_command(&capture)
        } else {
            exact_capture_command(&capture, k.get("seek_timestamp").and_then(Value::as_bool).unwrap_or(false), k.get("input_format").and_then(Value::as_str))
        };
        assert_eq!(json!([[cmd, CAPTURE_TIMEOUT]]), k["calls"], "{k}");
        let run = if k.get("timeout").is_some() {
            Run::Timeout
        } else {
            let size = if k.get("nofile").is_some() {
                None
            } else if k.get("empty").is_some() {
                Some(0)
            } else {
                Some(4)
            };
            Run::Done { code: k.get("code").and_then(Value::as_i64).unwrap_or(0) as i32, stderr: unhex(&k["stderr"]), output_size: size }
        };
        let got = if fast { fast_capture_result(target, &run) } else { exact_capture_result(&cmd, &run) };
        let got = match got {
            Ok(()) => json!({"ok": if fast { json!("<output>") } else { Value::Null }}),
            Err(e) => err_json(&e),
        };
        let mut want = k.clone();
        want.as_object_mut().unwrap().retain(|k, _| k == "ok" || k == "error" || k == "text");
        assert_eq!(got, want, "{k}");
    }
}

#[test]
fn the_representative_still_is_pythons() {
    let c = cases();
    let url = c["url"].as_str().unwrap();
    for s in c["stills"].as_array().unwrap() {
        let target = single_still_target(s["target"].as_f64(), s["duration"].as_f64().unwrap());
        let cmd = single_still_command("ffmpeg-bin", url, target, Path::new("<output>"));
        assert_eq!(json!([[cmd, STILL_TIMEOUT]]), s["calls"], "{s}");
        let code = s.get("code").and_then(Value::as_i64).unwrap_or(0) as i32;
        let size = if code != 0 {
            None
        } else if let Some(n) = s.get("size").and_then(Value::as_u64) {
            Some(n)
        } else if s.get("small").is_some() {
            Some(100)
        } else {
            Some(100_000)
        };
        let run = if s.get("timeout").is_some() { Run::Timeout } else { Run::Done { code, stderr: unhex(&s["stderr"]), output_size: size } };
        let got = match single_still_result(&cmd, &run) {
            Ok(()) => json!({"ok": "<output>"}),
            Err(e) => err_json(&e),
        };
        let mut want = s.clone();
        want.as_object_mut().unwrap().retain(|k, _| k == "ok" || k == "error" || k == "text");
        assert_eq!(got, want, "{s}");
    }
}

#[derive(Debug)]
struct DeleteFault {
    seconds: i64,
    text: String,
}

impl fmt::Display for DeleteFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl Fault for DeleteFault {
    fn seconds(&self) -> i64 {
        self.seconds
    }
}

struct Client {
    faults: Vec<String>,
    events: Mutex<Vec<Value>>,
}

impl DeleteHost for Client {
    type Error = DeleteFault;
    async fn delete(&self, ids: &[i64]) -> Result<(), DeleteFault> {
        let mut events = self.events.lock().unwrap();
        events.push(json!(["delete", ids]));
        let tries = events.iter().filter(|e| e[0] == "delete").count();
        match self.faults.get(tries - 1) {
            None => Ok(()),
            Some(spec) => {
                let (kind, value) = spec.split_once(':').unwrap();
                Err(if kind == "text" {
                    DeleteFault { seconds: 0, text: value.into() }
                } else {
                    DeleteFault { seconds: value.parse().unwrap(), text: "A wait is required".into() }
                })
            }
        }
    }
    fn print(&self, line: &str) {
        self.events.lock().unwrap().push(json!(["print", line]));
    }
    async fn sleep(&self, seconds: i64) {
        self.events.lock().unwrap().push(json!(["sleep", seconds]));
    }
}

#[tokio::test]
async fn deletes_wait_out_floods_as_python_does() {
    let c = cases();
    for d in c["deletes"].as_array().unwrap() {
        let client = Client { faults: d["faults"].as_array().unwrap().iter().map(|f| f.as_str().unwrap().to_string()).collect(), events: Mutex::new(Vec::new()) };
        let got = match delete_messages(&client, &[5, 6]).await {
            Ok(()) => json!({"ok": null}),
            Err(e) => json!({"error": "Fault", "text": e.text}),
        };
        let mut want = d.clone();
        want.as_object_mut().unwrap().retain(|k, _| k == "ok" || k == "error" || k == "text");
        assert_eq!(got, want, "{d}");
        assert_eq!(Value::Array(client.events.into_inner().unwrap()), d["events"], "{d}");
    }
}

#[test]
fn capture_helpers_are_pythons() {
    assert_eq!(qscale_for(94, None), "2");
    assert_eq!(qscale_for(93, None), "3");
    assert_eq!(qscale_for(90, None), "3");
    assert_eq!(qscale_for(89, None), "5");
    assert_eq!(qscale_for(100, Some("")), "2");
    assert_eq!(qscale_for(10, Some("9")), "9");
    assert_eq!(fast_capture_timeout(-1.0), "FFmpeg timeout at 0.00s");
    assert_eq!(failure_text(b"  \n", "FFmpeg", -9), "FFmpeg exited with code -9");
}
