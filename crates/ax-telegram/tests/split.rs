//! `ax_telegram::split` reads, groups, maps and cuts split videos as Python's `core/split_files.py` does: every case of
//! `split_cases.json`, recorded by `tools/parity/gen_split_files_vectors.py`. The FFmpeg cases run on the same script on both sides
//! (FFprobe's answers, and the parts each FFmpeg run leaves as files of chosen sizes), and give the same commands, parts or error,
//! and files left behind. A last test cuts a real video with the real FFmpeg.

mod winpath;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use winpath::*;

use ax_telegram::media_names::split_part_expected_name;
use ax_telegram::split::{
    discover_telegram_split_groups, map_split_range, recognize_split_volume, size_packed_cut_times, split_video_into_playable_parts, SplitError, SystemTools, ToolOutput,
    ToolRunner,
};
use serde_json::{json, Value};

fn cases() -> Value {
    serde_json::from_str(include_str!("split_cases.json")).unwrap()
}

#[test]
fn volume_names_are_recognized_as_python_does() {
    let all = cases();
    for pair in all["names"].as_array().unwrap() {
        let got = recognize_split_volume(pair[0].as_str().unwrap()).map(|v| json!([v.logical_filename, v.index, v.suffix_width]));
        assert_eq!(got.unwrap_or(Value::Null), pair[1], "{}", pair[0]);
    }
    for e in all["expected"].as_array().unwrap() {
        let got = split_part_expected_name(e[0].as_str().unwrap(), e[1].as_i64().unwrap(), e[2].as_str().unwrap());
        assert_eq!(got, e[3].as_str().unwrap(), "{e}");
    }
}

#[test]
fn groups_are_found_in_a_channel_as_python_finds_them() {
    for c in cases()["inventories"].as_array().unwrap() {
        let got = discover_telegram_split_groups(c["rows"].as_array().unwrap());
        assert_eq!(Value::Array(got), c["groups"], "{}", c["name"]);
    }
}

#[test]
fn ranges_map_to_the_same_volume_bytes() {
    for c in cases()["ranges"].as_array().unwrap() {
        let got = map_split_range(c["parts"].as_array().unwrap(), c["start"].as_i64().unwrap(), c["end"].as_i64().unwrap(), c["total"].as_i64());
        let got = match got {
            Ok(r) => json!({"ranges": r.iter().map(|x| x.to_json()).collect::<Vec<_>>()}),
            Err(e) => json!({"error": e.py_class(), "text": e.to_string()}),
        };
        let mut want = json!({});
        for k in ["ranges", "error", "text"] {
            if let Some(v) = c.get(k) {
                want[k] = v.clone();
            }
        }
        assert_eq!(got, want, "{c}");
    }
}

/// FFmpeg and FFprobe as a case says they answer (the same script as the recorder's).
struct Script {
    case: Value,
    root: PathBuf,
    ffmpeg_calls: Cell<usize>,
    log: RefCell<Vec<Vec<String>>>,
}

impl Script {
    fn new(case: &Value, root: &Path) -> Self {
        Self { case: case.clone(), root: root.to_path_buf(), ffmpeg_calls: Cell::new(0), log: RefCell::new(Vec::new()) }
    }

    fn shown(&self, a: &str) -> String {
        posix(a, &[(&self.root.display().to_string(), "<root>")])
    }
}

impl ToolRunner for Script {
    fn run(&self, args: &[String]) -> std::io::Result<ToolOutput> {
        self.log.borrow_mut().push(args.iter().map(|a| self.shown(a)).collect());
        let has = |flag: &str| args.iter().any(|a| a == flag);
        let out = if args[0] == "ffmpeg" {
            let steps = self.case["ffmpeg"].as_array().unwrap();
            let n = self.ffmpeg_calls.get();
            self.ffmpeg_calls.set(n + 1);
            let step = &steps[n.min(steps.len() - 1)];
            let pattern = args.last().unwrap();
            for (i, size) in step["sizes"].as_array().into_iter().flatten().enumerate() {
                std::fs::File::create(pattern.replace("%05d", &format!("{i:05}"))).unwrap().set_len(size.as_u64().unwrap()).unwrap();
            }
            step.clone()
        } else if has("-show_format") {
            self.case["probe"].clone()
        } else if has("-select_streams") {
            self.case["vprobe"].clone()
        } else {
            self.case["packets"].clone()
        };
        Ok(ToolOutput { code: out["code"].as_i64().unwrap_or(0) as i32, stdout: out["stdout"].as_str().unwrap_or("").into(), stderr: out["stderr"].as_str().unwrap_or("").into() })
    }
}

