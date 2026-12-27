//! Replays `smart_thumbnail_cases.json` (recorded from Python by `tools/parity/gen_smart_thumbnail_vectors.py`): the direct MP4
//! snapshot run, its cached index, its in-memory decode and its GOP retry, over the same video, stand-ins and folders.

mod winpath;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use winpath::*;

use ax_telegram::mp4_index::{parse_visual_config, Index, RangeError, RangeSource};
use ax_telegram::smart_thumbnail::{smart_thumbnail, smart_thumbnail_once, Finished, SmartHost, SmartOptions};
use ax_telegram::thumbnail_capture::PyError;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const CASES: &str = include_str!("smart_thumbnail_cases.json");

fn hex(text: &str) -> Vec<u8> {
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap()).collect()
}

fn digest(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// The calls and events seen, the decodes and reads so far, and the bytes and reads served.
type Log = (Vec<Value>, Vec<Value>, usize, usize, u64, u64);

struct Host {
    case: Value,
    blob: Vec<u8>,
    base: String,
    seg: i64,
    log: Mutex<Log>,
    clock: Mutex<u64>,
    posters: Mutex<Vec<Value>>,
}

impl Host {
    fn norm(&self, text: &str) -> String {
        posix(text, &[(&self.base, "<tmp>")])
    }
    fn event(&self, v: Value) {
        self.log.lock().unwrap().1.push(v);
    }
}

impl RangeSource for Host {
    fn size(&self) -> i64 {
        self.blob.len() as i64
    }
    fn get_range(&self, offset: u64, length: u64) -> Result<Vec<u8>, RangeError> {
        let mut log = self.log.lock().unwrap();
        let n = log.3;
        log.3 += 1;
        log.0.push(json!(["range", offset, length]));
        if let Some(fault) = self.case["range_fault"][n.to_string()].as_str() {
            if fault == "flood" {
                return Err(RangeError { flood: true, class: "TelegramRangeFloodError".into(), text: "FLOOD_WAIT_30".into() });
            }
            let (class, text) = fault.split_once(':').unwrap();
            return Err(RangeError { flood: false, class: class.into(), text: text.into() });
        }
        let start = (offset as usize).min(self.blob.len());
        let end = (start + length as usize).min(self.blob.len());
        log.4 += (end - start) as u64;
        log.5 += 1;
        Ok(self.blob[start..end].to_vec())
    }
    fn print(&self, line: &str) {
        self.write(line, "\n");
    }
}

impl SmartHost for Host {
    type Image = String;
    fn cache_key(&self) -> Option<Vec<i64>> {
        match self.case["cache"].get("key") {
            None => Some(vec![7, 9]),
            Some(Value::Null) => None,
            Some(v) => Some(v.as_array().unwrap().iter().map(|x| x.as_i64().unwrap()).collect()),
        }
    }
    fn read_manifest(&self, channel: i64, message: i64, size: i64) -> Option<Value> {
        self.event(json!(["manifest", channel, message, size]));
        Some(self.case["manifest_value"].clone()).filter(|v| !v.is_null())
    }
    fn load_segment(&self, _c: i64, _m: i64, _size: i64, segment: i64, segment_size: i64) -> Option<Vec<u8>> {
        self.event(json!(["segment", segment, segment_size]));
        let rel = segment - self.case["first_segment"].as_i64().unwrap_or(0);
        if self.case["cache"]["missing"].as_i64() == Some(rel) {
            return None;
        }
        let start = ((segment * segment_size) as usize).min(self.blob.len());
        let end = (((segment + 1) * segment_size) as usize).min(self.blob.len());
        let data = self.blob[start..end].to_vec();
        if self.case["cache"]["short"].as_i64() == Some(rel) {
            return Some(data[..10.min(data.len())].to_vec());
        }
        Some(data)
    }
    fn segment_size(&self) -> i64 {
        self.seg
    }
    fn persist_index(&self, index: &Index, moov: &[u8], moov_offset: u64) {
        self.event(json!(["persist", self.cache_key(), moov.len(), moov_offset, index.sizes.len()]));
    }
    fn ffmpeg(&self) -> Option<String> {
        if self.case["no_ffmpeg"] == true {
            None
        } else {
            Some("ffmpeg-bin".into())
        }
    }
    fn decode_run(&self, cmd: &[String], input: &[u8], timeout: u64) -> Result<Option<Finished>, PyError> {
        let n = {
            let mut log = self.log.lock().unwrap();
            let n = log.2;
            log.2 += 1;
            log.0.push(json!(["decode", cmd, &digest(input)[..12], timeout]));
            n
        };
        let fault = self.case["decode"][n.to_string()].as_str().unwrap_or("");
        if fault == "timeout" {
            return Ok(None);
        }
        if let Some(rest) = fault.strip_prefix("fail") {
            let text = rest.strip_prefix(':').unwrap_or("decode error\n");
            return Ok(Some((1, vec![], text.as_bytes().to_vec())));
        }
        if fault == "empty" {
            return Ok(Some((0, vec![], vec![])));
        }
        if fault == "badjpeg" {
            return Ok(Some((0, b"XXXX".to_vec(), vec![])));
        }
        let vf = &cmd[cmd.iter().position(|c| c == "-vf").unwrap() + 1];
        let rank = vf.split(')').next().unwrap().rsplit(',').next().unwrap();
        let collapse = self.case["collapse"].as_u64().unwrap_or(0) as usize;
        let name = if n < collapse { "same".to_string() } else { format!("{}r{rank}", &digest(input)[..8]) };
        Ok(Some((0, format!("IMG:{name}").into_bytes(), vec![])))
    }
    fn open_jpeg(&self, data: &[u8]) -> Result<String, PyError> {
        data.strip_prefix(b"IMG:")
            .map(|n| String::from_utf8_lossy(n).into_owned())
            .ok_or_else(|| ("OSError".into(), "cannot identify image file".into()))
    }
    fn save_jpeg(&self, image: &String, path: &Path, quality: i64) -> Result<(), PyError> {
        fs::write(path, format!("IMG:{image}:q{quality}")).map_err(|e| ("OSError".into(), e.to_string()))
    }
    fn poster(&self, image: &String) -> Option<Result<bool, PyError>> {
        self.case.get("poster")?;
        let answer = {
            let mut p = self.posters.lock().unwrap();
            if p.is_empty() {
                json!(true)
            } else {
                p.remove(0)
            }
        };
        self.event(json!(["poster", image]));
        Some(if answer == "raise" { Err(("ValueError".into(), "poster gone".into())) } else { Ok(answer != false) })
    }
    fn progress(&self, done: usize, total: usize) -> Option<()> {
        if self.case["progress"] != true {
            return None;
        }
        self.event(json!(["progress", done, total]));
        Some(())
    }
    fn write(&self, text: &str, end: &str) {
        self.event(json!(["print", self.norm(text), end]));
    }
    fn perf_counter(&self) -> f64 {
        let mut c = self.clock.lock().unwrap();
        *c += 1;
        *c as f64 * 0.25
    }
    fn bytes_received(&self) -> u64 {
        self.log.lock().unwrap().4
    }
    fn rpc_requests(&self) -> u64 {
        self.log.lock().unwrap().5
    }
    fn diversity(&self, frames_dir: &Path) -> (usize, usize) {
        let mut seen = Vec::new();
        let mut count = 0;
        if let Ok(entries) = fs::read_dir(frames_dir) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with("frame_") && name.ends_with(".jpg") && e.path().is_file() {
                    count += 1;
                    let data = fs::read(e.path()).unwrap();
                    if !seen.contains(&data) {
                        seen.push(data);
                    }
                }
            }
        }
        (count, seen.len())
    }
}

