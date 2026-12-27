//! Replays `channel_cleanup_cases.json` (recorded from Python by `tools/parity/gen_channel_cleanup_vectors.py`): the channel cleanup
//! job, from its questions to each channel's repairs and orphans and its summary.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::Path;

use ax_telegram::channel_cleanup::{channel_cleanup_job_main, CleanupAudit, CleanupHost, CleanupMsg, CleanupOptions};
use ax_telegram::duplicate_finder::Chan;
use ax_telegram::organizer::{Audit, OrgFile, OrgMsg};
use ax_telegram::organizer_run::OrganizerHost;
use ax_telegram::thumbnail_capture::PyError;
use serde_json::{json, Value};

const CASES: &str = include_str!("channel_cleanup_cases.json");

fn org(v: &Value) -> Option<OrgMsg> {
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

fn cleanup_msg(v: &Value) -> CleanupMsg {
    CleanupMsg { msg: org(v).unwrap(), text: v["text"].as_str().unwrap_or("").to_string() }
}

struct Host {
    case: Value,
    all: Value,
    calls: RefCell<Vec<Value>>,
    answers: RefCell<Vec<Value>>,
    choices: RefCell<Vec<i64>>,
}

impl Host {
    fn call(&self, v: Value) {
        self.calls.borrow_mut().push(v);
    }
    fn chan(&self, id: i64) -> Chan {
        Chan { id, title: self.all["chans"][id.to_string()].as_str().map(str::to_string), username: None }
    }
    fn fault(&self, name: &str, key: impl std::fmt::Display) -> Result<(), PyError> {
        match self.case["faults"].get(format!("{name}:{key}")) {
            Some(f) => Err((f["class"].as_str().unwrap().into(), f["text"].as_str().unwrap().into())),
            None => Ok(()),
        }
    }
    fn by_id<'v>(&'v self, field: &str, id: i64) -> Option<&'v Value> {
        self.case[field].get(id.to_string())
    }
}

impl OrganizerHost for Host {
    fn print(&self, line: &str) {
        self.call(json!(["print", line]));
    }
    fn load_state(&self) -> Option<Value> {
        Some(self.case.get("organizer").cloned().unwrap_or(json!({})))
    }
    fn save_state(&self, state: &Value) {
        self.call(json!(["save_state", state]));
    }
    fn state_file(&self) -> String {
        unreachable!()
    }
    fn login(&self) -> Result<(), PyError> {
        self.call(json!(["login"]));
        Ok(())
    }
    fn get_me(&self) -> Result<(Option<String>, Option<String>), PyError> {
        unreachable!()
    }
    fn load_catalog(&self) -> Result<(), PyError> {
        self.call(json!(["load_catalog"]));
        Ok(())
    }
    fn choose_channel(&self, label: &str, blocked: &BTreeSet<i64>, _source_id: Option<i64>, show_catalog: bool) -> Result<Chan, PyError> {
        self.call(json!(["choose", label, blocked, show_catalog]));
        Ok(self.chan(self.choices.borrow_mut().remove(0)))
    }
    fn scan(&self, _source: &Chan) -> Result<Audit, PyError> {
        unreachable!()
    }
    fn input(&self, prompt: &str) -> Result<String, PyError> {
        self.call(json!(["input", prompt]));
        Ok(self.case["count"].as_str().unwrap_or("1").to_string())
    }
    fn now(&self) -> String {
        self.all["now"].as_str().unwrap().to_string()
    }
    fn forward_without_tag(&self, _d: &Chan, _s: &Chan, _v: &OrgMsg) -> Result<i64, PyError> {
        unreachable!()
    }
    fn generate_thumbnail(&self, _s: &Chan, _v: &OrgMsg, _t: &Path) -> Result<(), PyError> {
        unreachable!()
    }
    fn upload_thumbnail_document(&self, _d: &Chan, _p: &Path) -> Result<i64, PyError> {
        unreachable!()
    }
    fn get_message(&self, chan: &Chan, id: i64) -> Result<Option<OrgMsg>, PyError> {
        self.call(json!(["get_message", chan.id, id]));
        Ok(match self.case.get("trash_check") {
            None => Some(OrgMsg {
                id,
                document: Some(vec!["DocumentAttributeFilename".into()]),
                file: Some(OrgFile { name: Some("x.jpg".into()), mime: Some("image/jpeg".into()) }),
                ..Default::default()
            }),
            Some(spec) => org(spec),
        })
    }
    fn delete_after_verify(&self, source: &Chan, ids: &[i64]) -> Result<(), PyError> {
        self.call(json!(["delete", source.id, ids]));
        self.fault("delete", ids[0])
    }
    fn copy_existing_thumbnail(&self, trash: &Chan, source: &Chan, image: &OrgMsg, name: &str, _tempdir: &Path) -> Result<i64, PyError> {
        self.call(json!(["copy_existing", trash.id, source.id, image.id, name]));
        self.fault("copy_existing", image.id)?;
        Ok(3000 + image.id)
    }
    fn disconnect(&self) {
        self.call(json!(["disconnect"]));
    }
}

