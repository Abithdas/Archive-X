//! Replays `transfer_prefetch_cases.json` (recorded from Python by `tools/parity/gen_transfer_prefetch_vectors.py`): the catalogue
//! prefilter of the candidate scan, the prefetch's state saver, and the metadata prefetch itself.

use std::cell::{Cell, RefCell};

use ax_config::pyfmt::py_repr_str;
use ax_db::rusqlite::Connection;
use ax_telegram::organizer::{OrgFile, OrgMsg};
use ax_telegram::smart_router::RouterMsg;
use ax_telegram::thumbnail_capture::PyError;
use ax_telegram::transfer_prefetch::{prefilter_known_ids, transfer_prefetch_metadata, PrefetchHost, PrefetchSaver};
use ax_telegram::vertical_archiver::{DimsInput, RawAttr};
use serde_json::{json, Value};

const CASES: &str = include_str!("transfer_prefetch_cases.json");

fn all() -> Value {
    serde_json::from_str(CASES).unwrap()
}

#[test]
fn prefilter_matches_python() {
    let all = all();
    let schema: Vec<&str> = all["schema"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect();
    let open = |rows: &[&str]| {
        let c = Connection::open_in_memory().unwrap();
        for sql in schema.iter().chain(rows) {
            c.execute_batch(sql).unwrap();
        }
        c
    };
    let rows: Vec<&str> = all["rows"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect();
    let good = open(&rows);
    let bad = open(&["INSERT INTO media(source_channel,source_message_id,filename,duration,width,height) VALUES('-1002',1,'v1.mp4',10,'wide',100)"]);
    let key = all["key"].as_str().unwrap();
    for p in all["prefilters"].as_array().unwrap() {
        let ids: Vec<i64> = p["ids"].as_array().unwrap().iter().map(|v| v.as_i64().unwrap()).collect();
        let conn = if p["bad_width"] == true { &bad } else { &good };
        let res = p.get("res").map(|r| r.as_str()).unwrap_or(Some("ANY"));
        let orient = p.get("orient").map(|r| r.as_str()).unwrap_or(Some("BOTH"));
        let got = match prefilter_known_ids(conn, key, &ids, p["max"].as_f64(), res, orient) {
            Ok((ids, n)) => json!({"ok": [ids, n]}),
            Err((c, t)) => json!({"error": [c, t]}),
        };
        let want = match p.get("ok") {
            Some(ok) => json!({"ok": ok}),
            None => json!({"error": p["error"]}),
        };
        assert_eq!(got, want, "{p}");
    }
}

#[test]
fn saver_matches_python() {
    for s in all()["savers"].as_array().unwrap() {
        let ticks: Vec<f64> = s["ticks"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
        let clock = Cell::new(0.0);
        let left = RefCell::new(ticks.clone());
        let log = RefCell::new(vec![]);
        let tick = || {
            let mut l = left.borrow_mut();
            if !l.is_empty() {
                clock.set(clock.get() + l.remove(0));
            }
            clock.get()
        };
        let mut saver = PrefetchSaver::new(
            || {
                log.borrow_mut().push(json!(["save", clock.get()]));
                Ok(())
            },
            tick,
            s["every_items"].as_u64().unwrap(),
            s["every_seconds"].as_f64().unwrap(),
        );
        for _ in 0..ticks.len() {
            saver.item_done().unwrap();
            let n = saver.saves;
            log.borrow_mut().push(json!(["item", n]));
        }
        for _ in 0..2 {
            saver.flush().unwrap();
            let n = saver.saves;
            log.borrow_mut().push(json!(["flush", n]));
        }
        assert_eq!(json!(*log.borrow()), s["log"], "{s}");
    }
}

fn video(v: &Value) -> RouterMsg {
    let file = &v["file"];
    let attrs: Vec<RawAttr> = v["document"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| RawAttr { class: a["class"].as_str().unwrap().into(), w: a.get("w").cloned(), h: a.get("h").cloned(), ..Default::default() })
        .collect();
    RouterMsg {
        msg: OrgMsg {
            id: v["id"].as_i64().unwrap(),
            video: v["video"] == true,
            photo: false,
            document: Some(attrs.iter().map(|a| a.class.clone()).collect()),
            file: Some(OrgFile { name: file["name"].as_str().map(str::to_string), mime: file["mime"].as_str().map(str::to_string) }),
        },
        dims: DimsInput { document: Some(attrs), ..Default::default() },
        size: file["size"].as_i64().unwrap_or(0),
        date: None,
        file_duration: None,
    }
}

fn raise(a: &Value) -> Result<Value, PyError> {
    if let Some(rest) = a.as_str().and_then(|s| s.strip_prefix("error:")) {
        let (class, text) = rest.split_once(':').unwrap();
        let text = if class == "KeyError" { py_repr_str(text) } else { text.to_string() };
        return Err((class.into(), text));
    }
    Ok(a.clone())
}

struct Host {
    case: Value,
    calls: RefCell<Vec<Value>>,
    clock: Cell<f64>,
    saves: Cell<u64>,
}

impl PrefetchHost for Host {
    fn print(&self, line: &str, end: &str) {
        self.calls.borrow_mut().push(json!(["print", line, end]));
    }
    fn monotonic(&self) -> f64 {
        self.clock.set(self.clock.get() + self.case["step"].as_f64().unwrap_or(0.25));
        self.clock.get()
    }
    // Python's saver keeps the real clock (a default argument bound when the class is defined), which barely moves in a recording.
    fn saver_clock(&self) -> f64 {
        0.0
    }
    fn checkpoint(&self) {
        self.calls.borrow_mut().push(json!(["checkpoint"]));
    }
    fn catalogue_caption(&self, video: &RouterMsg) -> Result<Value, PyError> {
        self.calls.borrow_mut().push(json!(["caption", video.msg.id]));
        let id = video.msg.id.to_string();
        raise(self.case["captions"].get(&id).unwrap_or(&json!(format!("Caption {id}"))))
    }
    fn snapshot_cached(&self, source_id: i64, message_id: i64) -> Option<Result<Value, PyError>> {
        if self.case["db"] == false {
            return None;
        }
        self.calls.borrow_mut().push(json!(["snapshot", source_id, message_id]));
        Some(raise(self.case["snapshots"].get(message_id.to_string()).unwrap_or(&json!(false))))
    }
    fn save_state(&self, state: &Value) -> Result<(), PyError> {
        self.saves.set(self.saves.get() + 1);
        self.calls.borrow_mut().push(json!(["save", state]));
        if self.case["fail_save"].as_u64() == Some(self.saves.get()) {
            return Err(("OSError".into(), "disk full".into()));
        }
        Ok(())
    }
}

#[test]
fn prefetch_matches_python() {
    let all = all();
    for case in all["prefetches"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let videos: Vec<RouterMsg> = case.get("videos").unwrap_or(&all["default_videos"]).as_array().unwrap().iter().map(video).collect();
        let host = Host { case: case.clone(), calls: RefCell::new(vec![]), clock: Cell::new(50.0), saves: Cell::new(0) };
        let mut state = case.get("state").cloned().unwrap_or_else(|| json!({}));
        let source: i64 = case["source_key"].as_str().unwrap().parse().unwrap();
        let got = transfer_prefetch_metadata(&host, source, &videos, &mut state);
        assert_eq!(got.err().map(|(c, t)| json!([c, t])).unwrap_or(Value::Null), case["error"], "{label}");
        let calls = host.calls.borrow();
        let expected = case["calls"].as_array().unwrap();
        for (i, (g, e)) in calls.iter().zip(expected).enumerate() {
            assert_eq!(g, e, "{label}: call {i}");
        }
        assert_eq!(calls.len(), expected.len(), "{label}: number of calls");
        assert_eq!(state, case["final"], "{label}: final state");
    }
}
