//! The media manager's connection and login (`media_manager/telegram_media_manager.py`: `probe_session`, `connect_with_retry`,
//! `login_and_get_client`, `resolve_saved_entity`).
//!
//! The client is the caller's (the real Telegram client, or a scripted one in the tests): [`LoginClient`] is what these functions
//! ask of it, and [`LoginHost`] makes one, prints, sleeps and reads answers. Errors are Python's ([`PyFault`]), as the client raised
//! them.

use std::path::{Path, PathBuf};

use ax_config::pyfmt::{py_int_str, py_truthy, py_type_name};
use serde_json::{Map, Value};

use crate::manager_console::candidate_session_paths;
use crate::manager_progress::ask_nonempty;
use crate::marked;
use crate::mover_scan::PyFault;

/// The Telegram error raised when an account has a 2-step password.
pub const PASSWORD_NEEDED: &str = "SessionPasswordNeededError";

fn fault(class: &str, text: impl Into<String>) -> PyFault {
    PyFault { class: class.into(), text: text.into(), seconds: 0 }
}

/// What these functions ask of a Telegram client.
pub trait LoginClient {
    fn is_connected(&self) -> Result<bool, PyFault>;
    fn connect(&self) -> Result<(), PyFault>;
    fn is_user_authorized(&self) -> Result<bool, PyFault>;
    fn disconnect(&self) -> Result<(), PyFault>;
    fn send_code_request(&self, phone: &str) -> Result<(), PyFault>;
    /// `sign_in(phone=..., code=...)`
    fn sign_in_code(&self, phone: &str, code: &str) -> Result<(), PyFault>;
    /// `sign_in(password=...)`
    fn sign_in_password(&self, password: &str) -> Result<(), PyFault>;
}

/// The manager around the login.
pub trait LoginHost {
    type Client: LoginClient;
    fn print(&self, line: &str);
    fn sleep(&self, seconds: i64);
    fn input(&self, prompt: &str) -> Result<String, PyFault>;
    /// `make_telegram_client(str(path), api_id, api_hash, ...)`; `tolerant` is the login's profile (30 s timeout, 10 connection
    /// retries 5 s apart, reconnecting by itself), else the probe's.
    fn make_client(&self, session: &Path, api_id: i64, api_hash: &Value, tolerant: bool) -> Result<Self::Client, PyFault>;
    /// `configure_telethon_client(client)`
    fn configure_client(&self, client: &Self::Client) -> Result<(), PyFault>;
    /// The session file is there (`p` or `p.session`).
    fn session_exists(&self, path: &Path) -> bool;
    /// `SESSION_FILE`, `LEGACY_SESSION_FILE`
    fn session_files(&self) -> (PathBuf, PathBuf);
    /// `LOGIN_PROVIDER(config)`, when the app gives one.
    fn provided_login(&self, _config: &Map<String, Value>) -> Option<Result<Self::Client, PyFault>> {
        None
    }
}

/// `int(value)` of a JSON value.
pub fn py_int(value: &Value) -> Result<i64, PyFault> {
    match value {
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::Number(n) => Ok(n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0).trunc() as i64)),
        Value::String(s) => py_int_str(s).map_err(|e| fault("ValueError", e.message)),
        other => Err(fault("TypeError", format!("int() argument must be a string, a bytes-like object or a real number, not '{}'", py_type_name(other)))),
    }
}

/// `probe_session(path, api_id, api_hash)`: the session there is logged in. Any failure is false.
pub fn probe_session<H: LoginHost>(host: &H, path: &Path, api_id: &Value, api_hash: &Value) -> bool {
    let mut client = None;
    let attempt = (|| {
        let id = py_int(api_id)?;
        let made = client.insert(host.make_client(path, id, api_hash, false)?);
        made.connect()?;
        let ok = made.is_user_authorized()?;
        made.disconnect()?;
        Ok::<bool, PyFault>(ok)
    })();
    match attempt {
        Ok(ok) => ok,
        Err(_) => {
            if let Some(c) = &client {
                let _ = c.disconnect();
            }
            false
        }
    }
}

