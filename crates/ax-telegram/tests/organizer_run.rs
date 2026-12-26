//! Replays `organizer_run_cases.json` (recorded from Python by `tools/parity/gen_organizer_run_vectors.py`): the organizer's entry point
//! over the same fake Telegram world (stores for the repair and trash channels, faults by message id), call by call, with every line
//! printed and every state saved; and the pair check alone.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use ax_telegram::duplicate_finder::Chan;
use ax_telegram::organizer::{scan_full_channel, Audit, AuditHost, OrgFile, OrgMsg};
use ax_telegram::organizer_run::{organizer_main, verify_repair_pair, OrganizerHost, OrganizerOptions};
use ax_telegram::thumbnail_capture::PyError;
use ax_telegram::thumbnail_entry::thumbnail_name_for_video;
use serde_json::{json, Value};

const CASES: &str = include_str!("organizer_run_cases.json");
const SOURCE: i64 = -100;
const REPAIR: i64 = -200;
const TRASH: i64 = -300;

fn chan(id: i64, title: &str) -> Chan {
    Chan { id, title: Some(title.into()), username: None }
}

fn msg(v: Option<&Value>) -> Option<OrgMsg> {
    let v = v.filter(|v| !v.is_null())?;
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

struct World {
    case: Value,
    events: RefCell<Vec<Value>>,
    lines: RefCell<Vec<String>>,
    saves: RefCell<Vec<Value>>,
    stores: RefCell<BTreeMap<i64, BTreeMap<i64, Value>>>,
    next_id: RefCell<BTreeMap<i64, i64>>,
    answers: RefCell<Vec<String>>,
    catalog: Cell<bool>,
    tick: Cell<u32>,
}

impl World {
    fn new(case: &Value) -> Self {
        let mut stores: BTreeMap<i64, BTreeMap<i64, Value>> = BTreeMap::from([(REPAIR, BTreeMap::new()), (TRASH, BTreeMap::new())]);
        if let Some(given) = case["stores"].as_object() {
            for (cid, msgs) in given {
                for m in msgs.as_array().unwrap() {
                    stores.get_mut(&cid.parse::<i64>().unwrap()).unwrap().insert(m["id"].as_i64().unwrap(), m.clone());
                }
            }
        }
        let next_id = [(REPAIR, 1000), (TRASH, 5000)].into_iter().map(|(cid, start)| (cid, stores[&cid].keys().map(|i| i + 1).fold(start, i64::max))).collect();
        World {
            case: case.clone(),
            events: RefCell::new(vec![]),
            lines: RefCell::new(vec![]),
            saves: RefCell::new(vec![]),
            stores: RefCell::new(stores),
            next_id: RefCell::new(next_id),
            answers: RefCell::new(case["answers"].as_array().map(|a| a.iter().map(|x| x.as_str().unwrap().to_string()).collect()).unwrap_or_default()),
            catalog: Cell::new(false),
            tick: Cell::new(0),
        }
    }

    fn event(&self, v: Value) {
        self.events.borrow_mut().push(v);
    }

    fn fault(&self, name: &str, key: &Value) -> bool {
        self.case["faults"][name].as_array().is_some_and(|keys| keys.contains(key))
    }

    fn raise_for(&self, name: &str, key: Value, class: &str) -> Result<(), PyError> {
        if self.fault(name, &key) {
            let shown = key.as_str().map(str::to_string).unwrap_or_else(|| key.to_string());
            return Err((class.into(), format!("{name} {shown}")));
        }
        Ok(())
    }

    fn add(&self, cid: i64, mut spec: Value) -> i64 {
        let mut next = self.next_id.borrow_mut();
        let slot = next.get_mut(&cid).unwrap();
        if self.fault("gap", &json!(cid)) {
            *slot += 1;
        }
        let id = *slot;
        *slot += 1;
        spec["id"] = json!(id);
        self.stores.borrow_mut().get_mut(&cid).unwrap().insert(id, spec);
        id
    }

    fn spec_of(m: &OrgMsg, source: &Value) -> Value {
        source.as_array().unwrap().iter().find(|s| s["id"] == m.id).unwrap().clone()
    }
}

impl AuditHost for World {
    fn print(&self, line: &str, _end: &str) {
        self.lines.borrow_mut().push(line.into());
    }
    fn monotonic(&self) -> f64 {
        let t = self.tick.get();
        self.tick.set(t + 1);
        f64::from(t) * 0.5
    }
}

impl OrganizerHost for World {
    fn print(&self, line: &str) {
        self.lines.borrow_mut().push(line.into());
    }
    fn load_state(&self) -> Option<Value> {
        let s = &self.case["state"];
        (!s.is_null()).then(|| s.clone())
    }
    fn save_state(&self, state: &Value) {
        self.saves.borrow_mut().push(state.clone());
    }
    fn state_file(&self) -> String {
        "<state file>".into()
    }
    fn login(&self) -> Result<(), PyError> {
        self.event(json!(["login"]));
        self.raise_for("login", json!(0), "RuntimeError")
    }
    fn get_me(&self) -> Result<(Option<String>, Option<String>), PyError> {
        self.event(json!(["get_me"]));
        let me = &self.case["me"];
        Ok((me["first_name"].as_str().map(str::to_string), me["username"].as_str().map(str::to_string)))
    }
    fn load_catalog(&self) -> Result<(), PyError> {
        self.event(json!(["load_catalog"]));
        self.catalog.set(true);
        Ok(())
    }
    fn choose_channel(&self, label: &str, blocked: &BTreeSet<i64>, source_id: Option<i64>, show_catalog: bool) -> Result<Chan, PyError> {
        self.event(json!(["choose", label, blocked.iter().collect::<Vec<_>>(), source_id, show_catalog, self.catalog.get()]));
        if self.fault("interrupt_choose", &json!(label)) {
            return Err(("KeyboardInterrupt".into(), String::new()));
        }
        Ok(match label {
            "SOURCE" => chan(SOURCE, "Source"),
            "REPAIR DESTINATION" => chan(REPAIR, "Repair"),
            _ => chan(TRASH, "Trash"),
        })
    }
    fn scan(&self, source: &Chan) -> Result<Audit, PyError> {
        self.event(json!(["iter_messages", source.id]));
        let messages: Vec<Option<OrgMsg>> = self.case["source"].as_array().unwrap().iter().map(|m| msg(Some(m))).collect();
        Ok(scan_full_channel(self, messages))
    }
    fn input(&self, prompt: &str) -> Result<String, PyError> {
        self.event(json!(["input", prompt]));
        let mut answers = self.answers.borrow_mut();
        if answers.is_empty() {
            return Err(("EOFError".into(), "EOF when reading a line".into()));
        }
        Ok(answers.remove(0))
    }
    fn now(&self) -> String {
        "2026-12-26T12:00:00".into()
    }
    fn forward_without_tag(&self, destination: &Chan, _source: &Chan, video: &OrgMsg) -> Result<i64, PyError> {
        self.event(json!(["forward", destination.id, video.id]));
        self.raise_for("forward", json!(video.id), "RuntimeError")?;
        let mut spec = World::spec_of(video, &self.case["source"]);
        if self.fault("rename", &json!(video.id)) {
            spec["file"]["name"] = json!("renamed.mp4");
        }
        if self.fault("not_video", &json!(video.id)) {
            spec = json!({"document": [], "file": {"name": "not-a-video.zip", "mime": "application/zip"}});
        }
        Ok(self.add(destination.id, spec))
    }
    fn generate_thumbnail(&self, _source: &Chan, video: &OrgMsg, tempdir: &Path) -> Result<(), PyError> {
        self.event(json!(["generate", video.id]));
        self.raise_for("generate", json!(video.id), "RuntimeError")?;
        if self.fault("interrupt_generate", &json!(video.id)) {
            return Err(("KeyboardInterrupt".into(), String::new()));
        }
        if self.fault("no_thumb", &json!(video.id)) {
            return Ok(());
        }
        let body: &[u8] = if self.fault("empty_thumb", &json!(video.id)) { b"" } else { b"JPEG" };
        std::fs::write(tempdir.join(thumbnail_name_for_video(&video.safe_video_name())), body).unwrap();
        Ok(())
    }
    fn upload_thumbnail_document(&self, destination: &Chan, path: &Path) -> Result<i64, PyError> {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        self.event(json!(["upload", destination.id, name, String::from_utf8(std::fs::read(path).unwrap()).unwrap()]));
        self.raise_for("upload", json!(name), "RuntimeError")?;
        let shown = if self.fault("thumb_rename", &json!(name)) { "wrong.jpg".to_string() } else { name.clone() };
        let spec = if self.fault("thumb_photo", &json!(name)) {
            json!({"photo": true})
        } else {
            json!({"document": ["DocumentAttributeFilename"], "file": {"name": shown, "mime": "image/jpeg"}})
        };
        Ok(self.add(destination.id, spec))
    }
    fn get_message(&self, chan: &Chan, id: i64) -> Result<Option<OrgMsg>, PyError> {
        self.event(json!(["get_message", chan.id, id]));
        self.raise_for("fetch", json!(id), "ConnectionError")?;
        Ok(msg(self.stores.borrow().get(&chan.id).and_then(|s| s.get(&id))))
    }
    fn delete_after_verify(&self, source: &Chan, ids: &[i64]) -> Result<(), PyError> {
        self.event(json!(["delete", source.id, ids]));
        self.raise_for("delete", json!(ids[0]), "RuntimeError")
    }
    fn copy_existing_thumbnail(&self, trash: &Chan, _source: &Chan, image: &OrgMsg, name: &str, _tempdir: &Path) -> Result<i64, PyError> {
        self.event(json!(["copy_existing", trash.id, image.id, name]));
        self.raise_for("copy", json!(image.id), "RuntimeError")?;
        if self.fault("trash_missing", &json!(image.id)) {
            return Ok(9999);
        }
        let mut spec = if self.fault("trash_photo", &json!(image.id)) {
            json!({"photo": true})
        } else {
            json!({"document": ["DocumentAttributeFilename"], "file": {"name": name, "mime": "image/jpeg"}})
        };
        if self.fault("trash_photo_doc", &json!(image.id)) {
            spec = json!({"photo": true, "document": []});
        }
        let id = self.add(trash.id, spec);
        if self.fault("trash_zero_id", &json!(image.id)) {
            self.stores.borrow_mut().get_mut(&trash.id).unwrap().get_mut(&id).unwrap()["id"] = json!(0);
        }
        Ok(id)
    }
    fn disconnect(&self) {
        self.event(json!(["disconnect"]));
    }
}

#[test]
fn runs_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let runs = all["runs"].as_array().unwrap();
    assert!(runs.len() >= 20);
    for case in runs {
        let label = case["label"].as_str().unwrap();
        let o = &case["options"];
        let opts = OrganizerOptions {
            has_client: o["has_client"] == true,
            source: (o["source"] == true).then(|| chan(SOURCE, "Source")),
            repair: (o["repair"] == true).then(|| chan(REPAIR, "Repair")),
            trash: (o["trash"] == true).then(|| chan(TRASH, "Trash")),
            auto_confirm: o["auto_confirm"] == true,
            disconnect_client: o["disconnect_client"].as_bool().unwrap_or(true),
        };
        let world = World::new(case);
        organizer_main(&world, &opts);
        assert_eq!(json!(*world.lines.borrow()), case["lines"], "{label}: lines");
        assert_eq!(Value::Array(world.events.borrow().clone()), case["events"], "{label}: events");
        assert_eq!(Value::Array(world.saves.borrow().clone()), case["saves"], "{label}: saves");
        let stores: BTreeMap<String, Vec<Value>> = world.stores.borrow().iter().map(|(k, v)| (k.to_string(), v.values().cloned().collect())).collect();
        assert_eq!(json!(stores), case["stores_after"], "{label}: stores");
    }
}

