//! Replays `local_prepare_cases.json`, recorded from Python's `engines/local_videos.py` (`process` and what it calls) by
//! `tools/parity/gen_local_prepare_vectors.py`.

mod winpath;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use winpath::*;

use ax_db::rusqlite::{types::ValueRef, Connection};
use ax_telegram::local_prepare::*;
use ax_telegram::local_videos::realpath;
use serde_json::{json, Value};

const CASES: &str = include_str!("local_prepare_cases.json");

const FILES: [&str; 3] = ["a.mp4", "b.mkv", "c.mp4"];

fn all() -> Value {
    serde_json::from_str(CASES).unwrap()
}

#[test]
fn ffprobe_answers_read_as_python_reads_them() {
    let c = all();
    for s in c["pure"]["summaries"].as_array().unwrap() {
        let got = summarize_probe(&s["raw"], c["wall"].as_f64().unwrap());
        match (&got, s.get("out")) {
            (Ok(v), Some(want)) => assert_eq!(v, want, "{}", s["raw"]),
            (Err(e), None) => assert_eq!((e.class.as_str(), e.text.as_str()), (s["error"].as_str().unwrap(), s["text"].as_str().unwrap()), "{}", s["raw"]),
            _ => panic!("{}: {got:?} against {s}", s["raw"]),
        }
    }
}

#[test]
fn frame_times_workers_and_relative_paths_are_pythons() {
    let c = all();
    for f in c["pure"]["frame_times"].as_array().unwrap() {
        let want: Vec<f64> = f["times"].as_array().unwrap().iter().map(|t| t.as_f64().unwrap()).collect();
        assert_eq!(frame_times(f["duration"].as_f64().unwrap()), want, "{}", f["duration"]);
    }
    for w in c["pure"]["workers"].as_array().unwrap() {
        let setting = if w["setting"].is_null() { None } else { Some(&w["setting"]) };
        assert_eq!(workers_for(setting), w["workers"].as_i64().unwrap(), "{}", w["setting"]);
    }
    for r in c["pure"]["relpaths"].as_array().unwrap() {
        let got = relpath(Path::new(r["path"].as_str().unwrap()), Path::new(r["start"].as_str().unwrap()));
        assert_eq!(slashes(&got.to_string_lossy()), r["rel"].as_str().unwrap(), "{r}");
    }
}

struct Host<'a> {
    case: &'a Value,
    root: PathBuf,
    calls: Mutex<Vec<Value>>,
    events: Mutex<Vec<Value>>,
    tries: Mutex<HashMap<String, usize>>,
    now: String,
    wall: f64,
}

impl PrepareHost for Host<'_> {
    fn ffmpeg(&self) -> Option<String> {
        (!self.case.get("no_ffmpeg").is_some_and(|v| v == &json!(true))).then(|| "ffmpeg-bin".into())
    }

    fn ffprobe(&self) -> Option<String> {
        (!self.case.get("no_ffprobe").is_some_and(|v| v == &json!(true))).then(|| "ffprobe-bin".into())
    }

    fn run(&self, cmd: &[String], timeout: f64) -> Option<(i32, Vec<u8>)> {
        let base = self.root.to_string_lossy().into_owned();
        let shown: Vec<String> = cmd.iter().map(|c| c.replace(&base, "<base>")).collect();
        self.calls.lock().unwrap().push(json!([shown, timeout]));
        if cmd[0] == "ffprobe-bin" {
            let p = self.case.get("probe").cloned().unwrap_or(json!({}));
            if p.get("raise").is_some() {
                return None;
            }
            let out = match p.get("stdout") {
                Some(s) => s.as_str().unwrap().as_bytes().to_vec(),
                None => serde_json::to_vec(p.get("raw").unwrap_or(&json!(null))).unwrap(),
            };
            let out = if p.get("stdout").is_none() && p.get("raw").is_none() { serde_json::to_vec(&good()).unwrap() } else { out };
            return Some((p.get("code").and_then(Value::as_i64).unwrap_or(0) as i32, out));
        }
        let out = PathBuf::from(cmd.last().unwrap());
        let name = out.file_name().unwrap().to_string_lossy().into_owned();
        let n = {
            let mut tries = self.tries.lock().unwrap();
            let n = tries.entry(name.clone()).or_insert(0);
            *n += 1;
            *n - 1
        };
        let plan = self.case.get("ffmpeg").and_then(|m| m.get(&name)).and_then(Value::as_array).cloned().unwrap_or_default();
        let what = plan.get(n).and_then(Value::as_str).unwrap_or("ok").to_string();
        if what == "raise" {
            return None;
        }
        // a frame's size tells which frame it is (the card picture is one of them)
        let stem = out.file_stem().unwrap().to_string_lossy().into_owned();
        let size = match what.as_str() {
            "ok" => Some(300 + stem[stem.len() - 2..].parse::<usize>().unwrap()),
            "small" => Some(10),
            "edge" => Some(256),
            "failwrite" => Some(300),
            _ => None,
        };
        if let Some(size) = size {
            fs::write(&out, vec![b'j'; size]).unwrap();
        }
        Some((if what == "fail" || what == "failwrite" { 1 } else { 0 }, Vec::new()))
    }

    fn player_cache(&self) -> PathBuf {
        self.root.join("cache")
    }

    fn ensure_preview_assets(&self, channel: i64, message_id: i64) -> bool {
        self.events.lock().unwrap().push(json!(["assets", channel, message_id]));
        self.case.get("assets").and_then(Value::as_bool).unwrap_or(true)
    }

    fn store_thumb(&self, channel: i64, message_id: i64, picture: &[u8]) {
        self.events.lock().unwrap().push(json!(["thumb", channel, message_id, "image/jpeg", 0, 0, picture.len(), "playback-snapshot"]));
    }

    fn now_iso(&self) -> String {
        self.now.clone()
    }

    fn time(&self) -> f64 {
        self.wall
    }

    fn workers_setting(&self) -> Option<Value> {
        self.case.get("workers").cloned()
    }
}

