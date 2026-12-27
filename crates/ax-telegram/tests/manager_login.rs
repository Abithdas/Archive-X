//! Replays `manager_login_cases.json` (recorded from Python with scripted Telegram clients by
//! `tools/parity/gen_manager_login_vectors.py`): the result and every step in order (the clients made, each client call, what was
//! printed, each sleep and each question).

mod winpath;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use winpath::*;

use ax_telegram::manager_login::{connect_with_retry, login_and_get_client, probe_session, resolve_saved_entity, DialogEntity, LoginClient, LoginHost, PeerKind};
use ax_telegram::mover_scan::PyFault;
use serde_json::{json, Map, Value};

static DIRS: AtomicUsize = AtomicUsize::new(0);

fn fault(spec: &Value) -> PyFault {
    PyFault { class: spec[0].as_str().unwrap().into(), text: spec[1].as_str().unwrap().into(), seconds: 0 }
}

struct World {
    root: String,
    events: RefCell<Vec<Value>>,
    scripts: RefCell<Vec<Map<String, Value>>>,
    makes: RefCell<VecDeque<Value>>,
    answers: RefCell<VecDeque<String>>,
    made: RefCell<usize>,
    session: PathBuf,
    legacy: PathBuf,
    provider: bool,
}

impl World {
    fn push(&self, v: Value) {
        self.events.borrow_mut().push(v);
    }
    fn rel(&self, s: &str) -> String {
        posix(s, &[(&self.root, "<root>")])
    }
}

#[derive(Clone)]
struct Client {
    world: Rc<World>,
    index: usize,
    provided: bool,
}

impl Client {
    fn answer(&self, name: &str, args: &[&str], default: Value) -> Result<Value, PyFault> {
        let mut event = vec![json!(self.index), json!(name)];
        event.extend(args.iter().map(|a| json!(a)));
        self.world.push(Value::Array(event));
        let mut scripts = self.world.scripts.borrow_mut();
        let outs = scripts.get_mut(self.index).and_then(|s| s.get_mut(name)).and_then(|v| v.as_array_mut());
        match outs {
            Some(list) if !list.is_empty() => {
                let out = list.remove(0);
                match out.get("raise") {
                    Some(spec) => Err(fault(spec)),
                    None => Ok(out),
                }
            }
            _ => Ok(default),
        }
    }
}

impl LoginClient for Client {
    fn is_connected(&self) -> Result<bool, PyFault> {
        Ok(self.answer("is_connected", &[], json!(false))?.as_bool().unwrap())
    }
    fn connect(&self) -> Result<(), PyFault> {
        self.answer("connect", &[], Value::Null).map(|_| ())
    }
    fn is_user_authorized(&self) -> Result<bool, PyFault> {
        Ok(self.answer("is_user_authorized", &[], json!(true))?.as_bool().unwrap())
    }
    fn disconnect(&self) -> Result<(), PyFault> {
        self.answer("disconnect", &[], Value::Null).map(|_| ())
    }
    fn send_code_request(&self, phone: &str) -> Result<(), PyFault> {
        self.answer("send_code_request", &[phone], Value::Null).map(|_| ())
    }
    fn sign_in_code(&self, phone: &str, code: &str) -> Result<(), PyFault> {
        self.answer("sign_in", &[phone, code], Value::Null).map(|_| ())
    }
    fn sign_in_password(&self, password: &str) -> Result<(), PyFault> {
        self.answer("sign_in", &[password], Value::Null).map(|_| ())
    }
}

struct Host(Rc<World>);

impl LoginHost for Host {
    type Client = Client;
    fn print(&self, line: &str) {
        self.0.push(json!(["print", self.0.rel(line)]));
    }
    fn sleep(&self, seconds: i64) {
        self.0.push(json!(["sleep", seconds]));
    }
    fn input(&self, prompt: &str) -> Result<String, PyFault> {
        self.0.push(json!(["input", prompt]));
        self.0
            .answers
            .borrow_mut()
            .pop_front()
            .ok_or_else(|| PyFault { class: "EOFError".into(), text: "EOF when reading a line".into(), seconds: 0 })
    }
    fn make_client(&self, session: &Path, api_id: i64, api_hash: &Value, tolerant: bool) -> Result<Client, PyFault> {
        self.0.push(json!(["make", self.0.rel(&session.to_string_lossy()), api_id, api_hash, tolerant]));
        if let Some(out) = self.0.makes.borrow_mut().pop_front() {
            if !out.is_null() {
                return Err(fault(&out));
            }
        }
        let mut made = self.0.made.borrow_mut();
        let index = *made;
        *made += 1;
        Ok(Client { world: self.0.clone(), index, provided: false })
    }
    fn configure_client(&self, client: &Client) -> Result<(), PyFault> {
        self.0.push(json!(["configure", client.index]));
        Ok(())
    }
    fn session_exists(&self, path: &Path) -> bool {
        path.exists() || PathBuf::from(format!("{}.session", path.display())).exists()
    }
    fn session_files(&self) -> (PathBuf, PathBuf) {
        (self.0.session.clone(), self.0.legacy.clone())
    }
    fn provided_login(&self, _config: &Map<String, Value>) -> Option<Result<Client, PyFault>> {
        self.0.provider.then(|| {
            self.0.push(json!(["provider"]));
            Ok(Client { world: self.0.clone(), index: 0, provided: true })
        })
    }
}

