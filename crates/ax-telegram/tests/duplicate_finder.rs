//! Replays `duplicate_finder_cases.json` (recorded from Python by `tools/parity/gen_duplicate_finder_vectors.py`): single duplicate
//! moves and whole runs, with every call, line printed and state saved.

use std::collections::BTreeSet;
use std::sync::Mutex;

use ax_telegram::duplicate_finder::{destination_filename, duplicate_finder_main, duplicate_move, state_load, Action, Audit, Chan, DupHost, Item, MainOptions};
use ax_telegram::thumbnail_capture::PyError;
use serde_json::{json, Value};

const CASES: &str = include_str!("duplicate_finder_cases.json");

fn item(v: &Value) -> Option<Item> {
    (!v.is_null()).then(|| Item {
        id: v["id"].as_i64().unwrap(),
        video: v["video"] == true,
        photo: v["photo"] == true,
        document: v["document"] == true,
        file_name: v["file_name"].as_str().map(str::to_string),
        size: v["size"].as_i64().unwrap(),
    })
}

fn action(v: &Value) -> Action {
    Action {
        kind: v["type"].as_str().unwrap().into(),
        message_ids: v["message_ids"].as_array().unwrap().iter().map(|x| x.as_i64().unwrap()).collect(),
        video: item(&v["video"]),
        thumbnail: item(&v["thumbnail"]),
        reason: v["reason"].as_str().unwrap_or("").into(),
    }
}

fn chan(v: &Value) -> Chan {
    Chan { id: v["id"].as_i64().unwrap(), title: v["title"].as_str().map(str::to_string), username: v["username"].as_str().map(str::to_string) }
}

fn raised(v: &Value) -> Option<PyError> {
    let s = v.as_str()?.strip_prefix("raise:")?;
    let (class, text) = s.split_once(':').unwrap();
    Some((class.into(), text.into()))
}

struct Host<'a> {
    case: &'a Value,
    events: Mutex<Vec<Value>>,
    disk: Mutex<Option<Value>>,
    copies: Mutex<Vec<Value>>,
    inputs: Mutex<Vec<Value>>,
    yes: Mutex<Vec<Value>>,
    choose: Mutex<Vec<Value>>,
}

impl<'a> Host<'a> {
    fn new(case: &'a Value) -> Self {
        let list = |k: &str| Mutex::new(case[k].as_array().cloned().unwrap_or_default());
        Host {
            case,
            events: Mutex::new(vec![]),
            disk: Mutex::new(case.get("state").cloned()),
            copies: list("copies"),
            inputs: list("inputs"),
            yes: list("yes"),
            choose: list("choose"),
        }
    }
    fn push(&self, v: Value) {
        self.events.lock().unwrap().push(v);
    }
    fn next_copy(&self) -> Result<i64, PyError> {
        let v = self.copies.lock().unwrap().remove(0);
        raised(&v).map_or_else(|| Ok(v.as_i64().unwrap()), Err)
    }
}

