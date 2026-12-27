//! Replays `transfer_verified_cases.json` (recorded from Python by `tools/parity/gen_transfer_verified_vectors.py`): what the transfer
//! job gives the delivery ledger, the playback assets and the caption sync for a verified copy, and the destination registry sync, with
//! the document registry's rows afterwards.

use std::cell::RefCell;

use ax_db::rusqlite::types::ValueRef;
use ax_db::rusqlite::Connection;
use ax_telegram::mover_scan::PyFault;
use ax_telegram::transfer_verified::{
    record_verified_transfer_location, sync_verified_destination_registry, DestinationMessage, RegistrySyncHost, SourceMessage, VerifiedHost, VerifiedPair,
};
use serde_json::{json, Map, Value};

const CASES: &str = include_str!("transfer_verified_cases.json");

fn fault(v: &Value) -> PyFault {
    PyFault { class: v["class"].as_str().unwrap().into(), text: v["text"].as_str().unwrap().into(), seconds: 0 }
}

fn answer(v: &Value) -> Result<Value, PyFault> {
    match v.get("error") {
        Some(e) => Err(fault(e)),
        None => Ok(v.clone()),
    }
}

fn database(case: &Value, schema: &[&str]) -> Option<Connection> {
    if case["db"] == false {
        return None;
    }
    let c = Connection::open_in_memory().unwrap();
    if case["tables"] != false {
        for sql in schema {
            c.execute_batch(sql).unwrap();
        }
    }
    for sql in case["rows"].as_array().into_iter().flatten() {
        c.execute_batch(sql.as_str().unwrap()).unwrap();
    }
    Some(c)
}

fn cell(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) | ValueRef::Blob(t) => json!(String::from_utf8_lossy(t)),
    }
}

fn dump(c: Option<&Connection>) -> Value {
    let Some(c) = c else { return Value::Null };
    let mut out = Map::new();
    for table in ["telegram_document_registry", "telegram_document_locations"] {
        let rows = c.prepare(&format!("SELECT * FROM {table} ORDER BY rowid")).ok().map(|mut stmt| {
            let names: Vec<String> = stmt.column_names().map(str::to_string).collect();
            let mut rows = stmt.query([]).unwrap();
            let mut all = vec![];
            while let Some(r) = rows.next().unwrap() {
                let mut item = Map::new();
                for (i, n) in names.iter().enumerate() {
                    item.insert(n.clone(), cell(r.get_ref(i).unwrap()));
                }
                all.push(Value::Object(item));
            }
            Value::Array(all)
        });
        out.insert(table.into(), rows.unwrap_or(Value::Null));
    }
    Value::Object(out)
}

struct Host {
    case: Value,
    calls: RefCell<Vec<Value>>,
}

impl VerifiedHost for Host {
    fn record_verified_delivery(&self, arguments: &Map<String, Value>) -> Result<Value, PyFault> {
        self.calls.borrow_mut().push(json!(["record_verified_delivery", arguments]));
        answer(self.case.get("ledger").unwrap_or(&json!({"library_media_id": 0})))
    }
    fn register_playback_assets(&self, arguments: &Map<String, Value>) -> Result<(), PyFault> {
        self.calls.borrow_mut().push(json!(["register_playback_assets", arguments]));
        answer(self.case.get("assets").unwrap_or(&json!({}))).map(|_| ())
    }
    fn sync_caption(&self, library_media_id: i64) -> Result<(), PyFault> {
        self.calls.borrow_mut().push(json!(["sync_caption", library_media_id]));
        answer(self.case.get("sync").unwrap_or(&json!({}))).map(|_| ())
    }
    fn db_log(&self, line: &str, level: &str) {
        self.calls.borrow_mut().push(json!(["db_log", line, level]));
    }
}

fn get(v: &Value, k: &str) -> Value {
    v.get(k).cloned().unwrap_or(Value::Null)
}

#[test]
fn records_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let schema: Vec<&str> = all["schema"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect();
    for case in all["records"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let db = database(case, &schema);
        let spec = &case["message"];
        let (file, video) = (&spec["file"], &spec["video"]);
        let message = SourceMessage {
            id: spec.get("id").cloned().unwrap_or(json!(7)),
            text: get(spec, "text"),
            file_duration: get(file, "duration"),
            file_size: get(file, "size"),
            video_w: get(video, "w"),
            video_width: get(video, "width"),
            video_h: get(video, "h"),
            video_height: get(video, "height"),
            safe_name: case["safe_name"].as_str().unwrap().into(),
        };
        let (video_id, thumb_id) = (case.get("video_id").cloned().unwrap_or(json!(50)), case.get("thumb_id").cloned().unwrap_or(json!(51)));
        let (action, filename, file_path) = (get(case, "action"), get(case, "filename"), get(case, "file_path"));
        let pair = VerifiedPair {
            source_channel: "-1002",
            destination_channel: "-1003",
            destination_video_id: &video_id,
            destination_thumb_id: &thumb_id,
            has_client: case["client"] != false,
            action: &action,
            caption: case.get("caption"),
            video_meta: case.get("video_meta"),
            filename: &filename,
            file_path: &file_path,
            destination_message: case["destination_message"].as_i64(),
        };
        let host = Host { case: case.clone(), calls: RefCell::new(vec![]) };
        let got = match record_verified_transfer_location(&host, db.as_ref(), &message, &pair) {
            Ok(()) => json!({"ok": null}),
            Err(e) => json!({"error": [e.class, e.text]}),
        };
        assert_eq!(got, case["result"], "{label}");
        assert_eq!(json!(*host.calls.borrow()), case["calls"], "{label}: calls");
    }
}

impl RegistrySyncHost for Host {
    fn has_client(&self) -> bool {
        self.case["client"] != false
    }
    fn get_message(&self, message_id: i64) -> Result<Option<DestinationMessage>, PyFault> {
        self.calls.borrow_mut().push(json!(["get_message", message_id]));
        let fetched = answer(&self.case["fetched"])?;
        Ok(match fetched {
            Value::Array(items) => items.iter().find(|i| !i.is_null()).map(destination),
            Value::Null => None,
            one => Some(destination(&one)),
        })
    }
    fn db_log(&self, line: &str, level: &str) {
        self.calls.borrow_mut().push(json!(["db_log", line, level]));
    }
}

fn destination(v: &Value) -> DestinationMessage {
    DestinationMessage { id: get(v, "id"), record: v.get("record").cloned().filter(|r| !r.is_null()), file_name: get(v, "name"), file_size: get(v, "size") }
}

#[test]
fn syncs_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let schema: Vec<&str> = all["schema"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect();
    for case in all["syncs"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let db = database(case, &schema);
        let host = Host { case: case.clone(), calls: RefCell::new(vec![]) };
        let (video_id, thumb_id) = (case.get("video_id").cloned().unwrap_or(json!(60)), case.get("thumb_id").cloned().unwrap_or(json!(61)));
        let given = case.get("given").filter(|g| !g.is_null()).map(destination);
        let got = sync_verified_destination_registry(&host, db.as_ref(), case["now"].as_str().unwrap(), "-1003", &video_id, &thumb_id, given.as_ref());
        assert_eq!(got, case["result"], "{label}");
        assert_eq!(json!(*host.calls.borrow()), case["calls"], "{label}: calls");
        assert_eq!(dump(db.as_ref()), case["after"], "{label}: registry");
    }
}
