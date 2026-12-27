//! Replays `transfer_finish_cases.json` (recorded from Python by `tools/parity/gen_transfer_finish_vectors.py`): the second half of
//! moving posted items in a transfer, from the one read that verifies every pair to the records, the grouped delete and its fallback,
//! and the finished moves.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;

use ax_telegram::mover_scan::PyFault;
use ax_telegram::organizer::{OrgFile, OrgMsg};
use ax_telegram::smart_router::RouterMsg;
use ax_telegram::transfer_finish::{media_finish_moves, Chat, ClockEvent, FinishHost};
use ax_telegram::transfer_post::PendingMove;
use ax_telegram::vertical_archiver::{DimsInput, RawAttr};
use serde_json::{json, Map, Value};

const CASES: &str = include_str!("transfer_finish_cases.json");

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
        date: None,
        file_duration: None,
    })
}

fn fault(v: &Value) -> PyFault {
    PyFault { class: v["class"].as_str().unwrap().into(), text: v["text"].as_str().unwrap().into(), seconds: 0 }
}

struct Host {
    case: Value,
    calls: RefCell<Vec<Value>>,
    reads: Cell<u64>,
    ticks: Cell<u64>,
    saves: Cell<u64>,
}

impl Host {
    fn call(&self, v: Value) {
        self.calls.borrow_mut().push(v);
    }
    fn maybe(&self, step: &str, id: impl std::fmt::Display) -> Result<(), PyFault> {
        match self.case["fail"].get(format!("{step}:{id}")) {
            Some(e) => Err(fault(e)),
            None => Ok(()),
        }
    }
    /// The destination's messages: each item's pair, then the case's own.
    fn destination(&self) -> Map<String, Value> {
        let mut out = Map::new();
        for it in self.case["items"].as_array().unwrap() {
            let name = it["display"].as_str().map(str::to_string).unwrap_or_else(|| it["message"]["file"]["name"].as_str().unwrap().to_string());
            let stem = name.rsplit_once('.').map_or(name.clone(), |(s, _)| s.to_string());
            let (v, t) = (it["video"].as_i64().unwrap(), it["thumb"].as_i64().unwrap());
            out.insert(
                v.to_string(),
                json!({"id": v, "video": true, "document": [{"class": "DocumentAttributeVideo", "w": 1080, "h": 1920, "rotation": 0}],
                "file": {"name": name, "mime": "video/mp4", "size": 1000}}),
            );
            out.insert(
                t.to_string(),
                json!({"id": t, "document": [{"class": "DocumentAttributeFilename"}], "file": {"name": format!("{stem}.jpg"), "mime": "image/jpeg", "size": 10}}),
            );
        }
        if let Some(extra) = self.case["destination"].as_object() {
            out.extend(extra.clone());
        }
        out
    }
}

fn opt_str(v: &Option<String>) -> Value {
    v.as_ref().map_or(Value::Null, |s| json!(s))
}

impl FinishHost for Host {
    fn print(&self, line: &str) {
        self.call(json!(["print", line]));
    }
    fn monotonic(&self) -> f64 {
        self.ticks.set(self.ticks.get() + 1);
        let n = self.ticks.get();
        10.0 + 0.5 * n as f64 + if n.is_multiple_of(3) { 0.25 } else { 0.0 }
    }
    fn save_state(&self, state: &Value) -> Result<(), PyFault> {
        self.saves.set(self.saves.get() + 1);
        self.call(json!(["save_state", state]));
        if self.case["fail_saves"].as_array().is_some_and(|f| f.contains(&json!(self.saves.get()))) {
            return Err(PyFault { class: "OSError".into(), text: "disk full".into(), seconds: 0 });
        }
        Ok(())
    }
    fn clock(&self, item: &PendingMove, event: ClockEvent) {
        self.call(match event {
            ClockEvent::Resume => json!(["clock", item.key, "resume"]),
            ClockEvent::Pause => json!(["clock", item.key, "pause"]),
            ClockEvent::Add(step, seconds) => json!(["clock", item.key, "add", step, seconds]),
            ClockEvent::Mark(step) => json!(["clock", item.key, "mark", step]),
            ClockEvent::Finish => json!(["clock", item.key, "finish"]),
        });
    }
    fn clock_text(&self, item: &PendingMove) -> String {
        format!("clock {}", item.key)
    }
    fn get_messages(&self, chat: Chat, ids: &[i64]) -> Result<Vec<Option<RouterMsg>>, PyFault> {
        self.reads.set(self.reads.get() + 1);
        let which = if chat == Chat::Source { "source" } else { "destination" };
        self.call(json!(["get_messages", which, ids]));
        self.maybe("get_messages", self.reads.get())?;
        let mut got: Vec<Option<RouterMsg>> = if chat == Chat::Destination {
            let d = self.destination();
            ids.iter().map(|i| d.get(&i.to_string()).and_then(msg)).collect()
        } else {
            let left: BTreeSet<i64> = self.case["source_left"].as_array().map(|a| a.iter().filter_map(Value::as_i64).collect()).unwrap_or_default();
            ids.iter().map(|i| left.contains(i).then(|| msg(&json!({"id": i})).unwrap())).collect()
        };
        if let Some(short) = self.case["short_read"][self.reads.get().to_string()].as_i64() {
            got.truncate(if short >= 0 { short as usize } else { 1 });
        }
        Ok(got)
    }
    fn delete_source_messages(&self, ids: &[i64]) -> Result<(), PyFault> {
        self.call(json!(["delete_source_messages", ids]));
        self.maybe("delete", "group")
    }
    fn delete_source_after_verify(&self, ids: &[i64]) -> Result<(), PyFault> {
        self.call(json!(["delete_source_after_verify", ids]));
        self.maybe("delete_one", ids[0])
    }
    fn lock_video(&self, item: &PendingMove) {
        self.call(json!(["lock_video", item.message.msg.id]));
    }
    fn unlock_video(&self, item: &PendingMove) {
        self.call(json!(["unlock_video", item.message.msg.id]));
    }
    fn has_db(&self) -> bool {
        self.case["db"] != false
    }
    fn resolve_source_thumbnail(&self, item: &PendingMove, known: Option<i64>) -> Result<Value, PyFault> {
        let id = item.message.msg.id;
        self.call(json!(["resolve_source_thumbnail", id, known]));
        self.maybe("resolve", id)?;
        Ok(self.case["thumbs"].get(id.to_string()).cloned().unwrap_or(json!(0)))
    }
    fn record_verified(&self, item: &PendingMove) -> Result<(), PyFault> {
        let id = item.message.msg.id;
        self.call(json!([
            "record_verified",
            id,
            item.dest_video_id,
            item.dest_thumb_id,
            item.caption,
            item.prepared_video_meta,
            item.expected_name(),
            opt_str(&item.prepared_local_video),
            item.destination_video_message.as_ref().map(|m| m["id"].clone())
        ]));
        self.maybe("record", id)
    }
    fn hide_source(&self, item: &PendingMove, source_deleted: bool) -> Result<(), PyFault> {
        let id = item.message.msg.id;
        self.call(json!(["hide_source", id, item.dest_video_id, source_deleted]));
        self.maybe(&format!("hide{}", u8::from(source_deleted)), id)
    }
    fn store_snapshot(&self, item: &PendingMove) -> Result<(), PyFault> {
        let id = item.message.msg.id;
        self.call(json!(["store_snapshot", id, item.dest_video_id, item.dest_thumb_id, opt_str(&item.generated), opt_str(&item.prepared_local_video)]));
        self.maybe("snapshot", id)
    }
    fn sync_registry(&self, item: &PendingMove) -> Result<(), PyFault> {
        self.call(json!(["sync_registry", item.dest_video_id, item.dest_thumb_id, item.destination_video_message.as_ref().map(|m| m["id"].clone())]));
        self.maybe("registry", item.dest_video_id)
    }
    fn cleanup_artifacts(&self, item: &PendingMove) -> Result<(), PyFault> {
        let id = item.message.msg.id;
        self.call(json!(["cleanup_artifacts", id, opt_str(&item.prepared_local_video), item.prepared_local_video.is_some()]));
        self.maybe("cleanup", id)
    }
    fn mark_source_thumbnail_deleted(&self, id: i64) {
        self.call(json!(["mark_source_thumbnail_deleted", id]));
    }
    fn cleanup_workdir(&self, item: &PendingMove) {
        self.call(json!(["cleanup_workdir", item.workdir]));
    }
}

