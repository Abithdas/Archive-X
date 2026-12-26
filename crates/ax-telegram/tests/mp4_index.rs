//! Replays `mp4_index_cases.json`, recorded from Python's `media_manager/mm_thumbnail_engine.py` (its MP4 index reader) by
//! `tools/parity/gen_mp4_index_vectors.py`.

use std::cell::RefCell;
use std::collections::HashMap;

use ax_telegram::mp4_index::*;
use serde_json::{json, Value};

const CASES: &str = include_str!("mp4_index_cases.json");

fn all() -> Value {
    serde_json::from_str(CASES).unwrap()
}

fn unhex(v: &Value) -> Vec<u8> {
    let s = v.as_str().unwrap();
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

fn box_json(b: &Box4) -> Value {
    json!([hex(&b.0), b.1, b.2, b.3])
}

fn err_json(e: &Mp4Error) -> Value {
    let mut v = json!({"error": e.class, "text": e.text});
    if e.class == "MoovNotFoundError" {
        v["definitive"] = json!(e.definitive);
    }
    v
}

#[test]
fn boxes_windows_and_names_are_pythons() {
    let c = all();
    for b in c["boxes"].as_array().unwrap() {
        let data = unhex(&b["data"]);
        let got: Vec<Value> = boxes(&data, b["start"].as_u64().unwrap() as usize, b["end"].as_u64().map(|e| e as usize)).iter().map(box_json).collect();
        assert_eq!(json!(got), b["ok"], "{b}");
    }
    for w in c["windows"].as_array().unwrap() {
        let got = find_moov_from_window(&unhex(&w["window"]), w["base"].as_u64().unwrap(), w["total"].as_u64().unwrap());
        assert_eq!(got.map(|(a, b)| json!([a, b])).unwrap_or(Value::Null), w["ok"], "{w}");
    }
    for p in c["plausible"].as_array().unwrap() {
        assert_eq!(plausible_box_type(&unhex(&p["type"])), p["ok"].as_bool().unwrap(), "{p}");
    }
}

#[test]
fn sample_indexes_are_pythons() {
    let c = all();
    for v in c["visual"].as_array().unwrap() {
        let got = match parse_visual_config(&unhex(&v["moov"])) {
            Ok(index) => json!({"ok": index.map(|i| i.to_json())}),
            Err(e) => err_json(&e),
        };
        let mut want = v.clone();
        want.as_object_mut().unwrap().retain(|k, _| k != "label" && k != "moov");
        assert_eq!(got, want, "{}", v["label"]);
    }
}

fn units(v: Vec<Vec<u8>>) -> Value {
    json!(v.iter().map(|u| hex(u)).collect::<Vec<_>>())
}

#[test]
fn parameter_sets_and_annexb_are_pythons() {
    let c = all();
    for a in c["avcc"].as_array().unwrap() {
        assert_eq!(units(avcc_parameter_sets(&unhex(&a["config"]))), a["ok"], "{a}");
    }
    for a in c["hvcc"].as_array().unwrap() {
        assert_eq!(units(hvcc_parameter_sets(&unhex(&a["config"]))), a["ok"], "{a}");
    }
    for a in c["annexb"].as_array().unwrap() {
        let got = match sample_to_annexb(&unhex(&a["sample"]), a["nal_length_size"].as_u64().unwrap() as usize) {
            Ok(out) => json!({"ok": hex(&out)}),
            Err(e) => err_json(&e),
        };
        let mut want = a.clone();
        want.as_object_mut().unwrap().retain(|k, _| k == "ok" || k == "error" || k == "text");
        assert_eq!(got, want, "{a}");
    }
}

/// A recorded moov's index, by its label.
fn index_of(c: &Value, label: &str) -> Index {
    let v = c["visual"].as_array().unwrap().iter().find(|v| v["label"] == label).unwrap();
    parse_visual_config(&unhex(&v["moov"])).unwrap().unwrap()
}

#[test]
fn streams_and_plans_are_pythons() {
    let c = all();
    for s in c["streams"].as_array().unwrap() {
        let index = index_of(&c, s["moov"].as_str().unwrap());
        let got = match make_annexb_stream(&index, &unhex(&s["blob"]), s["start"].as_u64().unwrap() as usize, s["end"].as_u64().unwrap() as usize) {
            Ok(out) => json!({"ok": hex(&out)}),
            Err(e) => err_json(&e),
        };
        let mut want = s.clone();
        want.as_object_mut().unwrap().retain(|k, _| k == "ok" || k == "error" || k == "text");
        assert_eq!(got, want, "{} {} {}", s["moov"], s["start"], s["end"]);
    }
    let default = c["keyframe_only_default"].as_bool().unwrap();
    for p in c["plans"].as_array().unwrap() {
        let mut index = index_of(&c, p["moov"].as_str().unwrap());
        if let Some(sync) = p.get("sync") {
            index.sync = sync.as_array().unwrap().iter().map(|v| v.as_u64().unwrap() as usize).collect();
        }
        let keyframe_only = p["keyframe_only"].as_bool().unwrap_or(default);
        let got = match plan_target(&index, p["target"].as_f64().unwrap(), keyframe_only) {
            Ok(plan) => json!({"ok": [plan.target, plan.start, plan.end, plan.rank, plan.start_byte, plan.end_byte]}),
            Err(e) => err_json(&e),
        };
        let mut want = p.clone();
        want.as_object_mut().unwrap().retain(|k, _| k == "ok" || k == "error" || k == "text");
        assert_eq!(got, want, "{p}");
    }
    for p in c["pts"].as_array().unwrap() {
        let pairs = |v: &Value| -> Vec<(u64, i64)> { v.as_array().unwrap().iter().map(|r| (r[0].as_u64().unwrap(), r[1].as_i64().unwrap())).collect() };
        let stts: Vec<(u64, u64)> = pairs(&p["stts"]).into_iter().map(|(n, d)| (n, d as u64)).collect();
        let got = match build_pts(&stts, &pairs(&p["ctts"]), p["count"].as_u64().unwrap() as usize) {
            Ok((pts, dts, ticks)) => json!({"ok": [pts, dts, ticks]}),
            Err(e) => err_json(&e),
        };
        let mut want = p.clone();
        want.as_object_mut().unwrap().retain(|k, _| k == "ok" || k == "error" || k == "text");
        assert_eq!(got, want, "{p}");
    }
    for t in c["target_times"].as_array().unwrap() {
        assert_eq!(json!(target_times(t["duration"].as_f64().unwrap())), t["ok"], "{t}");
    }
    for t in c["target_size"].as_array().unwrap() {
        let (w, h) = target_size(t["width"].as_i64().unwrap(), t["height"].as_i64().unwrap(), t["frame_width"].as_i64());
        assert_eq!(json!([w, h]), t["ok"], "{t}");
    }
}

struct Source {
    data: Vec<u8>,
    size: i64,
    faults: HashMap<usize, String>,
    calls: RefCell<Vec<Value>>,
    printed: RefCell<Vec<String>>,
}

impl RangeSource for Source {
    fn size(&self) -> i64 {
        self.size
    }

    fn get_range(&self, offset: u64, length: u64) -> Result<Vec<u8>, RangeError> {
        let n = self.calls.borrow().len();
        self.calls.borrow_mut().push(json!([offset, length]));
        let fault = self.faults.get(&n).map(String::as_str);
        match fault {
            Some("flood") => return Err(RangeError { flood: true, class: "TelegramRangeFloodError".into(), text: "Telegram keeps asking to wait".into() }),
            Some("error") => return Err(RangeError { flood: false, class: "OSError".into(), text: "the read failed".into() }),
            _ => {}
        }
        let a = (offset as usize).min(self.data.len());
        let b = (offset as usize + length as usize).min(self.data.len());
        let out = self.data[a..b].to_vec();
        Ok(if fault == Some("short") { out[..out.len() / 2].to_vec() } else { out })
    }

    fn print(&self, line: &str) {
        self.printed.borrow_mut().push(line.into());
    }
}

#[test]
fn indexes_are_found_as_python_finds_them() {
    let c = all();
    for case in c["load_moov"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let source = Source {
            data: unhex(&case["data"]),
            size: case["size"].as_i64().unwrap(),
            faults: case["faults"].as_object().unwrap().iter().map(|(k, v)| (k.parse().unwrap(), v.as_str().unwrap().to_string())).collect(),
            calls: RefCell::new(Vec::new()),
            printed: RefCell::new(Vec::new()),
        };
        let answer = match load_moov(&source) {
            Ok((data, offset)) => json!({"ok": [hex(&data), offset]}),
            Err(e) => err_json(&e),
        };
        assert_eq!(answer, case["answer"], "{label:?}");
        assert_eq!(json!(*source.calls.borrow()), case["calls"], "{label:?}: reads");
        assert_eq!(json!(*source.printed.borrow()), case["printed"], "{label:?}: printed");
    }
}