/// `connect_with_retry(client, label, attempts, require_authorized)`: connects, backing off 3 s × try (at most 30 s) after a
/// failure; a connected client is left as it is.
pub fn connect_with_retry<H: LoginHost>(host: &H, client: &H::Client, label: &str, attempts: i64, require_authorized: bool) -> Result<(), PyFault> {
    let mut last_error: Option<PyFault> = None;
    for attempt in 1..=attempts {
        if client.is_connected().unwrap_or(false) {
            return Ok(());
        }
        host.print(&format!("\n[TELEGRAM] {label}: connecting (attempt {attempt}/{attempts})..."));
        let tried = (|| {
            client.connect()?;
            if !require_authorized {
                host.print("[TELEGRAM] Connection established.");
                return Ok(());
            }
            if client.is_user_authorized()? {
                host.print("[TELEGRAM] Connection restored.");
                return Ok(());
            }
            Err(fault("RuntimeError", "Telegram session is no longer authorized"))
        })();
        match tried {
            Ok(()) => return Ok(()),
            Err(e) => {
                host.print(&format!("[TELEGRAM] Connection attempt {attempt}/{attempts} failed: {}: {}", e.class, e.text));
                let _ = client.disconnect();
                last_error = Some(e);
                if attempt < attempts {
                    let delay = (3 * attempt).min(30);
                    host.print(&format!("[TELEGRAM] Waiting {delay}s before retry..."));
                    host.sleep(delay);
                }
            }
        }
    }
    let last = last_error.map(|e| e.text).unwrap_or_else(|| "None".into());
    Err(fault("RuntimeError", format!("Could not restore Telegram connection after {attempts} attempts: {last}")))
}

/// `login_and_get_client(config)`: the app's login when it gives one; else the first logged-in session file (or the main one), a
/// client with the tolerant profile, connected, and a login by phone and code (and 2-step password) when it is not logged in.
///
/// Kept from Python: when the settings have no API id or hash, it looks for them on the settings themselves
/// (`config.MEDIA_MANAGER_CONFIG_PATH`), which a dict does not have, so it fails there and the first-time setup is never reached.
pub fn login_and_get_client<H: LoginHost>(host: &H, config: &Map<String, Value>) -> Result<H::Client, PyFault> {
    if let Some(provided) = host.provided_login(config) {
        return provided;
    }
    let api_id = config.get("api_id").cloned().unwrap_or(Value::Null);
    let api_hash = config.get("api_hash").cloned().unwrap_or(Value::Null);
    if !py_truthy(&api_id) || !py_truthy(&api_hash) {
        return Err(fault("AttributeError", "'dict' object has no attribute 'MEDIA_MANAGER_CONFIG_PATH'"));
    }
    host.print("\nChecking existing Telegram sessions...");
    let (session_file, legacy) = host.session_files();
    let mut selected = None;
    for p in candidate_session_paths(&[session_file.clone(), legacy]) {
        if host.session_exists(&p) && probe_session(host, &p, &api_id, &api_hash) {
            host.print(&format!("Using authorized session: {}", p.display()));
            selected = Some(p);
            break;
        }
    }
    let selected = selected.unwrap_or(session_file);
    let client = host.make_client(&selected, py_int(&api_id)?, &api_hash, true)?;
    host.configure_client(&client)?;
    connect_with_retry(host, &client, "initial Telegram connection", 8, false)?;
    if !client.is_user_authorized()? {
        let phone = ask_nonempty(|p| host.input(p), "Telegram phone number (international format): ")?;
        client.send_code_request(&phone)?;
        let code = ask_nonempty(|p| host.input(p), "Telegram login code: ")?;
        match client.sign_in_code(&phone, &code) {
            Err(e) if e.class == PASSWORD_NEEDED => {
                let password = ask_nonempty(|p| host.input(p), "Telegram 2-step verification password: ")?;
                client.sign_in_password(&password)?;
            }
            other => other?,
        }
    }
    Ok(client)
}

/// The kind of a peer, for its marked id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerKind {
    User,
    Chat,
    Channel,
}

/// An entity of a dialog.
#[derive(Clone, Debug, PartialEq)]
pub struct DialogEntity {
    pub id: i64,
    pub kind: PeerKind,
    pub title: String,
}

impl DialogEntity {
    /// `canonical_peer_id(entity)`: Telethon's marked id.
    pub fn marked_id(&self) -> i64 {
        match self.kind {
            PeerKind::User => self.id,
            PeerKind::Chat => -self.id,
            PeerKind::Channel => marked(self.id),
        }
    }
}

/// `resolve_saved_entity(client, id)`: Telegram's entity for a saved id, else the dialog whose entity has that id (bare or marked).
pub fn resolve_saved_entity(
    entity_id: i64,
    get_entity: impl FnOnce(i64) -> Result<DialogEntity, PyFault>,
    get_dialogs: impl FnOnce() -> Result<Vec<Option<DialogEntity>>, PyFault>,
) -> Result<DialogEntity, PyFault> {
    match get_entity(entity_id) {
        Ok(entity) => Ok(entity),
        Err(_) => {
            for entity in get_dialogs()?.into_iter().flatten() {
                if entity.id == entity_id || entity.marked_id() == entity_id {
                    return Ok(entity);
                }
            }
            Err(fault(
                "RuntimeError",
                format!(
                    "Saved Telegram entity {entity_id} is not available in the current account dialogs; reselect the source/destination \
                     channel instead of retrying the stale entity ID."
                ),
            ))
        }
    }
}
