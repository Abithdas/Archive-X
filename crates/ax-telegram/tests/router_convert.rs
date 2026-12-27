//! Replays `router_convert_cases.json` (recorded from Python by `tools/parity/gen_router_convert_vectors.py`): the caption's name swap,
//! and the move of a video that needs converting, step by step, with the state entry at each save.

mod winpath;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use winpath::*;

use ax_config::pyfmt::py_repr_str;
use ax_telegram::duplicate_finder::Chan;
use ax_telegram::organizer::{OrgFile, OrgMsg};
use ax_telegram::router_convert::{caption_with_converted_name, process_converted_or_fallback, ConvertHost};
use ax_telegram::router_native::{NativeHost, Sheet};
use ax_telegram::smart_router::RouterMsg;
use ax_telegram::thumbnail_capture::PyError;
use ax_telegram::vertical_archiver::DimsInput;
use serde_json::{json, Map, Value};

const CASES: &str = include_str!("router_convert_cases.json");

#[test]
fn captions_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for c in all["captions"].as_array().unwrap() {
        let s = |i: usize| c[i].as_str().unwrap();
        assert_eq!(caption_with_converted_name(s(0), s(1), s(2)), s(3), "{c}");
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
    saves: Cell<u64>,
    td: RefCell<Option<PathBuf>>,
}

impl Host {
    fn call(&self, v: Value) {
        self.calls.borrow_mut().push(v);
    }
    fn answer(&self, k: &str, default: Value) -> Result<Value, PyError> {
        raise(self.case.get(k).unwrap_or(&default))
    }
}

fn message(v: &Value) -> Option<RouterMsg> {
    (!v.is_null()).then(|| RouterMsg {
        msg: OrgMsg { id: v["id"].as_i64().unwrap(), video: true, photo: false, document: None, file: Some(OrgFile { name: v["name"].as_str().map(str::to_string), mime: None }) },
        dims: DimsInput::default(),
        size: v["size"].as_i64().unwrap_or(0),
        date: None,
        file_duration: None,
    })
}

fn chan(v: &Value) -> Chan {
    Chan { id: v["id"].as_i64().unwrap(), title: v["title"].as_str().map(str::to_string), username: v["username"].as_str().map(str::to_string) }
}

fn name(p: &Path) -> String {
    p.file_name().unwrap().to_string_lossy().into_owned()
}

impl NativeHost for Host {
    fn get_source_video(&self, source: &Chan, message_id: i64) -> Result<Option<RouterMsg>, PyError> {
        self.call(json!(["get", source.id, message_id]));
        Ok(message(&self.answer("get", json!({"id": 5, "name": "Clip.mkv", "size": 5 * 1024 * 1024}))?))
    }
    fn catalogue_caption(&self, source: &Chan, video: &RouterMsg) -> Result<String, PyError> {
        self.call(json!(["caption", source.id, video.msg.id]));
        Ok(self.answer("caption", json!("Watch Clip.mkv"))?.as_str().unwrap().into())
    }
    fn contact_sheet(&self, _: &Chan, _: &RouterMsg, _: &Path, _: &Value, _: i64, _: &str) -> Result<Sheet, PyError> {
        unreachable!("a converted move makes its sheet from the local file")
    }
    fn lock_destination(&self, destination: &Chan) {
        self.call(json!(["lock", destination.id]));
    }
    fn unlock_destination(&self, destination: &Chan) {
        self.call(json!(["unlock", destination.id]));
    }
    fn send_video_with_cover(&self, _: &Chan, _: &RouterMsg, _: &[u8], _: &str) -> Result<i64, PyError> {
        unreachable!("a converted move sends the local file")
    }
    fn delete_destination_messages(&self, destination: &Chan, ids: &[i64]) -> Result<(), PyError> {
        self.call(json!(["delete_dest", destination.id, ids]));
        self.answer("delete_dest", Value::Null).map(drop)
    }
    fn upload_thumbnail(&self, destination: &Chan, cover: &[u8], video_name: &str) -> Result<i64, PyError> {
        self.call(json!(["upload", destination.id, String::from_utf8_lossy(cover), video_name]));
        Ok(self.answer("upload", json!(51))?.as_i64().unwrap_or(0))
    }
    fn verify_pair(&self, _: &Chan, _: &Value, _: &Value, _: &str, _: &RouterMsg, _: bool) -> Result<(bool, String), PyError> {
        unreachable!("a converted move is checked against the converted file")
    }
    fn resolve_source_thumbnail(&self, source: &Chan, video: &RouterMsg, known: Option<i64>) -> Result<Option<i64>, PyError> {
        self.call(json!(["resolve", source.id, video.msg.id, known]));
        Ok(self.answer("resolve", Value::Null)?.as_i64())
    }
    fn store_still(&self, _: &Chan, _: &Value, _: &Value, _: &Chan, _: &RouterMsg, _: Option<&Path>) -> Result<bool, PyError> {
        unreachable!("a converted move stores no still here")
    }
    fn cleanup(&self, _: &Chan, _: &RouterMsg) {
        unreachable!("a converted move clears its local file")
    }
    fn delete_source(&self, source: &Chan, ids: &[i64]) -> Result<(), PyError> {
        self.call(json!(["delete_source", source.id, ids]));
        self.answer("delete_source", Value::Null).map(drop)
    }
    fn mark_thumbnail_deleted(&self, source: &Chan, message_id: i64) -> Result<(), PyError> {
        self.call(json!(["mark", source.id, message_id]));
        self.answer("mark", Value::Null).map(drop)
    }
    fn save_state(&self, entry: &Map<String, Value>) -> Result<(), PyError> {
        self.saves.set(self.saves.get() + 1);
        self.call(json!(["save", entry]));
        if self.case["fail_save"].as_u64() == Some(self.saves.get()) {
            return Err(("OSError".into(), "disk full".into()));
        }
        Ok(())
    }
    fn print(&self, line: &str) {
        self.call(json!(["print", line]));
    }
}