#[test]
fn packed_cut_times_are_pythons() {
    for c in cases()["packets"].as_array().unwrap() {
        let script = Script::new(
            &json!({"vprobe": {"stdout": c["vprobe"], "code": c.get("vprobe_code").cloned().unwrap_or(json!(0))}, "packets": {"stdout": c["packets"]}}),
            Path::new("/nowhere"),
        );
        let cuts = size_packed_cut_times(&script, "ffprobe", Path::new("in.mkv"), c["target"].as_f64().unwrap());
        assert_eq!(json!({"cuts": cuts, "runs": script.log.borrow().len()}), json!({"cuts": c["cuts"], "runs": c["runs"]}), "{}", c["name"]);
    }
}

fn left_behind(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(root).unwrap().display().to_string();
            if p.is_dir() {
                out.push(format!("{rel}/"));
                stack.push(p);
            } else {
                out.push(format!("{rel} {}", std::fs::metadata(&p).unwrap().len()));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn videos_are_cut_with_the_same_commands_parts_and_errors() {
    for c in cases()["splits"].as_array().unwrap() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let script = Script::new(c, root);
        let source = root.join("in").join(c["source"].as_str().unwrap_or("absent.mkv"));
        std::fs::create_dir(root.join("in")).unwrap();
        if let Some(size) = c["size"].as_u64().filter(|_| c["source"].is_string()) {
            std::fs::File::create(&source).unwrap().set_len(size).unwrap();
        }
        let got = split_video_into_playable_parts(&script, &source, &root.join("out"), c["limit"].as_i64().unwrap(), c["logical"].as_str(), Some("ffmpeg"), Some("ffprobe"));
        let answer = match got {
            Ok(set) => json!({
                "logical_filename": set.logical_filename, "total_size": set.total_size,
                "volumes": set.volumes.iter().map(|v| json!([v.index, script.shown(&v.path.display().to_string()), v.size])).collect::<Vec<_>>(),
            }),
            Err(e) => json!({"error": e.py_class(), "text": script.shown(&e.to_string())}),
        };
        let name = c["name"].as_str().unwrap();
        assert_eq!(answer, c["answer"], "{name}");
        assert_eq!(json!(*script.log.borrow()), c["commands"], "{name}");
        let mut left: Vec<String> = left_behind(root).iter().map(|l| slashes(l)).collect();
        left.sort();
        assert_eq!(json!(left), c["left"], "{name}");
    }
}

#[test]
fn finding_ffmpeg_is_the_callers() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("a.mkv");
    std::fs::write(&source, b"x").unwrap();
    for (ffmpeg, ffprobe) in [(None, Some("ffprobe")), (Some("ffmpeg"), None), (Some(""), Some("ffprobe"))] {
        let e = split_video_into_playable_parts(&SystemTools, &source, tmp.path(), 10, None, ffmpeg, ffprobe).unwrap_err();
        assert!(matches!(e, SplitError::Invalid(ref t) if t == "FFmpeg is required for playable-part splitting but was not found"), "{e}");
    }
}

/// The real FFmpeg (on the Linux runners, where CI installs it): a test video cut into parts under the limit, each playable alone.
#[cfg(unix)]
#[test]
fn a_real_video_is_cut_into_playable_parts_under_the_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("Clip.mp4");
    let made = std::process::Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=25", "-f", "lavfi", "-i", "sine=frequency=440"])
        .args(["-t", "12", "-c:v", "libx264", "-g", "25", "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest"])
        .arg(&source)
        .status()
        .expect("ffmpeg is installed on the Linux runners");
    assert!(made.success());
    let size = std::fs::metadata(&source).unwrap().len() as i64;
    let limit = size / 3;
    let set = split_video_into_playable_parts(&SystemTools, &source, &tmp.path().join("parts"), limit, None, Some("ffmpeg"), Some("ffprobe")).unwrap();
    assert!(set.volumes.len() >= 3, "{set:?}");
    for (i, v) in set.volumes.iter().enumerate() {
        assert_eq!(v.path.file_name().unwrap().to_str().unwrap(), format!("Clip.part{:02}.mp4", i + 1));
        assert!(v.size <= limit && v.size > 0, "{v:?}");
        let probe = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"])
            .arg(&v.path)
            .output()
            .unwrap();
        let duration: f64 = String::from_utf8_lossy(&probe.stdout).trim().parse().unwrap();
        assert!(duration > 0.5, "part {} plays for {duration}s", i + 1);
    }
    assert_eq!(std::fs::metadata(&source).unwrap().len() as i64, size, "the source is not changed");
}