fn walk(dir: &Path, files: &mut Vec<PathBuf>, dirs: &mut Vec<PathBuf>) {
    for e in fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            dirs.push(p.clone());
            walk(&p, files, dirs);
        } else {
            files.push(p);
        }
    }
}

#[test]
fn smart_thumbnail_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let seg = all["segment_size"].as_i64().unwrap();
    let cases = all["cases"].as_array().unwrap();
    assert!(cases.len() >= 55);
    for case in cases {
        let label = case["label"].as_str().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let (out_dir, frames_dir) = (base.join("out"), base.join("frames"));
        fs::create_dir(&out_dir).unwrap();
        if let Some(old) = case["old"].as_array() {
            fs::create_dir(&frames_dir).unwrap();
            for name in old {
                fs::write(frames_dir.join(name.as_str().unwrap()), b"old").unwrap();
            }
        }
        let output = out_dir.join(case["output"].as_str().unwrap_or("thumb.jpg"));
        if case["stale_retry"] == true {
            fs::create_dir(base.join("frames.gop-retry")).unwrap();
            fs::write(base.join("frames.gop-retry").join("frame_01.jpg"), b"stale").unwrap();
            fs::write(base.join("frames.gop-retry").join("frame_99.jpg"), b"stale 99").unwrap();
            fs::write(out_dir.join("thumb.gop-retry.jpg"), b"stale").unwrap();
        }
        let host = Host {
            case: case.clone(),
            blob: hex(case["blob"].as_str().unwrap()),
            base: base.display().to_string(),
            seg,
            log: Mutex::new((vec![], vec![], 0, 0, 0, 0)),
            clock: Mutex::new(0),
            posters: Mutex::new(case["poster"].as_array().cloned().unwrap_or_default()),
        };
        let opts = SmartOptions {
            output: &output,
            frames_dir: if case["frames_dir"] == false { None } else { Some(&frames_dir) },
            keyframe_only: case["keyframe_only"].as_bool(),
            worker_count: Some(1),
            frame_width: case["width"].as_i64(),
            frame_quality: case["quality"].as_i64(),
        };
        let quiet = case["quiet"] == true;
        let got = if case["prepared"] == true {
            let blob = &host.blob;
            let at = blob.windows(4).position(|w| w == b"moov").unwrap() - 4;
            let len = u32::from_be_bytes(blob[at..at + 4].try_into().unwrap()) as usize;
            let moov = blob[at..at + len].to_vec();
            let index = parse_visual_config(&moov).unwrap().unwrap();
            smart_thumbnail_once(&host, &opts, Some((index, moov)), quiet)
        } else if quiet {
            smart_thumbnail_once(&host, &opts, None, true)
        } else {
            smart_thumbnail(&host, &opts)
        };
        match &got {
            Ok(ok) => assert_eq!(Some(*ok), case["ok"].as_bool(), "{label}: {got:?}"),
            Err((class, text)) => {
                assert_eq!(Some(class.as_str()), case["error"].as_str(), "{label}: {text}");
                assert_eq!(&host.norm(text), case["text"].as_str().unwrap(), "{label}");
            }
        }
        let log = host.log.lock().unwrap();
        assert_eq!(Value::Array(log.0.clone()), case["calls"], "{label}: calls");
        let events = case["events"].as_array().unwrap();
        for (i, (g, w)) in log.1.iter().zip(events).enumerate() {
            assert_eq!(g, w, "{label}: event {i}");
        }
        assert_eq!(log.1.len(), events.len(), "{label}: events");
        let (mut files, mut dirs) = (vec![], vec![]);
        walk(base, &mut files, &mut dirs);
        let mut files: Vec<Value> = files
            .iter()
            .map(|p| json!([host.norm(&p.display().to_string()), fs::read(p).unwrap().iter().map(|&b| b as char).collect::<String>()]))
            .collect();
        files.sort_by_key(|v| v[0].as_str().unwrap().to_string());
        let mut dirs: Vec<String> = dirs.iter().map(|p| host.norm(&p.display().to_string())).collect();
        dirs.sort();
        assert_eq!(Value::Array(files), case["files"], "{label}: files");
        assert_eq!(json!(dirs), case["dirs"], "{label}: dirs");
    }
}

