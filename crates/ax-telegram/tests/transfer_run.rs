//! Replays `transfer_run_cases.json` (recorded from Python by `tools/parity/gen_transfer_run_vectors.py`): a transfer job's run over its
//! source channels, its duplicates, posting, grouped finishes, failures and summaries.

use std::cell::RefCell;
use std::collections::BTreeMap;

use ax_telegram::mover_scan::PyFault;
use ax_telegram::organizer::{OrgFile, OrgMsg};
use ax_telegram::smart_router::RouterMsg;
use ax_telegram::transfer_candidates::{CandidatesHost, ScanOutcome};
use ax_telegram::transfer_dedupe::{DupIndex, DupKey};
use ax_telegram::transfer_rules::media_mode_key;
use ax_telegram::transfer_run::{run_transfer, TransferHost};
use ax_telegram::transfer_setup::{TransferChannel, TransferSetup};
use ax_telegram::vertical_archiver::{DimsInput, RawAttr};
use serde_json::{json, Value};

const CASES: &str = include_str!("transfer_run_cases.json");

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
        file_duration: file.and_then(|f| f.get("duration").cloned()),
    })
}

fn kind(k: &str) -> &'static str {
    match k {
        "oshash" => "oshash",
        "document_id" => "document_id",
        _ => "signature",
    }
}

struct Host {
    case: Value,
    entities: Value,
    destination: String,
    calls: RefCell<Vec<Value>>,
    answers: RefCell<Vec<Value>>,
    timer: RefCell<(i64, i64)>,
}

impl Host {
    fn call(&self, v: Value) {
        self.calls.borrow_mut().push(v);
    }
    fn channel(&self, id: i64) -> Option<TransferChannel> {
        let e = self.entities.get(id.to_string())?;
        Some(TransferChannel { raw_id: id, marked: e["marked"].as_str().unwrap().into(), title: e["title"].as_str().unwrap().into() })
    }
    fn message(&self, id: i64) -> Option<RouterMsg> {
        self.case["messages"].as_array().unwrap().iter().find(|m| m["id"] == id).and_then(msg)
    }
    fn spec(&self, field: &str, id: i64) -> Value {
        self.case[field].get(id.to_string()).cloned().unwrap_or(json!({}))
    }
    fn entry<'s>(&self, state: &'s mut Value, source: &TransferChannel, id: i64) -> &'s mut serde_json::Map<String, Value> {
        let key = media_mode_key(&source.marked, &self.destination, &json!(id), "VIDEO", "VIDEO").unwrap();
        let key = if state["items"].get(&key).is_some() {
            key
        } else {
            media_mode_key(&source.marked, &self.destination, &json!(id), "FILE", "VIDEO")
                .ok()
                .filter(|k| state["items"].get(k).is_some())
                .unwrap_or(key)
        };
        state["items"].as_object_mut().unwrap().entry(key).or_insert(json!({})).as_object_mut().unwrap()
    }
}

fn fault(v: &Value) -> PyFault {
    PyFault { class: v["class"].as_str().unwrap().into(), text: v["text"].as_str().unwrap().into(), seconds: 0 }
}

impl CandidatesHost for Host {
    fn print(&self, line: &str) {
        self.call(json!(["print", line]));
    }
    fn checkpoint(&self) -> Result<(), PyFault> {
        self.call(json!(["checkpoint"]));
        Ok(())
    }
    fn state_save(&self, state: &Value) -> Result<(), PyFault> {
        self.call(json!(["state_save", state]));
        Ok(())
    }
    fn get_messages(&self, ids: &[i64]) -> Result<Vec<Option<RouterMsg>>, PyFault> {
        self.call(json!(["get_messages", ids]));
        Ok(ids.iter().filter_map(|i| self.message(*i)).map(Some).collect())
    }
    fn scan(&self, _state: &mut Value) -> Result<ScanOutcome, PyFault> {
        unreachable!("scanned through scan_source")
    }
    fn has_db(&self) -> bool {
        self.case["db"] != false
    }
    fn is_recorded(&self, source: &str, message_id: i64) -> Result<bool, PyFault> {
        self.call(json!(["is_recorded", source, message_id]));
        Ok(false)
    }
    fn prefetch(&self, pending: &[RouterMsg], _state: &mut Value) -> Result<(), PyFault> {
        self.call(json!(["prefetch", pending.iter().map(|m| m.msg.id).collect::<Vec<_>>()]));
        Ok(())
    }
    fn saved_oshashes(&self, _source: &str) -> Result<BTreeMap<i64, String>, PyFault> {
        self.call(json!(["saved_oshashes", _source]));
        let saved = self.case.get("oshashes").cloned().unwrap_or(json!({}));
        Ok(saved.as_object().unwrap().iter().map(|(k, v)| (k.parse().unwrap(), v.as_str().unwrap().to_string())).collect())
    }
    fn ask_yes_no(&self, prompt: &str, default: bool) -> bool {
        self.call(json!(["ask_yes_no", prompt, default]));
        let mut a = self.answers.borrow_mut();
        if a.is_empty() {
            true
        } else {
            a.remove(0) == true
        }
    }
}

