//! `ax_telegram::optimize` encodes a too-large video as Python's `core/size_optimizer.py` does: every case of `optimize_cases.json`,
//! recorded by `tools/parity/gen_size_optimizer_vectors.py`. The progress lines arrive at the same clock readings, and each pass's
//! FFmpeg is answered from the same script, so the reports, commands, answers and files left behind are compared. A last test
//! compresses a real video with the real FFmpeg.

mod winpath;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use winpath::*;

use ax_telegram::optimize::{optimize_for_limit, EncodeOutcome, Encoder, FfmpegEncoder, ProgressMeter, SourceFacts};
use serde_json::{json, Value};

fn cases() -> Value {
    serde_json::from_str(include_str!("optimize_cases.json")).unwrap()
}

#[test]
fn progress_is_reported_as_python_reports_it() {
    for c in cases()["progress"].as_array().unwrap() {
        let mut meter = ProgressMeter::new(c["duration"].as_f64().unwrap(), "Compressing x", c["start"].as_f64().unwrap());
        let got: Vec<String> = c["lines"].as_array().unwrap().iter().filter_map(|l| meter.line(l[0].as_str().unwrap(), l[1].as_f64().unwrap())).collect();
        assert_eq!(json!(got), c["reports"], "{}", c["name"]);
    }
}

/// FFmpeg as a case's passes say it answers.
struct Script {
    passes: RefCell<Vec<Value>>,
    runs: RefCell<Vec<Value>>,
    root: PathBuf,
}

impl Script {
    fn shown(&self, a: &str) -> String {
        posix(a, &[(&self.root.display().to_string(), "<root>")])
    }
}

impl Encoder for Script {
    async fn encode(&self, cmd: &[String], duration: f64, label: &str, _report: &mut dyn FnMut(String)) -> std::io::Result<EncodeOutcome> {
        let step = self.passes.borrow_mut().remove(0);
        self.runs.borrow_mut().push(json!({"cmd": cmd.iter().map(|a| self.shown(a)).collect::<Vec<_>>(), "duration": duration, "label": label}));
        if let Some(size) = step["size"].as_u64() {
            std::fs::File::create(cmd.last().unwrap()).unwrap().set_len(size).unwrap();
        }
        Ok(EncodeOutcome { code: step["code"].as_i64().unwrap_or(0) as i32, stderr: step["stderr"].as_str().unwrap_or("").into() })
    }
}

fn files(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for dir in ["in", "out"] {
        let Ok(entries) = std::fs::read_dir(root.join(dir)) else { continue };
        for e in entries.flatten() {
            out.push(format!("{dir}/{} {}", e.file_name().to_string_lossy(), e.metadata().unwrap().len()));
        }
    }
    out.sort();
    out
}

#[tokio::test]
async fn passes_commands_answers_and_files_are_pythons() {
    for c in cases()["optimize"].as_array().unwrap() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let src = root.join("in").join(c["source"].as_str().unwrap());
        std::fs::create_dir(root.join("in")).unwrap();
        std::fs::File::create(&src).unwrap().set_len(c["size"].as_u64().unwrap()).unwrap();
        let out_dir = root.join("out");
        for n in c["existing"].as_array().into_iter().flatten() {
            std::fs::create_dir_all(&out_dir).unwrap();
            std::fs::write(out_dir.join(n.as_str().unwrap()), b"old").unwrap();
        }
        let m = &c["meta"];
        let num = |k: &str| m.get(k).and_then(Value::as_f64).filter(|v| *v != 0.0).unwrap_or(0.0);
        let facts = SourceFacts {
            width: m["width"].as_i64(),
            height: m["height"].as_i64(),
            fps: num("fps"),
            duration: num("duration"),
            bitrate: if num("bitrate") != 0.0 { num("bitrate") } else { num("bit_rate") },
        };
        let script = Script { passes: RefCell::new(c["passes"].as_array().unwrap().clone()), runs: RefCell::new(Vec::new()), root: root.to_path_buf() };
        let mut reports = Vec::new();
        let got = optimize_for_limit(&script, "ffmpeg", &src, &out_dir, c["limit"].as_i64().unwrap(), &facts, c["encoder"].as_str().unwrap(), &mut |t| reports.push(t)).await;
        let answer = match got {
            Ok((path, info)) => json!({"path": script.shown(&path.display().to_string()), "info": info}),
            Err(e) => json!({"error": e.to_string()}),
        };
        let name = c["name"].as_str().unwrap();
        assert_eq!(answer, c["answer"], "{name}");
        assert_eq!(json!(*script.runs.borrow()), c["runs"], "{name}");
        assert_eq!(json!(reports), c["reports"], "{name}");
        assert_eq!(json!(files(root)), c["left"], "{name}");
    }
}

/// The real FFmpeg (installed on the Linux runners): a test video compressed under a third of its size, with progress reported.
#[cfg(unix)]
#[tokio::test]
async fn a_real_video_is_compressed_under_the_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("Clip.mkv");
    let made = std::process::Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=25", "-t", "8", "-c:v", "libx264", "-qp", "0", "-preset", "ultrafast"])
        .arg(&src)
        .status()
        .expect("ffmpeg is installed on the Linux runners");
    assert!(made.success());
    let size = std::fs::metadata(&src).unwrap().len() as i64;
    let limit = size / 3;
    let facts = SourceFacts { width: Some(1280), height: Some(720), fps: 25.0, duration: 8.0, bitrate: 0.0 };
    let mut reports = Vec::new();
    let (out, info) = optimize_for_limit(&FfmpegEncoder, "ffmpeg", &src, &tmp.path().join("out"), limit, &facts, "libx264", &mut |t| reports.push(t))
        .await
        .unwrap();
    assert_eq!(out.file_name().unwrap().to_str().unwrap(), format!("Clip.telegram_opt_{}.mp4", info["attempts"]));
    assert!(std::fs::metadata(&out).unwrap().len() as i64 <= limit, "{info}");
    assert!(reports[0].starts_with("Compressing Clip.mkv: pass 1/4 using libx264 at ~"), "{reports:?}");
    assert_eq!(std::fs::metadata(&src).unwrap().len() as i64, size, "the source is kept");
}
