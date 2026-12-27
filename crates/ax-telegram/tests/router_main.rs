//! Replays `router_main_cases.json` (recorded from Python by `tools/parity/gen_router_main_vectors.py`): the smart router's run, from
//! the channel choice to the summary, with every save of the state and where each failure ends the run.

use std::cell::RefCell;

use ax_config::pyfmt::py_repr_str;
use ax_telegram::duplicate_finder::Chan;
use ax_telegram::router_main::{smart_router_main, RouterMainHost, RouterOptions};
use ax_telegram::smart_router::{RouterScanStats, VideoRecord};
use ax_telegram::thumbnail_capture::PyError;
use serde_json::{json, Map, Value};

const CASES: &str = include_str!("router_main_cases.json");

fn raise(a: &Value) -> Result<Value, PyError> {
    if a == "interrupt" {
        return Err(("KeyboardInterrupt".into(), String::new()));
    }
    if let Some(rest) = a.as_str().and_then(|s| s.strip_prefix("error:")) {
        let (class, text) = rest.split_once(':').unwrap();
        let text = if class == "KeyError" { py_repr_str(text) } else { text.to_string() };
        return Err((class.into(), text));
    }
    Ok(a.clone())
}

fn chan(v: &Value) -> Chan {
    Chan { id: v["id"].as_i64().unwrap(), title: v["title"].as_str().map(str::to_string), username: v["username"].as_str().map(str::to_string) }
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

const DEFAULT_PICKS: &str = r#"[{"id": -100, "title": "Source", "username": null}, {"id": -200, "title": "Main", "username": null},
 {"id": -201, "title": null, "username": "missing"}, {"id": -202, "title": "Vertical", "username": null}, {"id": -203, "title": null, "username": null}]"#;

struct Host {
    case: Value,
    calls: RefCell<Vec<Value>>,
    picks: RefCell<Vec<Value>>,
    inputs: RefCell<Vec<Value>>,
    default_scan: Value,
}

impl Host {
    fn call(&self, v: Value) {
        self.calls.borrow_mut().push(v);
    }
    fn outcome(&self, id: i64, entry: &mut Map<String, Value>) -> Result<(), PyError> {
        let a = self.case["outcomes"].get(id.to_string()).cloned().unwrap_or_else(|| json!("ok"));
        if a == "ok" {
            entry.insert("status".into(), json!("COMPLETE"));
            entry.insert("source_deleted".into(), json!(true));
            return Ok(());
        }
        entry.insert("status".into(), json!("PAIR_COPIED"));
        raise(&a).map(drop)
    }
}

impl RouterMainHost for Host {
    fn print(&self, line: &str) {
        self.call(json!(["print", line]));
    }
    fn input(&self, prompt: &str) -> Result<String, PyError> {
        self.call(json!(["input", prompt]));
        let a = self.inputs.borrow_mut().remove(0);
        Ok(raise(&a)?.as_str().unwrap().into())
    }
    fn load_saved_state(&self) -> Option<Value> {
        self.case.get("saved").filter(|s| !s.is_null()).cloned()
    }
    fn save_state(&self, state: &Value) -> Result<(), PyError> {
        self.call(json!(["save", state]));
        Ok(())
    }
    fn state_file(&self) -> String {
        "STATE.json".into()
    }
    fn login(&self) -> Result<(), PyError> {
        self.call(json!(["login"]));
        raise(&self.case["login"]).map(drop)
    }
    fn get_me(&self) -> Result<(Option<String>, Option<String>), PyError> {
        self.call(json!(["get_me"]));
        let me = raise(self.case.get("me").unwrap_or(&json!({"first_name": "Ann", "username": "ann"})))?;
        Ok((me["first_name"].as_str().map(str::to_string), me["username"].as_str().map(str::to_string)))
    }
    fn choose_channel(&self, label: &str, exclude: Option<&[i64]>) -> Result<Chan, PyError> {
        self.call(json!(["choose", label, exclude]));
        let a = self.picks.borrow_mut().remove(0);
        Ok(chan(&raise(&a)?))
    }
    fn scan(&self, source: &Chan) -> Result<(Vec<VideoRecord>, RouterScanStats), PyError> {
        self.call(json!(["scan", source.id]));
        let a = raise(self.case.get("scan").unwrap_or(&self.default_scan))?;
        let s = &a[1];
        let stats = RouterScanStats {
            messages_scanned: s["messages_scanned"].as_i64().unwrap(),
            videos_found: s["videos_found"].as_u64().unwrap() as usize,
            orphan_images: s["orphan_images"].as_i64().unwrap(),
            elapsed_seconds: s["elapsed_seconds"].as_f64().unwrap(),
        };
        Ok((a[0].as_array().unwrap().iter().map(record).collect(), stats))
    }
    fn now_text(&self) -> String {
        "2026-12-27T10:00:00".into()
    }
    fn process_native(&self, source: &Chan, destination: &Chan, record: &Map<String, Value>, entry: &mut Map<String, Value>, role: &str) -> Result<(), PyError> {
        let id = record["message_id"].as_i64().unwrap();
        self.call(json!(["native", source.id, destination.id, id, role]));
        self.outcome(id, entry)
    }
    fn process_converted(&self, source: &Chan, destinations: &[(String, Chan)], record: &Map<String, Value>, entry: &mut Map<String, Value>) -> Result<(), PyError> {
        let id = record["message_id"].as_i64().unwrap();
        let dests: Vec<Value> = destinations.iter().map(|(r, c)| json!([r, c.id])).collect();
        self.call(json!(["converted", source.id, dests, id]));
        self.outcome(id, entry)
    }
    fn disconnect(&self) -> Result<(), PyError> {
        self.call(json!(["disconnect"]));
        raise(&self.case["disconnect"]).map(drop)
    }
}