impl DupHost for Host<'_> {
    fn startup_errors(&self) -> Vec<String> {
        self.case["startup_errors"].as_array().map(|a| a.iter().map(|s| s.as_str().unwrap().to_string()).collect()).unwrap_or_default()
    }
    fn print(&self, line: &str) {
        self.push(json!(["print", line]));
    }
    fn load_state(&self) -> Value {
        self.push(json!(["load_state"]));
        self.disk.lock().unwrap().clone().unwrap_or_else(|| json!({}))
    }
    fn save_state(&self, state: &Value) {
        self.push(json!(["save_state", state]));
        *self.disk.lock().unwrap() = Some(state.clone());
    }
    fn login(&self) -> Result<(), PyError> {
        self.push(json!(["login"]));
        match self.case["login_fault"].as_str() {
            Some(f) => {
                let (c, t) = f.split_once(':').unwrap();
                Err((c.into(), t.into()))
            }
            None => Ok(()),
        }
    }
    fn load_catalog(&self) -> Result<(), PyError> {
        self.push(json!(["catalog"]));
        Ok(())
    }
    fn choose_channel(&self, label: &str, blocked: &BTreeSet<i64>, show_catalog: bool, source_id: Option<i64>) -> Result<Chan, PyError> {
        self.push(json!(["choose", label, blocked, show_catalog, source_id]));
        Ok(chan(&self.choose.lock().unwrap().remove(0)))
    }
    fn input(&self, prompt: &str) -> Result<String, PyError> {
        self.push(json!(["input", prompt]));
        let v = self.inputs.lock().unwrap().remove(0);
        raised(&v).map_or_else(|| Ok(v.as_str().unwrap().to_string()), Err)
    }
    fn ask_yes_no(&self, prompt: &str, default: bool) -> Result<bool, PyError> {
        self.push(json!(["ask", prompt, default]));
        Ok(self.yes.lock().unwrap().remove(0) == true)
    }
    fn scan(&self, source: &Chan) -> Result<Audit, PyError> {
        self.push(json!(["scan", source.id]));
        let audit = &self.case["scans"][source.id.to_string()];
        if let Some(e) = raised(audit) {
            return Err(e);
        }
        Ok(Audit { actions: audit["actions"].as_array().unwrap().iter().map(action).collect(), messages_scanned: audit["n"].as_i64().unwrap() })
    }
    fn copy_as_document(&self, source: &Chan, trash: &Chan, m: &Item, name: &str) -> Result<i64, PyError> {
        self.push(json!(["copy_doc", source.id, trash.id, m.id, name]));
        self.next_copy()
    }
    fn forward_without_tag(&self, source: &Chan, trash: &Chan, m: &Item) -> Result<i64, PyError> {
        self.push(json!(["forward", source.id, trash.id, m.id]));
        self.next_copy()
    }
    fn get_message(&self, c: &Chan, id: i64) -> Result<Option<Item>, PyError> {
        self.push(json!(["get", c.id, id]));
        let v = &self.case["trash"][id.to_string()];
        raised(v).map_or_else(|| Ok(item(v)), Err)
    }
    fn get_messages(&self, c: &Chan, ids: &[i64]) -> Result<Vec<Option<Item>>, PyError> {
        self.push(json!(["get_many", c.id, ids]));
        let still: Vec<i64> = self.case["remaining"].as_array().map(|a| a.iter().map(|x| x.as_i64().unwrap()).collect()).unwrap_or_default();
        Ok(ids
            .iter()
            .map(|&i| still.contains(&i).then_some(Item { id: i, video: true, photo: false, document: true, file_name: None, size: 0 }))
            .collect())
    }
    fn delete_after_verify(&self, source: &Chan, ids: &[i64]) -> Result<(), PyError> {
        self.push(json!(["delete", source.id, ids]));
        match self.case["delete_fault"].as_str() {
            Some(f) => {
                let (c, t) = f.split_once(':').unwrap();
                Err((c.into(), t.into()))
            }
            None => Ok(()),
        }
    }
    fn now(&self) -> String {
        "2026-12-26T10:11:12".into()
    }
    fn disconnect(&self) {
        self.push(json!(["disconnect"]));
    }
}

fn check(case: &Value, host: &Host<'_>, got: Result<Value, PyError>) {
    let label = case["label"].as_str().unwrap();
    match got {
        Ok(v) => assert_eq!(v, case["ok"], "{label}"),
        Err((class, text)) => {
            assert_eq!(Some(class.as_str()), case["error"].as_str(), "{label}: {text}");
            assert_eq!(text, case["text"].as_str().unwrap(), "{label}");
        }
    }
    let events = host.events.lock().unwrap();
    let want = case["events"].as_array().unwrap();
    for (i, (g, w)) in events.iter().zip(want).enumerate() {
        assert_eq!(g, w, "{label}: event {i}");
    }
    assert_eq!(events.len(), want.len(), "{label}: events");
    assert_eq!(host.disk.lock().unwrap().clone().unwrap_or(Value::Null), case["disk"], "{label}: disk");
}

#[test]
fn moves_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let cases = all["moves"].as_array().unwrap();
    assert!(cases.len() >= 30);
    for case in cases {
        let host = Host::new(case);
        let mut state = state_load(&host);
        let source = Chan { id: 100, title: Some("Source A".into()), username: None };
        let trash = Chan { id: 900, title: Some("Trash".into()), username: None };
        let got = duplicate_move(&host, &source, &trash, &action(&case["action"]), &mut state).map(|b| json!(b));
        check(case, &host, got);
    }
}

#[test]
fn runs_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let cases = all["mains"].as_array().unwrap();
    assert!(cases.len() >= 20);
    for case in cases {
        let host = Host::new(case);
        let o = &case["opts"];
        let opts = MainOptions {
            has_client: o["has_client"] == true,
            source: (!o["source"].is_null()).then(|| chan(&o["source"])),
            trash: (!o["trash"].is_null()).then(|| chan(&o["trash"])),
            auto_confirm: o["auto_confirm"] == true,
            disconnect_client: o["disconnect"] != false,
        };
        let got = duplicate_finder_main(&host, &opts).map(|()| Value::Null);
        check(case, &host, got);
    }
}

#[test]
fn destination_names_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["names"].as_array().unwrap() {
        assert_eq!(destination_filename(&item(&case["item"]).unwrap()), case["name"].as_str().unwrap(), "{case}");
    }
}
