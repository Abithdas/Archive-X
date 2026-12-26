//! Replays `organizer_cases.json` (recorded from Python by `tools/parity/gen_organizer_vectors.py`): every message's classification and
//! names, plain names, thumbnail-name matches, the state file's loading, and whole audits.

use std::cell::{Cell, RefCell};

use ax_telegram::organizer::{
    canonical_key, image_filename, is_thumbnail_document, message_mime, normalized_thumbnail_filename, scan_full_channel, state_load, thumbnail_candidate,
    thumbnail_filename_matches, thumbnail_matches, video_candidate_message, AuditHost, OrgFile, OrgMsg,
};
use serde_json::{json, Value};

const CASES: &str = include_str!("organizer_cases.json");

fn msg(v: &Value) -> Option<OrgMsg> {
    if v.is_null() {
        return None;
    }
    Some(OrgMsg {
        id: v["id"].as_i64().unwrap(),
        video: v["video"] == true,
        photo: v["photo"] == true,
        document: v.get("document").filter(|d| !d.is_null()).map(|d| d.as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect()),
        file: v
            .get("file")
            .filter(|f| !f.is_null())
            .map(|f| OrgFile { name: f["name"].as_str().map(str::to_string), mime: f["mime"].as_str().map(str::to_string) }),
    })
}

fn check_message(v: &Value, label: &str) {
    let Some(m) = msg(v) else { return };
    let id = m.id;
    assert_eq!(json!(video_candidate_message(&m)), v["video_candidate"], "{label} {id}: video candidate");
    assert_eq!(json!(is_thumbnail_document(&m)), v["thumbnail_document"], "{label} {id}: thumbnail document");
    assert_eq!(json!(thumbnail_candidate(&m)), v["thumbnail_candidate"], "{label} {id}: thumbnail candidate");
    assert_eq!(json!(image_filename(&m)), v["image_filename"], "{label} {id}: image filename");
    assert_eq!(json!(message_mime(&m)), v["mime"], "{label} {id}: mime");
    assert_eq!(json!(m.safe_video_name()), v["safe_video_name"], "{label} {id}: safe video name");
}

#[test]
fn names_and_state_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for v in all["messages"].as_array().unwrap() {
        check_message(v, "messages");
    }
    for k in all["keys"].as_array().unwrap() {
        assert_eq!(canonical_key(k[0].as_str().unwrap()), k[1].as_str().unwrap(), "key {:?}", k[0]);
    }
    for k in all["normalized"].as_array().unwrap() {
        assert_eq!(normalized_thumbnail_filename(k[0].as_str().unwrap()), k[1].as_str().unwrap(), "normalized {:?}", k[0]);
    }
    for k in all["matches"].as_array().unwrap() {
        let (v, i) = (k[0].as_str().unwrap(), k[1].as_str().unwrap());
        assert_eq!(json!(thumbnail_filename_matches(v, i).unwrap()), k[2], "filename matches {v:?} {i:?}");
        assert_eq!(json!(thumbnail_matches(v, i)), k[3], "organizer matches {v:?} {i:?}");
    }
    for s in all["states"].as_array().unwrap() {
        let saved = (!s[0].is_null()).then(|| s[0].clone());
        assert_eq!(state_load(saved), s[1], "state {}", s[0]);
    }
    // Python raises for a video name with no last part.
    assert_eq!(thumbnail_filename_matches("/", "a.jpg"), None);
}

struct Host {
    lines: RefCell<Vec<Value>>,
    tick: Cell<u32>,
}

impl AuditHost for Host {
    fn print(&self, line: &str, end: &str) {
        self.lines.borrow_mut().push(json!([line, end]));
    }
    fn monotonic(&self) -> f64 {
        let t = self.tick.get();
        self.tick.set(t + 1);
        f64::from(t) * 0.5
    }
}

fn ids(items: &[OrgMsg]) -> Value {
    json!(items.iter().map(|m| m.id).collect::<Vec<_>>())
}

#[test]
fn audits_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let scans = all["scans"].as_array().unwrap();
    assert!(scans.len() >= 10);
    for case in scans {
        let label = case["label"].as_str().unwrap();
        for v in case["messages"].as_array().unwrap() {
            check_message(v, label);
        }
        let host = Host { lines: RefCell::new(vec![]), tick: Cell::new(0) };
        let got = scan_full_channel(&host, case["messages"].as_array().unwrap().iter().map(msg).collect::<Vec<_>>());
        assert_eq!(Value::Array(host.lines.borrow().clone()), case["lines"], "{label}: lines");
        assert_eq!(ids(&got.videos), case["videos"], "{label}: videos");
        assert_eq!(ids(&got.images), case["images"], "{label}: images");
        assert_eq!(json!(got.matches.iter().map(|(v, m)| [*v, m.id]).collect::<Vec<_>>()), case["matches"], "{label}: matches");
        assert_eq!(ids(&got.missing), case["missing"], "{label}: missing");
        assert_eq!(ids(&got.orphan_named_docs), case["orphan_named_docs"], "{label}: orphan documents");
        assert_eq!(ids(&got.orphan_photos), case["orphan_photos"], "{label}: orphan photos");
        assert_eq!(ids(&got.orphan_images()), case["orphan_images"], "{label}: orphan images");
        let s = &got.stats;
        assert_eq!(
            json!({"messages_scanned": s.messages_scanned, "videos": s.videos, "matched": s.matched, "missing": s.missing,
                "orphan_named_docs": s.orphan_named_docs, "orphan_photos": s.orphan_photos, "orphan_images": s.orphan_images,
                "elapsed_seconds": s.elapsed_seconds}),
            case["stats"],
            "{label}: stats"
        );
    }
}