#[test]
fn router_runs_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    // The generator's default scan: four videos, one of each classification.
    let default_scan = {
        json!([
            [
                {"message_id": 5, "filename": "v5.mp4", "size": 1000, "width": 1920, "height": 1080, "rotation": 0, "orientation": "HORIZONTAL", "streamable": true, "is_native_video": true, "is_document": false, "thumbnail_id": 6, "thumbnail_filename": "", "date": null},
                {"message_id": 7, "filename": "v7.mp4", "size": 1000, "width": 1080, "height": 1920, "rotation": 0, "orientation": "VERTICAL", "streamable": true, "is_native_video": true, "is_document": false, "thumbnail_id": null, "thumbnail_filename": "", "date": null},
                {"message_id": 9, "filename": "v9.mp4", "size": 1000, "width": 1920, "height": 1080, "rotation": 0, "orientation": "HORIZONTAL", "streamable": true, "is_native_video": true, "is_document": false, "thumbnail_id": null, "thumbnail_filename": "", "date": null},
                {"message_id": 11, "filename": "v11.mp4", "size": 1000, "width": 0, "height": null, "rotation": 0, "orientation": "HORIZONTAL", "streamable": null, "is_native_video": true, "is_document": false, "thumbnail_id": null, "thumbnail_filename": "", "date": null}
            ],
            {"messages_scanned": 1234567, "videos_found": 4, "orphan_images": 2, "elapsed_seconds": 1.5}
        ])
    };
    for case in all["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let picks: Vec<Value> = case.get("picks").cloned().unwrap_or_else(|| serde_json::from_str(DEFAULT_PICKS).unwrap()).as_array().unwrap().clone();
        let inputs = case.get("inputs").cloned().unwrap_or_else(|| json!(["y"])).as_array().unwrap().clone();
        let host = Host { case: case.clone(), calls: RefCell::new(vec![]), picks: RefCell::new(picks), inputs: RefCell::new(inputs), default_scan: default_scan.clone() };
        let o = RouterOptions {
            has_client: case["has_client"] == true,
            source: case.get("source").map(chan),
            destinations: case.get("dests").and_then(Value::as_array).map(|d| d.iter().map(|p| (p[0].as_str().unwrap().to_string(), chan(&p[1]))).collect()),
            auto_confirm: case["auto_confirm"] == true,
            disconnect_client: case["disconnect_client"].as_bool().unwrap_or(true),
        };
        let got = smart_router_main(&host, &o);
        assert_eq!(got.err().map(|(c, t)| json!([c, t])).unwrap_or(Value::Null), case["error"], "{label}");
        let calls = host.calls.borrow();
        let expected = case["calls"].as_array().unwrap();
        for (i, (g, e)) in calls.iter().zip(expected).enumerate() {
            assert_eq!(g, e, "{label}: call {i}");
        }
        assert_eq!(calls.len(), expected.len(), "{label}: number of calls");
    }
}