impl TransferHost for Host {
    type Posted = (i64, TransferChannel);
    fn reset_timers(&self) {
        self.call(json!(["reset_timers"]));
    }
    fn paused(&self) -> bool {
        self.case["paused"] == true
    }
    fn monotonic(&self) -> f64 {
        self.case["now"].as_f64().unwrap_or(100.0)
    }
    fn duplicate_keys(&self, message: &RouterMsg, oshash: &str) -> Vec<DupKey> {
        let id = message.msg.id;
        let mut keys: Vec<DupKey> = match self.case["keys"].get(id.to_string()) {
            Some(Value::Array(ks)) => ks.iter().map(|k| (kind(k[0].as_str().unwrap()), k[1].clone())).collect(),
            _ => vec![("document_id", json!(format!("d{id}")))],
        };
        if !oshash.is_empty() {
            keys.insert(0, ("oshash", json!(oshash)));
        }
        keys
    }
    fn post_one(&self, source: &TransferChannel, message: &RouterMsg, state: &mut Value) -> Result<((i64, TransferChannel), f64), PyFault> {
        let id = message.msg.id;
        self.call(json!(["post_one", id]));
        let spec = self.spec("post", id);
        if let Some(e) = spec.get("error") {
            return Err(fault(e));
        }
        let entry = self.entry(state, source, id);
        entry.insert("status".into(), json!("POSTED"));
        if let Some(d) = spec.get("dest") {
            entry.insert("destination_video_id".into(), d.clone());
        }
        Ok(((id, source.clone()), self.case["posted_at"].get(id.to_string()).and_then(Value::as_f64).unwrap_or(100.0)))
    }
    fn process_one(&self, source: &TransferChannel, message: &RouterMsg, state: &mut Value) -> Result<bool, PyFault> {
        let id = message.msg.id;
        self.call(json!(["process_one", id]));
        let spec = self.spec("process", id);
        if let Some(e) = spec.get("error") {
            return Err(fault(e));
        }
        let entry = self.entry(state, source, id);
        if let Some(d) = spec.get("dest") {
            entry.insert("destination_video_id".into(), d.clone());
        }
        let ok = spec.get("ok") != Some(&json!(false));
        entry.insert("status".into(), json!(if ok { "COMPLETE" } else { "FAILED" }));
        Ok(ok)
    }
    fn finish_moves(&self, source: &TransferChannel, group: Vec<(i64, TransferChannel)>, state: &mut Value) -> Result<Vec<Option<PyFault>>, PyFault> {
        self.call(json!(["finish_moves", group.iter().map(|g| g.0).collect::<Vec<_>>()]));
        if let Some(e) = self.case.get("finish_error") {
            return Err(fault(e));
        }
        Ok(group
            .iter()
            .map(|(id, _)| match self.case["finish"].get(id.to_string()) {
                Some(e) => Some(fault(e)),
                None => {
                    let entry = self.entry(state, source, *id);
                    entry.insert("status".into(), json!("COMPLETE"));
                    entry.insert("source_deleted".into(), json!(true));
                    None
                }
            })
            .collect())
    }
    fn discard(&self, posted: (i64, TransferChannel)) {
        self.call(json!(["discard", posted.0]));
    }
    fn disconnect(&self) {
        self.call(json!(["disconnect"]));
    }
    fn timer_batch(&self, size: usize) {
        self.timer.borrow_mut().0 += 1;
        self.call(json!(["timer_batch", size]));
    }
    fn timer_failed(&self) {
        self.timer.borrow_mut().1 += 1;
        self.call(json!(["timer_failed"]));
    }
    fn timer_text(&self) -> String {
        let (b, f) = *self.timer.borrow();
        format!("T{b}/{f}")
    }
    fn timer_has_items(&self) -> bool {
        self.case["timer_items"] != false
    }
    fn timer_summary(&self) -> Value {
        let (b, f) = *self.timer.borrow();
        json!({"batches": b, "fails": f})
    }
    fn db_log(&self, text: &str, level: &str, event: &str, details: Value) {
        self.call(json!(["db_log", text, level, event, details]));
    }
}

/// The scan answers by source, which `CandidatesHost::scan` does not name: each source's scan is served in turn.
struct Scanning<'h> {
    host: &'h Host,
    sources: RefCell<Vec<i64>>,
}

macro_rules! forward {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => { $(fn $name(&self, $($arg: $ty),*) -> $ret { self.host.$name($($arg),*) })* };
}