#[test]
fn two_workers_give_the_same_frames() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let case = all["cases"].as_array().unwrap().iter().find(|c| c["label"] == "plain, index at the end").unwrap().clone();
    let tmp = tempfile::tempdir().unwrap();
    let (output, frames) = (tmp.path().join("thumb.jpg"), tmp.path().join("frames"));
    let host = Host {
        blob: hex(case["blob"].as_str().unwrap()),
        case,
        base: tmp.path().display().to_string(),
        seg: all["segment_size"].as_i64().unwrap(),
        log: Mutex::new((vec![], vec![], 0, 0, 0, 0)),
        clock: Mutex::new(0),
        posters: Mutex::new(vec![]),
    };
    // no count is two, as in Python (`int(worker_count or 2)`)
    let opts = SmartOptions { output: &output, frames_dir: Some(&frames), keyframe_only: None, worker_count: Some(0), frame_width: None, frame_quality: None };
    assert_eq!(smart_thumbnail(&host, &opts), Ok(true));
    let said = json!(["print", "36 targets -> up to 2 concurrent keyframe fetch/decode workers", "\n"]);
    assert!(host.log.lock().unwrap().1.contains(&said));
    let mut names: Vec<_> = fs::read_dir(&frames).unwrap().flatten().map(|e| e.file_name()).collect();
    names.sort();
    assert_eq!(names.len(), 36);
    assert!(fs::read(&output).unwrap().starts_with(b"IMG:"));
}