impl CleanupHost for Host {
    type Cover = String;
    fn load_cleanup_state(&self) -> Value {
        self.case.get("saved").cloned().unwrap_or(json!({}))
    }
    fn save_cleanup_state(&self, state: &Value) {
        self.call(json!(["save_cleanup", state]));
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
    fn scan_channel(&self, source: &Chan) -> Result<CleanupAudit, PyError> {
        self.call(json!(["scan", source.id]));
        self.fault("scan", source.id)?;
        let a = self.case["audits"].get(source.id.to_string()).unwrap_or(&self.all["audit"]);
        Ok(CleanupAudit {
            videos: a["videos"].as_array().unwrap().iter().map(cleanup_msg).collect(),
            matches: a["matches"].as_object().unwrap().iter().map(|(k, v)| (k.parse().unwrap(), org(v).unwrap())).collect(),
            orphan_images: a["orphans"].as_array().unwrap().iter().filter_map(org).collect(),
        })
    }
    fn fetch_video(&self, source: &Chan, id: i64) -> Result<Option<CleanupMsg>, PyError> {
        self.call(json!(["fetch_video", source.id, id]));
        self.fault("fetch", id)?;
        if self.case["gone"].as_array().is_some_and(|g| g.contains(&json!(id))) {
            return Ok(None);
        }
        Ok(self.by_id("store", id).map(cleanup_msg))
    }
    fn find_source_thumbnail(&self, source: &Chan, video: &CleanupMsg) -> Result<Option<OrgMsg>, PyError> {
        let id = video.msg.id;
        self.call(json!(["find_thumb", source.id, id]));
        self.fault("find_thumb", id)?;
        let thumbs = self
            .case
            .get("old_thumbs")
            .cloned()
            .unwrap_or(json!({"1": {"id": 2, "document": ["DocumentAttributeFilename"], "file": {"name": "A.jpg", "mime": "image/jpeg"}}}));
        Ok(thumbs.get(id.to_string()).and_then(org))
    }
    fn prepare_caption(&self, source: &Chan, video: &CleanupMsg) -> Result<String, PyError> {
        let id = video.msg.id;
        self.call(json!(["caption", source.id, id]));
        self.fault("caption", id)?;
        Ok(self.by_id("captions", id).map(|c| c.as_str().unwrap().to_string()).unwrap_or(format!("Title {id}")))
    }
    fn select_thumbnail(&self, source: &Chan, video: &CleanupMsg) -> Result<(Option<String>, Value), PyError> {
        let id = video.msg.id;
        self.call(json!(["select_thumb", source.id, id]));
        self.fault("select", id)?;
        let cover = self.by_id("covers", id).map(|c| c.as_str().unwrap().to_string()).unwrap_or(format!("cover{id}"));
        Ok(((!cover.is_empty()).then_some(cover), self.case.get("kind").cloned().unwrap_or(json!("SNAPSHOT"))))
    }
    fn copy_video(&self, source: &Chan, video: &CleanupMsg, cover: &String, caption: &str) -> Result<i64, PyError> {
        self.call(json!(["copy_video", source.id, video.msg.id, cover, caption]));
        self.fault("copy", video.msg.id)?;
        Ok(1000 + video.msg.id)
    }
    fn upload_thumbnail(&self, source: &Chan, cover: &String, name: &str) -> Result<i64, PyError> {
        self.call(json!(["upload_thumb", source.id, cover, name]));
        Ok(2000 + self.calls.borrow().iter().filter(|c| c[0] == "upload_thumb").count() as i64)
    }
    fn verify_pair(&self, source: &Chan, video_id: i64, thumb_id: i64, name: &str, expected: &CleanupMsg) -> Result<(bool, String), PyError> {
        self.call(json!(["verify", source.id, video_id, thumb_id, name, expected.msg.id]));
        self.fault("verify", video_id - 1000)?;
        let v = self.by_id("verify", video_id - 1000).cloned().unwrap_or(json!([true, "ok"]));
        Ok((v[0] == true, v[1].as_str().unwrap().to_string()))
    }
}

#[test]
fn cleanup_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let host = Host {
            case: case.clone(),
            all: all.clone(),
            calls: RefCell::new(vec![]),
            answers: RefCell::new(case["answers"].as_array().cloned().unwrap_or_default()),
            choices: RefCell::new(case["choices"].as_array().map(|c| c.iter().map(|x| x.as_i64().unwrap()).collect()).unwrap_or(vec![-100, -300])),
        };
        let o = &case["options"];
        let opts = CleanupOptions {
            has_client: o["has_client"] == true,
            sources: o["sources"].as_array().map(|s| s.iter().map(|x| host.chan(x.as_i64().unwrap())).collect()),
            trash: o["trash"].as_i64().map(|t| host.chan(t)),
            auto_confirm: o["auto_confirm"] == true,
            disconnect_client: o["disconnect"] != false,
        };
        let errors: Vec<String> = case["startup_errors"].as_array().map(|e| e.iter().map(|x| x.as_str().unwrap().to_string()).collect()).unwrap_or_default();
        let got = match channel_cleanup_job_main(&host, &errors, &opts) {
            Ok(()) => json!({"ok": true}),
            Err((class, text)) => json!({"error": [class, text]}),
        };
        let calls = host.calls.borrow();
        let expected = case["calls"].as_array().unwrap();
        for (i, (g, e)) in calls.iter().zip(expected).enumerate() {
            assert_eq!(g, e, "{label}: call {i}");
        }
        assert_eq!(calls.len(), expected.len(), "{label}: number of calls");
        assert_eq!(got, case["result"], "{label}");
    }
}
