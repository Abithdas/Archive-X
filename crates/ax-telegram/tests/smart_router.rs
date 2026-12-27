//! Replays `smart_router_cases.json` (recorded from Python by `tools/parity/gen_smart_router_vectors.py`): each message's record and
//! classification, whole scans, dry runs over saved states, and the state's defaults.

use std::cell::{Cell, RefCell};

use ax_telegram::duplicate_finder::Chan;
use ax_telegram::organizer::{OrgFile, OrgMsg};
use ax_telegram::smart_router::{
    classification_label, classify_record, effective_orientation, image_message, load_router_state, print_router_dry_run, scan_source_router, source_video_record, RouterMsg,
    RouterScanHost, RouterScanStats, VideoRecord,
};
use ax_telegram::vertical_archiver::{DimsInput, RawAttr};
use serde_json::{json, Value};

const CASES: &str = include_str!("smart_router_cases.json");

fn attrs(v: &Value) -> Vec<RawAttr> {
    v.as_array()
        .map(|a| {
            a.iter()
                .map(|x| RawAttr {
                    class: x["class"].as_str().unwrap().into(),
                    w: x.get("w").cloned(),
                    h: x.get("h").cloned(),
                    rotation: x.get("rotation").cloned(),
                    supports_streaming: x.get("supports_streaming").cloned(),
                    duration: x.get("duration").cloned(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn msg(v: &Value) -> Option<RouterMsg> {
    if v.is_null() {
        return None;
    }
    let file = v.get("file").filter(|f| !f.is_null());
    let doc = v.get("document").filter(|d| !d.is_null());
    Some(RouterMsg {
        msg: OrgMsg {
            id: v["id"].as_i64().unwrap(),
            video: v["video"] == true,
            photo: v["photo"] == true,
            document: doc.map(|d| d.as_array().unwrap().iter().map(|a| a["class"].as_str().unwrap().to_string()).collect()),
            file: file.map(|f| OrgFile { name: f["name"].as_str().map(str::to_string), mime: f["mime"].as_str().map(str::to_string) }),
        },
        dims: DimsInput {
            document: doc.map(attrs),
            file_width: file.and_then(|f| f.get("width").cloned()),
            file_height: file.and_then(|f| f.get("height").cloned()),
            media_document: attrs(&v["media"]),
        },
        size: file.and_then(|f| f["size"].as_i64()).unwrap_or(0),
        date: v["date"].as_str().map(str::to_string),
        file_duration: file.and_then(|f| f.get("duration").cloned()),
    })
}

fn record(v: &Value) -> VideoRecord {
    VideoRecord {
        message_id: v["message_id"].as_i64().unwrap(),
        filename: v["filename"].as_str().unwrap().into(),
        size: v["size"].as_i64().unwrap(),
        width: v["width"].as_i64(),
        height: v["height"].as_i64(),
        rotation: v["rotation"].as_i64().unwrap(),
        orientation: v["orientation"].as_str().unwrap().into(),
        streamable: v["streamable"].as_bool(),
        is_native_video: v["is_native_video"].as_bool().unwrap(),
        is_document: v["is_document"].as_bool().unwrap(),
        thumbnail_id: v["thumbnail_id"].as_i64(),
        thumbnail_filename: v["thumbnail_filename"].as_str().unwrap().into(),
        date: v["date"].as_str().map(str::to_string),
    }
}

fn check_message(v: &Value, label: &str) {
    let Some(m) = msg(v) else { return };
    let id = m.msg.id;
    assert_eq!(json!(image_message(&m.msg)), v["image"], "{label} {id}: image");
    assert_eq!(json!(ax_telegram::organizer::video_candidate_message(&m.msg)), v["video_candidate"], "{label} {id}: video");
    if v["video_candidate"] == true {
        let rec = source_video_record(&m);
        assert_eq!(rec.to_json(), v["record"], "{label} {id}: record");
        let o = effective_orientation(&m);
        assert_eq!(json!([o.0, o.1, o.2, o.3]), v["orientation"], "{label} {id}: orientation");
        assert_eq!(json!(classify_record(&rec)), v["category"], "{label} {id}: category");
        assert_eq!(json!(classification_label(&rec)), v["label"], "{label} {id}: label");
    }
}

#[test]
fn records_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for v in all["messages"].as_array().unwrap() {
        check_message(v, "messages");
    }
    for s in all["states"].as_array().unwrap() {
        let saved = (!s["saved"].is_null()).then(|| s["saved"].clone());
        match load_router_state(saved) {
            Ok(state) => assert_eq!(state, s["state"], "state {}", s["saved"]),
            Err((class, text)) => assert_eq!(json!([class, text]), s["error"], "state {}", s["saved"]),
        }
    }
}

struct Host {
    lines: RefCell<Vec<Value>>,
    tick: Cell<u32>,
}

impl RouterScanHost for Host {
    fn print(&self, line: &str, end: &str) {
        self.lines.borrow_mut().push(json!([line, end]));
    }
    fn monotonic(&self) -> f64 {
        let t = self.tick.get();
        self.tick.set(t + 1);
        f64::from(t) * 0.5
    }
}

fn stats_json(s: &RouterScanStats) -> Value {
    json!({"messages_scanned": s.messages_scanned, "videos_found": s.videos_found, "orphan_images": s.orphan_images, "elapsed_seconds": s.elapsed_seconds})
}

#[test]
fn scans_and_dry_runs_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let mut results = vec![];
    for case in all["scans"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        for v in case["messages"].as_array().unwrap() {
            check_message(v, label);
        }
        let host = Host { lines: RefCell::new(vec![]), tick: Cell::new(0) };
        let (records, stats) = scan_source_router(&host, case["messages"].as_array().unwrap().iter().map(msg).collect::<Vec<_>>());
        assert_eq!(Value::Array(host.lines.borrow().clone()), case["lines"], "{label}: lines");
        assert_eq!(json!(records.iter().map(VideoRecord::to_json).collect::<Vec<_>>()), case["records"], "{label}: records");
        assert_eq!(stats_json(&stats), case["stats"], "{label}: stats");
        results.push((records, stats));
    }
    let mut dests: Vec<(String, Chan)> = all["destinations"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(role, d)| {
            (
                role.clone(),
                Chan { id: d["id"].as_i64().unwrap(), title: d["title"].as_str().map(str::to_string), username: d["username"].as_str().map(str::to_string) },
            )
        })
        .collect();
    // Python chose them in role order.
    dests.sort_by_key(|(role, _)| ax_telegram::smart_router::DEST_ROLES.iter().position(|(r, _)| r == role));
    for (run, scan) in all["dry_runs"].as_array().unwrap().iter().zip(all["dry_run_scan"].as_array().unwrap()) {
        let (records, stats) = &results[scan.as_u64().unwrap() as usize];
        // The recorded records are the scan's own.
        let recorded: Vec<VideoRecord> = all["scans"][scan.as_u64().unwrap() as usize]["records"].as_array().unwrap().iter().map(record).collect();
        assert_eq!(&recorded, records);
        let lines = RefCell::new(Vec::<String>::new());
        let got = print_router_dry_run(&|l: &str| lines.borrow_mut().push(l.into()), records, &run["state"], &dests, stats);
        assert_eq!(json!(*lines.borrow()), run["lines"], "dry run {}", run["state"]);
        match got {
            Ok(()) => assert!(run["error"].is_null(), "dry run {}", run["state"]),
            Err((class, text)) => assert_eq!(json!([class, text]), run["error"], "dry run {}", run["state"]),
        }
    }
    // With no videos, a broken state is never read.
    let none = RouterScanStats { messages_scanned: 0, videos_found: 0, orphan_images: 0, elapsed_seconds: 0.0 };
    assert!(print_router_dry_run(&|_| {}, &[], &json!([]), &dests, &none).is_ok());
}