impl CandidatesHost for Scanning<'_> {
    forward! {
        print(line: &str) -> ();
        checkpoint() -> Result<(), PyFault>;
        state_save(state: &Value) -> Result<(), PyFault>;
        get_messages(ids: &[i64]) -> Result<Vec<Option<RouterMsg>>, PyFault>;
        has_db() -> bool;
        is_recorded(source: &str, message_id: i64) -> Result<bool, PyFault>;
        prefetch(pending: &[RouterMsg], state: &mut Value) -> Result<(), PyFault>;
        saved_oshashes(source: &str) -> Result<BTreeMap<i64, String>, PyFault>;
        ask_yes_no(prompt: &str, default: bool) -> bool;
    }
    fn scan(&self, _state: &mut Value) -> Result<ScanOutcome, PyFault> {
        self.host.call(json!(["scan"]));
        let source = self.sources.borrow_mut().remove(0);
        let ids = self.host.case["scan"].get(source.to_string()).cloned().unwrap_or(json!([1, 2, 3]));
        Ok(ScanOutcome::Messages(ids.as_array().unwrap().iter().map(|i| self.host.message(i.as_i64().unwrap()).unwrap()).collect()))
    }
}

impl TransferHost for Scanning<'_> {
    type Posted = (i64, TransferChannel);
    forward! {
        reset_timers() -> ();
        paused() -> bool;
        monotonic() -> f64;
        duplicate_keys(message: &RouterMsg, oshash: &str) -> Vec<DupKey>;
        post_one(source: &TransferChannel, message: &RouterMsg, state: &mut Value) -> Result<((i64, TransferChannel), f64), PyFault>;
        process_one(source: &TransferChannel, message: &RouterMsg, state: &mut Value) -> Result<bool, PyFault>;
        finish_moves(source: &TransferChannel, group: Vec<(i64, TransferChannel)>, state: &mut Value) -> Result<Vec<Option<PyFault>>, PyFault>;
        discard(posted: (i64, TransferChannel)) -> ();
        disconnect() -> ();
        timer_batch(size: usize) -> ();
        timer_failed() -> ();
        timer_text() -> String;
        timer_has_items() -> bool;
        timer_summary() -> Value;
        db_log(text: &str, level: &str, event: &str, details: Value) -> ();
    }
}

#[test]
fn runs_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let inner = Host {
            case: case.clone(),
            entities: all["entities"].clone(),
            destination: String::new(),
            calls: RefCell::new(vec![]),
            answers: RefCell::new(case["answers"].as_array().cloned().unwrap_or_default()),
            timer: RefCell::new((0, 0)),
        };
        let s = &case["setup"];
        let channel = |v: &Value| inner.channel(v.as_i64().unwrap()).unwrap();
        let text = |k: &str| s[k].as_str().unwrap().to_string();
        let setup = TransferSetup {
            source_mode: text("source_mode"),
            destination_mode: text("destination_mode"),
            orientation: text("orientation"),
            resolution_filter: text("resolution_filter"),
            max_minutes: s["max_minutes"].as_f64(),
            source_count: s["source_count"].as_i64().unwrap(),
            duplicate_policy: text("duplicate_policy"),
            cover_policy: text("cover_policy"),
            sources: s["sources"].as_array().unwrap().iter().map(channel).collect(),
            destination: channel(&s["destination"]),
            identity: s["identity"].as_array().unwrap().iter().map(channel).collect(),
            can_resume: s["can_resume"] == true,
            app_managed: s["app_managed"] == true,
        };
        let host = Host { destination: setup.destination.marked.clone(), ..inner };
        let scanning = Scanning { host: &host, sources: RefCell::new(setup.sources.iter().map(|s| s.raw_id).collect()) };
        let mut state: Value = serde_json::from_str(s["state_text"].as_str().unwrap()).unwrap();
        let mut index = DupIndex::from_entries(s["index"].as_array().cloned().unwrap().into_iter().map(|e| (e[0].clone(), e[1].clone())));
        let got = match run_transfer(&scanning, &setup, &mut state, &mut index, s["delivery_batch"].as_i64().unwrap()) {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"error": [e.class, e.text]}),
        };
        let calls = host.calls.borrow();
        let expected = case["calls"].as_array().unwrap();
        for (i, (g, e)) in calls.iter().zip(expected).enumerate() {
            assert_eq!(g, e, "{label}: call {i}");
        }
        assert_eq!(calls.len(), expected.len(), "{label}: number of calls");
        assert_eq!(got, case["result"], "{label}");
        if !case["final"].is_null() {
            assert_eq!(state, case["final"], "{label}: final state");
            let after: Vec<Value> = index.entries().into_iter().map(|(k, v)| json!([k, v])).collect();
            assert_eq!(Value::Array(after), case["index_after"], "{label}: index");
        }
    }
}