fn err(e: PyFault) -> Value {
    json!({"error": [e.class, e.text]})
}

#[test]
fn every_login_case_matches_python() {
    let all: Value = serde_json::from_str(include_str!("manager_login_cases.json")).unwrap();
    for case in all["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let dir = std::env::temp_dir().join(format!("ax-login-{}-{}", std::process::id(), DIRS.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = unverbatim(dir.canonicalize().unwrap());
        for f in case["files"].as_array().into_iter().flatten() {
            std::fs::write(dir.join(f.as_str().unwrap()), "").unwrap();
        }
        let list = |key: &str| case[key].as_array().cloned().unwrap_or_default();
        let world = Rc::new(World {
            root: dir.to_string_lossy().to_string(),
            events: RefCell::new(vec![]),
            scripts: RefCell::new(list("clients").into_iter().map(|c| c.as_object().unwrap().clone()).collect()),
            makes: RefCell::new(list("makes").into()),
            answers: RefCell::new(list("answers").into_iter().map(|a| a.as_str().unwrap().to_string()).collect()),
            made: RefCell::new(0),
            session: dir.join("tg_session"),
            legacy: dir.join("telegram_uploader"),
            provider: case["provider"] == true,
        });
        let host = Host(world.clone());
        let result = match case["op"].as_str().unwrap() {
            "connect" => {
                let client = Client { world: world.clone(), index: 0, provided: false };
                *world.made.borrow_mut() = 1;
                let r = connect_with_retry(&host, &client, case["label"].as_str().unwrap(), case["attempts"].as_i64().unwrap(), case["require"] == true);
                r.map(|_| json!({"ok": true})).unwrap_or_else(err)
            }
            "probe" => json!({"ok": probe_session(&host, &dir.join("tg_session"), &case["api_id"], &json!("abc"))}),
            _ => match login_and_get_client(&host, case["config"].as_object().unwrap()) {
                Ok(c) if c.provided => json!({"ok": "provided"}),
                Ok(c) => json!({"ok": c.index}),
                Err(e) => err(e),
            },
        };
        assert_eq!(result, case["result"], "{name}");
        assert_eq!(json!(*world.events.borrow()), case["events"], "{name}: events");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

fn entity(v: &Value) -> Option<DialogEntity> {
    let kind = match v.get(0)?.as_str()? {
        "channel" => PeerKind::Channel,
        "chat" => PeerKind::Chat,
        _ => PeerKind::User,
    };
    Some(DialogEntity { id: v[1].as_i64().unwrap(), kind, title: String::new() })
}

fn plain(e: &DialogEntity) -> Value {
    let kind = match e.kind {
        PeerKind::Channel => "channel",
        PeerKind::Chat => "chat",
        PeerKind::User => "user",
    };
    json!([kind, e.id])
}

#[test]
fn saved_entities_resolve_as_python() {
    let all: Value = serde_json::from_str(include_str!("manager_login_cases.json")).unwrap();
    for case in all["resolve"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let calls = RefCell::new(vec![]);
        let r = resolve_saved_entity(
            case["id"].as_i64().unwrap(),
            |id| {
                calls.borrow_mut().push(json!(["get_entity", id]));
                entity(&case["direct"]).ok_or_else(|| PyFault { class: "ValueError".into(), text: String::new(), seconds: 0 })
            },
            || {
                calls.borrow_mut().push(json!(["get_dialogs"]));
                if case["dialogs"] == "raise" {
                    return Err(PyFault { class: "ConnectionError".into(), text: "Connection to Telegram failed".into(), seconds: 0 });
                }
                Ok(case["dialogs"].as_array().unwrap().iter().map(entity).collect())
            },
        );
        let result = r.map(|e| json!({"ok": plain(&e)})).unwrap_or_else(err);
        assert_eq!(result, case["result"], "{name}");
        assert_eq!(json!(*calls.borrow()), case["calls"], "{name}: calls");
    }
}
