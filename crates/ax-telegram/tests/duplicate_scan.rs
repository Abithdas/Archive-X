//! Replays `duplicate_scan_cases.json` (recorded from Python by `tools/parity/gen_duplicate_scan_vectors.py`): every message's names
//! and signatures, the plain names, and whole scans with what they print, pair and move.

use std::cell::{Cell, RefCell};

use ax_telegram::duplicate_scan::{
    canonical_key, duplicate_scan, is_thumbnail_message, normalize_text, safe_video_name, thumbnail_name, thumbnail_signature, video_signature, ScanAttr, ScanDoc, ScanHost,
    ScanMsg, ScanVideo,
};
use serde_json::{json, Value};

const CASES: &str = include_str!("duplicate_scan_cases.json");

fn attrs(v: &Value) -> Vec<ScanAttr> {
    v.as_array()
        .map(|a| a.iter().map(|x| ScanAttr { w: x["w"].as_i64(), h: x["h"].as_i64(), duration: x["duration"].as_f64() }).collect())
        .unwrap_or_default()
}

fn msg(v: &Value) -> ScanMsg {
    ScanMsg {
        id: v["id"].as_i64().unwrap(),
        is_video: v["is_video"].as_bool().unwrap(),
        photo: v["photo"].as_array().map(|p| (p[0].as_i64().unwrap(), p[1].as_i64().unwrap())),
        document: v.get("document").map(|d| ScanDoc { mime: d["mime"].as_str().unwrap().into(), attributes: attrs(&d["attributes"]) }),
        video: v.get("video").map(|d| ScanVideo {
            attributes: attrs(&d["attributes"]),
            w: d["w"].as_i64().unwrap_or(0),
            h: d["h"].as_i64().unwrap_or(0),
            duration: d["duration"].as_f64().unwrap_or(0.0),
        }),
        file_name: v["name"].as_str().unwrap_or("").into(),
        size: v["size"].as_i64().unwrap_or(0),
    }
}

/// Python's `round(-0.001, 2)` is `-0.0`, which is the same key as `0.0`.
fn plain_zero(v: &Value) -> Value {
    let mut v = v.clone();
    if v[4] == "-0.00" {
        v[4] = json!("0.00");
    }
    v
}

fn check_message(v: &Value, label: &str) {
    let m = msg(v);
    let id = &v["id"];
    assert_eq!(json!(is_thumbnail_message(&m)), v["is_thumbnail"], "{label} {id}: is_thumbnail");
    assert_eq!(json!(safe_video_name(&m)), v["safe_video_name"], "{label} {id}: safe_video_name");
    assert_eq!(json!(thumbnail_name(&m)), v["thumbnail_name"], "{label} {id}: thumbnail_name");
    let s = video_signature(&m);
    assert_eq!(json!([s.key, s.size, s.width, s.height, s.duration]), plain_zero(&v["video_signature"]), "{label} {id}: video signature");
    let s = thumbnail_signature(&m);
    assert_eq!(json!([s.key, s.size, s.width, s.height]), v["thumbnail_signature"], "{label} {id}: thumbnail signature");
}

#[test]
fn names_and_signatures_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for v in all["messages"].as_array().unwrap() {
        check_message(v, "messages");
    }
    for n in all["normalize"].as_array().unwrap() {
        let value = n[0].as_str().unwrap();
        assert_eq!(normalize_text(value), n[1].as_str().unwrap(), "normalize {value:?}");
        assert_eq!(canonical_key(value), n[2].as_str().unwrap(), "canonical {value:?}");
    }
}

struct Host {
    lines: RefCell<Vec<Value>>,
    tick: Cell<u32>,
}

impl ScanHost for Host {
    fn print(&self, line: &str, end: &str) {
        self.lines.borrow_mut().push(json!([line, end]));
    }
    fn monotonic(&self) -> f64 {
        let t = self.tick.get();
        self.tick.set(t + 1);
        f64::from(t) * 0.5
    }
}

#[test]
fn scans_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let scans = all["scans"].as_array().unwrap();
    assert!(scans.len() >= 14);
    for case in scans {
        let label = case["label"].as_str().unwrap();
        let messages: Vec<ScanMsg> = case["messages"].as_array().unwrap().iter().map(msg).collect();
        for v in case["messages"].as_array().unwrap().iter().filter(|v| v.get("is_thumbnail").is_some()) {
            check_message(v, label);
        }
        let host = Host { lines: RefCell::new(vec![]), tick: Cell::new(0) };
        let got = duplicate_scan(&host, messages);
        assert_eq!(Value::Array(host.lines.borrow().clone()), case["lines"], "{label}: lines");
        assert_eq!(json!(got.videos.iter().map(|m| m.id).collect::<Vec<_>>()), case["videos"], "{label}: videos");
        assert_eq!(json!(got.thumbnails.iter().map(|m| m.id).collect::<Vec<_>>()), case["thumbnails"], "{label}: thumbnails");
        assert_eq!(json!(got.pairs.iter().map(|(v, t)| [*v, t.id]).collect::<Vec<_>>()), case["pairs"], "{label}: pairs");
        let actions: Vec<Value> = got
            .actions
            .iter()
            .map(|a| {
                json!({"kind": a.kind, "message_ids": a.message_ids, "video": a.video.as_ref().map(|m| m.id),
                    "thumbnail": a.thumbnail.as_ref().map(|m| m.id), "reason": a.reason})
            })
            .collect();
        assert_eq!(Value::Array(actions), case["actions"], "{label}: actions");
        let s = &got.stats;
        assert_eq!(
            json!({"messages_scanned": s.messages_scanned, "videos": s.videos, "thumbnails": s.thumbnails, "pairs": s.pairs,
                "pair_duplicates": s.pair_duplicates, "video_only_duplicates": s.video_only_duplicates,
                "thumbnail_only_duplicates": s.thumbnail_only_duplicates, "source_messages_to_move": s.source_messages_to_move,
                "elapsed_seconds": s.elapsed_seconds}),
            case["stats"],
            "{label}: stats"
        );
        assert_eq!(got.audit().messages_scanned, s.messages_scanned);
        // The finder reads each action's messages as the scan saw them.
        for a in &got.actions {
            if let Some(v) = &a.video {
                assert!(v.video, "{label}: a moved video is a video");
            }
        }
    }
}