/// Calls match; a clock's seconds within float noise.
fn same_call(got: &Value, want: &Value) -> bool {
    match (got.as_array(), want.as_array()) {
        (Some(g), Some(w)) if g.len() == 5 && w.len() == 5 && g[2] == "add" => g[..4] == w[..4] && (g[4].as_f64().unwrap() - w[4].as_f64().unwrap()).abs() < 1e-9,
        _ => got == want,
    }
}

#[test]
fn finish_moves_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let destination_id = all["destination"].as_i64().unwrap();
    for case in all["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let host = Host { case: case.clone(), calls: RefCell::new(vec![]), reads: Cell::new(0), ticks: Cell::new(0), saves: Cell::new(0) };
        let mut state = case.get("state").cloned().unwrap_or_else(|| json!({}));
        if state.get("items").is_none() {
            state["items"] = json!({});
        }
        let mut items: Vec<PendingMove> = case["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|it| {
                let n = it["n"].as_i64().unwrap();
                let key = format!("k{n}");
                state["items"][&key] = it["entry"].clone();
                PendingMove {
                    key,
                    entry: it["entry"].as_object().unwrap().clone(),
                    message: msg(&it["message"]).unwrap(),
                    caption: format!("caption {n}"),
                    dest_video_id: it["video"].as_i64().unwrap(),
                    dest_thumb_id: it["thumb"].as_i64().unwrap(),
                    created_media: it["created"] == true,
                    destination_video_message: (it["dvm"] == true).then(|| json!({"id": it["video"]})),
                    prepared_local_video: it["local"].as_str().map(str::to_string),
                    prepared_video_meta: Some(it["meta"].clone()).filter(|m| !m.is_null()),
                    prepared_display_name: it["display"].as_str().map(str::to_string),
                    generated: it["generated"].as_str().map(str::to_string),
                    workdir: format!("wd{n}"),
                    source_ids: vec![],
                }
            })
            .collect();
        let mode = case["destination_mode"].as_str().unwrap_or("VIDEO");
        let got = match media_finish_moves(&host, &mut items, &mut state, destination_id, mode) {
            Ok(r) => json!({"ok": r.into_iter().map(|r| r.map(|e| json!([e.class, e.text]))).collect::<Vec<_>>()}),
            Err(e) => json!({"error": [e.class, e.text]}),
        };
        let calls = host.calls.borrow();
        let expected = case["calls"].as_array().unwrap();
        for (i, (g, e)) in calls.iter().zip(expected).enumerate() {
            assert!(same_call(g, e), "{label}: call {i}\n got {g}\nwant {e}");
        }
        assert_eq!(calls.len(), expected.len(), "{label}: number of calls");
        assert_eq!(got, case["result"], "{label}");
        assert_eq!(state, case["final"], "{label}: final state");
        let ids: Vec<Vec<i64>> = items.iter().map(|p| p.source_ids.clone()).collect();
        assert_eq!(json!(ids), case["source_ids"], "{label}: source ids");
    }
}