impl SeedHost for Host<'_> {
    fn thumbnail_dir(&self) -> PathBuf {
        self.root.join("thumbs")
    }

    fn frames_meet_min_width(&self, frames: &Path, width: i64) -> bool {
        self.events.lock().unwrap().push(json!(["wide", frames.to_string_lossy(), width]));
        self.case.get("wide").and_then(Value::as_bool).unwrap_or(true)
    }

    fn record_snapshot(&self, video: &Path, fingerprint: &str, snapshot: &Path, metadata: &Value) {
        self.events.lock().unwrap().push(json!(["record", video.to_string_lossy(), fingerprint, snapshot.to_string_lossy(), metadata]));
    }
}

/// The JSON of `GOOD`, the probe a case answers when it names none: the first summary case's raw answer.
fn good() -> Value {
    all()["pure"]["summaries"][0]["raw"].clone()
}

fn cell(v: ValueRef) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(n) => json!(n),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
        ValueRef::Blob(_) => json!("<blob>"),
    }
}

fn sql_of(v: &Value) -> ax_db::rusqlite::types::Value {
    use ax_db::rusqlite::types::Value as S;
    match v {
        Value::Null => S::Null,
        Value::Number(n) => n.as_i64().map(S::Integer).unwrap_or_else(|| S::Real(n.as_f64().unwrap())),
        Value::String(s) => S::Text(s.clone()),
        other => panic!("{other}"),
    }
}

/// The case's folders by their placeholders; a local file's asset folder (named by a hash of its path) by the file's name.
struct Places {
    assets: Vec<(String, String)>,
    folder: String,
    outside: String,
    base: String,
}

impl Places {
    fn local(&self, v: &Value) -> Value {
        match v {
            Value::String(s) => {
                let mut s = s.clone();
                for (k, a) in &self.assets {
                    s = s.replace(k, a);
                }
                json!(posix(&s, &[(&self.folder, "<folder>"), (&self.outside, "<outside>"), (&self.base, "<base>")]))
            }
            Value::Array(items) => Value::Array(items.iter().map(|x| self.local(x)).collect()),
            Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), self.local(x))).collect()),
            other => other.clone(),
        }
    }
}

fn back(v: &Value, folder: &str, outside: &str) -> Value {
    match v {
        Value::String(s) => json!(s.replace("<folder>", folder).replace("<outside>", outside)),
        Value::Array(items) => Value::Array(items.iter().map(|x| back(x, folder, outside)).collect()),
        other => other.clone(),
    }
}

/// The timeouts as numbers, whether Python wrote 45 or 60.0.
fn timeouts_as_floats(calls: &Value) -> Value {
    Value::Array(calls.as_array().unwrap().iter().map(|c| json!([c[0], c[1].as_f64().unwrap()])).collect())
}

/// Every file under `dir`, with its size, in path order.
fn files_under(dir: &Path) -> Vec<(PathBuf, u64)> {
    fn walk(d: &Path, out: &mut Vec<(PathBuf, u64)>) {
        let Ok(entries) = fs::read_dir(d) else { return };
        for e in entries {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, out);
            } else {
                let size = fs::metadata(&p).unwrap().len();
                out.push((p, size));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, &mut out);
    out.sort();
    out
}