struct Store(BTreeMap<i64, Value>);

impl OrganizerHost for Store {
    fn print(&self, _line: &str) {}
    fn load_state(&self) -> Option<Value> {
        None
    }
    fn save_state(&self, _state: &Value) {}
    fn state_file(&self) -> String {
        String::new()
    }
    fn login(&self) -> Result<(), PyError> {
        Ok(())
    }
    fn get_me(&self) -> Result<(Option<String>, Option<String>), PyError> {
        Ok((None, None))
    }
    fn load_catalog(&self) -> Result<(), PyError> {
        Ok(())
    }
    fn choose_channel(&self, _: &str, _: &BTreeSet<i64>, _: Option<i64>, _: bool) -> Result<Chan, PyError> {
        unreachable!()
    }
    fn scan(&self, _: &Chan) -> Result<Audit, PyError> {
        unreachable!()
    }
    fn input(&self, _: &str) -> Result<String, PyError> {
        unreachable!()
    }
    fn now(&self) -> String {
        String::new()
    }
    fn forward_without_tag(&self, _: &Chan, _: &Chan, _: &OrgMsg) -> Result<i64, PyError> {
        unreachable!()
    }
    fn generate_thumbnail(&self, _: &Chan, _: &OrgMsg, _: &Path) -> Result<(), PyError> {
        unreachable!()
    }
    fn upload_thumbnail_document(&self, _: &Chan, _: &Path) -> Result<i64, PyError> {
        unreachable!()
    }
    fn get_message(&self, _: &Chan, id: i64) -> Result<Option<OrgMsg>, PyError> {
        Ok(msg(self.0.get(&id)))
    }
    fn delete_after_verify(&self, _: &Chan, _: &[i64]) -> Result<(), PyError> {
        unreachable!()
    }
    fn copy_existing_thumbnail(&self, _: &Chan, _: &Chan, _: &OrgMsg, _: &str, _: &Path) -> Result<i64, PyError> {
        unreachable!()
    }
    fn disconnect(&self) {}
}

#[test]
fn pair_checks_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["verify"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let store = Store(
            case["store"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| {
                    let key = m.get("key").unwrap_or(&m["id"]).as_i64().unwrap();
                    let mut m = m.clone();
                    m.as_object_mut().unwrap().remove("key");
                    (key, m)
                })
                .collect(),
        );
        let got = verify_repair_pair(&store, &chan(REPAIR, "Repair"), &case["ids"][0], &case["ids"][1], case["expected"].as_str().unwrap());
        assert_eq!(json!([got.0, got.1]), json!([case["ok"], case["reason"]]), "{label}");
    }
}