impl ConvertHost for Host {
    fn get_source_thumbnail(&self, source: &Chan, message_id: i64) -> Result<(), PyError> {
        self.call(json!(["get", source.id, message_id]));
        self.answer("get_thumb", Value::Null).map(drop)
    }
    fn download(&self, source: &Chan, video: &RouterMsg, path: &Path, with_progress: bool) -> Result<(), PyError> {
        let td = path.ancestors().find(|a| a.file_name().is_some_and(|n| n.to_string_lossy().starts_with("tg_router_convert_"))).unwrap();
        *self.td.borrow_mut() = Some(td.to_path_buf());
        self.call(json!(["download", source.id, video.msg.id, name(path), with_progress]));
        self.answer("download", Value::Null).map(drop)
    }
    fn convert(&self, input: &Path, output: &Path, label: &str, timeout: i64) -> Result<Map<String, Value>, PyError> {
        self.call(json!(["wait_for", timeout]));
        self.call(json!(["convert", name(input), name(output), format!("CONV:{label}")]));
        let meta = self.answer("meta", json!({"width": 1920, "height": 1080, "video_codec": "h264", "duration": 60.0}))?;
        if self.case["no_output"] != true {
            std::fs::write(output, vec![b'V'; self.case["out_bytes"].as_u64().unwrap_or(2048) as usize]).unwrap();
        }
        Ok(meta.as_object().unwrap().clone())
    }
    fn local_contact_sheet(
        &self,
        source: &Chan,
        video: &RouterMsg,
        tempdir: &Path,
        explicit: &Value,
        output: &Path,
        display: &str,
        timeout: i64,
        label: &str,
    ) -> Result<Sheet, PyError> {
        self.call(json!(["watchdog", timeout, label]));
        let prefixed = name(tempdir).starts_with("tg_router_convert_");
        self.call(json!(["sheet", source.id, video.msg.id, explicit, true, false, name(output), display, prefixed]));
        let a = self.answer("sheet", json!({"data": "GRID", "kind": "playback-contact-sheet-36", "path": "Clip_contact-sheet.jpg"}))?;
        Ok(Sheet { data: a["data"].as_str().unwrap().as_bytes().to_vec(), kind: a["kind"].as_str().unwrap().into(), path: a["path"].as_str().map(|p| tempdir.join(p)) })
    }
    fn send_local_video(&self, destination: &Chan, path: &Path, cover: &[u8], caption: &str) -> Result<i64, PyError> {
        self.call(json!([
            "send_local",
            destination.id,
            name(path),
            path.exists(),
            String::from_utf8_lossy(cover),
            caption,
            "P:VIDEO UPLOAD:True",
            "S:VIDEO UPLOAD",
            true
        ]));
        Ok(self.answer("send", json!(50))?.as_i64().unwrap())
    }
    fn verify_converted(
        &self,
        destination: &Chan,
        video_id: &Value,
        thumb_id: &Value,
        video_name: &str,
        meta: &Map<String, Value>,
        adjacent: bool,
    ) -> Result<(bool, String), PyError> {
        self.call(json!(["verify", destination.id, video_id, thumb_id, video_name, "VIDEO", meta, adjacent]));
        let a = self.answer("verify", json!([true, "video + thumbnail pair verified"]))?;
        Ok((a[0].as_bool().unwrap(), a[1].as_str().unwrap().into()))
    }
    fn cleanup_converted(&self, source: &Chan, video: &RouterMsg, path: &Path) {
        self.call(json!(["cleanup", source.id, video.msg.id, name(path), true]));
    }
}

#[test]
fn converted_moves_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let source = chan(&all["source"]);
    let default_dests = json!({"MAIN_STREAMABLE": {"id": -200, "title": "Main", "username": null}, "VERTICAL": {"id": -300, "title": "Vertical", "username": null}});
    for case in all["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let host = Host { case: case.clone(), calls: RefCell::new(vec![]), saves: Cell::new(0), td: RefCell::new(None) };
        let dests: BTreeMap<String, Chan> = case.get("dests").unwrap_or(&default_dests).as_object().unwrap().iter().map(|(k, v)| (k.clone(), chan(v))).collect();
        let record = case.get("record").cloned().unwrap_or_else(|| json!({"message_id": 5}));
        let mut entry = case.get("entry").and_then(Value::as_object).cloned().unwrap_or_default();
        let got = process_converted_or_fallback(&host, &source, &dests, record.as_object().unwrap(), &mut entry);
        let got = json!({"error": got.err().map(|(c, t)| json!([c, t])), "calls": *host.calls.borrow(), "final": entry});
        let td = host.td.borrow().as_ref().map(|td| td.to_string_lossy().into_owned());
        let got = match td {
            Some(td) => posix_value(&got, &[(&td, "<td>")]),
            None => posix_value(&got, &[]),
        };
        assert_eq!(got["error"], case["error"], "{label}");
        assert_eq!(got["calls"], case["calls"], "{label}: calls");
        assert_eq!(got["final"], case["final"], "{label}: final entry");
    }
}