#[test]
fn folder_videos_are_prepared_as_python_prepares_them() {
    let c = all();
    let channel = c["local"].as_str().unwrap();
    for case in c["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = realpath(dir.path()).join("case");
        let folder = root.join("photos");
        fs::create_dir_all(&folder).unwrap();
        fs::create_dir_all(root.join("outside")).unwrap();
        for name in FILES {
            fs::write(folder.join(name), b"vvvvv").unwrap();
            fs::write(root.join("outside").join(name), b"vvvvv").unwrap();
        }
        for name in case.get("empty").and_then(Value::as_array).cloned().unwrap_or_default() {
            fs::write(folder.join(name.as_str().unwrap()), b"").unwrap();
        }
        for name in case.get("remove").and_then(Value::as_array).cloned().unwrap_or_default() {
            fs::remove_file(folder.join(name.as_str().unwrap())).unwrap();
        }
        let (folder_text, outside_text) = (folder.to_string_lossy().into_owned(), root.join("outside").to_string_lossy().into_owned());
        let places = Places {
            assets: FILES
                .iter()
                .map(|name| {
                    let frames = ax_db::upgrade::delivery::local_frames_path(&root.join("thumbs"), &folder.join(name));
                    (frames.parent().unwrap().to_string_lossy().into_owned(), format!("<assets:{name}>"))
                })
                .collect(),
            folder: folder_text.clone(),
            outside: outside_text.clone(),
            base: root.to_string_lossy().into_owned(),
        };
        if case.get("stale").is_some() {
            // frames of an earlier file at the same place, big enough to pass for frames
            let stale = root.join("cache").join("preview_frames").join(channel).join("101_v7.frames");
            fs::create_dir_all(&stale).unwrap();
            for i in 1..=36 {
                fs::write(stale.join(format!("frame_{i:02}.jpg")), vec![b's'; 400]).unwrap();
            }
        }
        if case.get("old_assets").is_some() {
            // what an earlier seed of the file left, and a frame it no longer has
            let old = ax_db::upgrade::delivery::local_frames_path(&root.join("thumbs"), &folder.join("a.mp4"));
            fs::create_dir_all(&old).unwrap();
            fs::write(old.join("frame_37.jpg"), vec![b'o'; 50]).unwrap();
        }
        let conn = Connection::open_in_memory().unwrap();
        for sql in c["schema"].as_array().unwrap() {
            conn.execute_batch(sql.as_str().unwrap()).unwrap();
        }
        for table in case["start"].as_array().unwrap() {
            let (name, columns) = (table[0].as_str().unwrap(), table[1].as_array().unwrap());
            let cols: Vec<&str> = columns.iter().map(|x| x.as_str().unwrap()).collect();
            for row in table[2].as_array().unwrap() {
                let row = back(row, &folder_text, &outside_text);
                let values: Vec<_> = row.as_array().unwrap().iter().map(sql_of).collect();
                let marks = vec!["?"; cols.len()].join(",");
                conn.execute(&format!("INSERT INTO {name}({}) VALUES({marks})", cols.join(",")), ax_db::rusqlite::params_from_iter(values)).unwrap();
            }
        }
        let host = Host {
            case,
            root: root.clone(),
            calls: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
            tries: Mutex::new(HashMap::new()),
            now: c["now"].as_str().unwrap().into(),
            wall: c["wall"].as_f64().unwrap(),
        };
        let board = PrepareBoard::new();
        let ops = case.get("ops").cloned().unwrap_or(json!([["process"]]));
        let answers: Vec<Value> = ops
            .as_array()
            .unwrap()
            .iter()
            .map(|op| {
                let answer = if op[0] == "process" {
                    board.process(&conn, &host, channel).map(Value::Object)
                } else {
                    seed(&conn, &host, channel, op[1].as_i64().unwrap()).map(Value::String)
                };
                match answer {
                    Ok(v) => json!({"ok": v}),
                    Err(e) => json!({"error": e.class, "text": e.text}),
                }
            })
            .collect();
        let mut tables = serde_json::Map::new();
        for (table, want) in case["tables"].as_object().unwrap() {
            let cols: Vec<&str> = want["columns"].as_array().unwrap().iter().map(|x| x.as_str().unwrap()).collect();
            let mut st = conn.prepare(&format!("SELECT {} FROM {table} ORDER BY 1,2", cols.join(","))).unwrap();
            let rows: Vec<Value> = st
                .query_map([], |r| Ok(Value::Array((0..cols.len()).map(|i| cell(r.get_ref(i).unwrap())).collect())))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            tables.insert(table.clone(), json!({"columns": cols, "rows": rows}));
        }
        let files: Vec<Value> = ["cache", "thumbs"].iter().flat_map(|top| files_under(&root.join(top))).map(|(p, size)| json!([p.to_string_lossy(), size])).collect();
        let mut files: Vec<Value> = places.local(&json!(files)).as_array().unwrap().clone();
        // in the order of the names shown, which do not hang on the hash
        files.sort_by(|a, b| (a[0].as_str(), a[1].as_u64()).cmp(&(b[0].as_str(), b[1].as_u64())));
        let got = places.local(&json!({"answers": answers, "progress": board.progress(channel), "events": host.events.into_inner().unwrap(),
                                       "tables": tables, "files": files}));
        for key in ["answers", "progress", "events", "files"] {
            assert_eq!(got[key], case[key], "{label:?}: {key}");
        }
        for (table, want) in case["tables"].as_object().unwrap() {
            assert_eq!(got["tables"][table], *want, "{label:?}: {table}");
        }
        let calls = places.local(&json!(host.calls.into_inner().unwrap()));
        assert_eq!(timeouts_as_floats(&calls), timeouts_as_floats(&case["calls"]), "{label:?}: calls");
    }
}
