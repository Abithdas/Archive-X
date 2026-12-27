//! Sign-in and sign-out, answered by the front door: `POST /login` and `POST /logout` (routes_system.py) and `POST /api/auth/open`
//! (routes_settings.py), with the same answers, the same cookies, and a failed-attempt limiter of its own (`LoginRateLimiter`: 8 failures
//! per client address in 5 minutes).
//!
//! Python answers instead whenever its own reading of the request could differ: a body that is not a JSON object, a field that is not
//! text (Python would turn `null` into the text `None`), a user name with non-ASCII characters (`hmac.compare_digest` refuses them),
//! a stored setting Python would rewrite before reading, or a stored password hash in an unusual spelling. The two audit lines
//! (`Failed web login attempt from ...`, `Web login succeeded from ...`) are written by Python's own log, through `/internal/log`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use hyper::header::{HeaderValue, SET_COOKIE};
use hyper::{HeaderMap, Response, StatusCode};
use serde_json::Value;

use crate::auth::json_error;
use crate::native::Native;
use crate::native_desktop::{cookie, SESSION_TTL_SECONDS};
use crate::optimize::json_response;
use crate::proxy::Body;

/// config.LOGIN_MAX_ATTEMPTS and config.LOGIN_WINDOW_SECONDS.
const MAX_ATTEMPTS: usize = 8;
const WINDOW: f64 = 300.0;
/// More PBKDF2 rounds than this in a stored hash is left to Python (`hash_password` writes 260,000).
const MAX_ROUNDS: u32 = 5_000_000;
const SETUP_COMPLETE_FLAG: &str = "web_login_setup_complete_v28_9";

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// `LoginRateLimiter`, keyed by client address.
#[derive(Default)]
pub struct Limiter {
    attempts: Mutex<HashMap<String, Vec<f64>>>,
}

impl Limiter {
    /// `check`: the seconds to wait when this address has used up its attempts.
    pub fn blocked(&self, key: &str, now: f64) -> Option<i64> {
        let mut all = self.attempts.lock().unwrap();
        let recent: Vec<f64> = all.get(key).map(|v| v.iter().copied().filter(|t| now - t < WINDOW).collect()).unwrap_or_default();
        let first = recent.first().copied();
        let full = recent.len() >= MAX_ATTEMPTS;
        // an address with nothing in the window is forgotten, so the map holds only recent failures
        if recent.is_empty() {
            all.remove(key);
        } else {
            all.insert(key.to_string(), recent);
        }
        // Python's int() of a float rounds toward zero
        full.then(|| ((WINDOW - (now - first.unwrap_or(now))) as i64).max(1))
    }
    pub fn record(&self, key: &str, now: f64) {
        self.attempts.lock().unwrap().entry(key.to_string()).or_default().push(now);
    }
    pub fn clear(&self, key: &str) {
        self.attempts.lock().unwrap().remove(key);
    }
}

/// PBKDF2-HMAC-SHA256 with one 32-byte block, as `hashlib.pbkdf2_hmac("sha256", ...)` gives it.
pub fn pbkdf2_sha256(password: &[u8], salt: &[u8], rounds: u32) -> [u8; 32] {
    let mut out = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<sha2::Sha256>(password, salt, rounds, &mut out);
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// How a stored hash is checked: `Ok(Some(...))` the work to do, `Ok(None)` Python's `verify_password` says no without hashing,
/// `Err(())` a spelling to leave to Python.
#[allow(clippy::type_complexity)]
pub fn parse_hash(stored: &str) -> Result<Option<(u32, Vec<u8>, String)>, ()> {
    let parts: Vec<&str> = stored.splitn(4, '$').collect();
    let [scheme, rounds, salt, digest] = parts[..] else { return Ok(None) };
    if scheme != "pbkdf2_sha256" {
        return Ok(None);
    }
    if rounds.is_empty() || !rounds.bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    let rounds: u32 = rounds.parse().map_err(|_| ())?;
    if rounds == 0 {
        return Ok(None); // hashlib raises, verify_password answers False
    }
    if rounds > MAX_ROUNDS {
        return Err(());
    }
    let salt = unhex(salt).ok_or(())?;
    if !digest.is_ascii() {
        return Ok(None); // compare_digest raises, verify_password answers False
    }
    Ok(Some((rounds, salt, digest.to_string())))
}

/// `str.strip()` for ASCII text (Python counts 0x1c-0x1f as white space, Rust's `trim` does not).
fn py_strip(s: &str) -> &str {
    s.trim_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r' | '\x1c'..='\x1f'))
}

/// `is_setup_required`: `str(db.setting(SETUP_COMPLETE_FLAG) or "").strip() == ""`, or `None` for a value to leave to Python.
pub fn setup_required(flag: &Value) -> Option<bool> {
    match flag {
        Value::Null | Value::Bool(false) => Some(true),
        Value::String(s) if s.is_ascii() => Some(py_strip(s).is_empty()),
        _ => None,
    }
}

/// `_login_required`: `str(db.setting("app_login_required", "1") or "1") != "0"`.
pub fn login_required(value: &Value) -> bool {
    value.as_str() != Some("0")
}

fn ok_with_cookie(request: &HeaderMap, cookie: String) -> Response<Body> {
    let mut r = json_response(request, br#"{"ok":true}"#.to_vec());
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        r.headers_mut().append(SET_COOKIE, v);
    }
    r
}

/// The text field `name` of a login body (`str(data.get(name, ""))`), or `None` when it is not text.
fn text_field(body: &serde_json::Map<String, Value>, name: &str) -> Option<String> {
    match body.get(name) {
        None => Some(String::new()),
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => None,
    }
}

impl Native {
    /// The settings these routes read, each `None` when Python's read would write first.
    async fn login_settings(&self, keys: Vec<(&'static str, Value)>) -> Option<Vec<Value>> {
        let stores = self.settings_stores().await?;
        let read = self
            .db
            .read(move |c| {
                Ok(keys
                    .iter()
                    .map(|(k, d)| ax_db::settings::get_read_only(c, &stores, k, d.clone()).map_err(|e| tracing::warn!("setting {k}: {e}")).ok().flatten())
                    .collect::<Option<Vec<Value>>>())
            })
            .await;
        read.map_err(|e| tracing::error!("sign-in settings: {e}")).ok().flatten()
    }

    /// One line in Python's event log, written by Python (it owns the log).
    fn audit(&self, message: String, level: &'static str) {
        let proxy = self.proxy.clone();
        tokio::spawn(async move {
            if let Err(e) = proxy.internal_log(&message, level).await {
                tracing::warn!("could not log {message:?}: {e}");
            }
        });
    }

    /// POST /login. `None`: Python answers.
    pub(crate) async fn login(&self, body: &[u8], request: &HeaderMap, peer: SocketAddr, tls: bool) -> Option<Response<Body>> {
        let key = peer.ip().to_string();
        if let Some(wait) = self.limiter.blocked(&key, now()) {
            return Some(json_error(StatusCode::TOO_MANY_REQUESTS, &format!("Too many login attempts. Try again in {wait}s.")));
        }
        let data: Value = serde_json::from_slice(body).ok()?;
        let data = data.as_object()?;
        let (typed, password) = (text_field(data, "username")?, text_field(data, "password")?);
        if !typed.is_ascii() {
            return None;
        }
        let username = py_strip(&typed).to_string();
        let values = self.login_settings(vec![(SETUP_COMPLETE_FLAG, Value::Null), ("web_username", "admin".into()), ("web_password_hash", Value::Null)]).await?;
        if setup_required(&values[0])? {
            return Some(json_error(StatusCode::PRECONDITION_REQUIRED, "Administrator credential setup is required"));
        }
        // str(db.setting("web_username", "admin")): only text is compared here
        let stored_user = values[1].as_str().map(str::to_string);
        let ok = match &values[2] {
            Value::Null => false,
            Value::String(h) if h.is_empty() => false,
            Value::String(h) => {
                let stored_user = stored_user?;
                if !stored_user.is_ascii() {
                    return None;
                }
                if !same(&username, &stored_user) {
                    false
                } else {
                    match parse_hash(h) {
                        Err(()) => return None,
                        Ok(None) => false,
                        Ok(Some((rounds, salt, digest))) => {
                            let pw = password.clone();
                            let computed = tokio::task::spawn_blocking(move || hex(&pbkdf2_sha256(pw.as_bytes(), &salt, rounds))).await.ok()?;
                            same(&computed, &digest)
                        }
                    }
                }
            }
            _ => return None,
        };
        if !ok {
            self.limiter.record(&key, now());
            self.audit(format!("Failed web login attempt from {key}"), "WARN");
            return Some(json_error(StatusCode::UNAUTHORIZED, "Invalid username or password"));
        }
        self.limiter.clear(&key);
        let token = match self.writer.create_session(&username, SESSION_TTL_SECONDS as f64, now()).await {
            Ok(t) => t,
            Err(e) => {
                tracing::error!("sign-in session could not be stored: {e}");
                return None;
            }
        };
        self.audit(format!("Web login succeeded from {key}"), "INFO");
        Some(ok_with_cookie(request, cookie(ax_db::sessions::SESSION_COOKIE, &token, tls)))
    }

    /// POST /api/auth/open: a session without typing anything, for this PC when the login is switched off.
    pub(crate) async fn open_without_login(&self, request: &HeaderMap, peer: SocketAddr, tls: bool) -> Option<Response<Body>> {
        let values = self.login_settings(vec![("app_login_required", "1".into()), (SETUP_COMPLETE_FLAG, Value::Null), ("web_username", "admin".into())]).await?;
        let required = login_required(&values[0]);
        let setup = setup_required(&values[1])?;
        let host = peer.ip().to_string();
        if required || setup || !(host == "127.0.0.1" || host == "::1") {
            return Some(json_error(StatusCode::FORBIDDEN, "Sign in with your username and password"));
        }
        // sessions.create(db.setting("web_username", "admin")): only text is stored here
        let user = values[2].as_str()?.to_string();
        let token = match self.writer.create_session(&user, SESSION_TTL_SECONDS as f64, now()).await {
            Ok(t) => t,
            Err(e) => {
                tracing::error!("session could not be stored: {e}");
                return None;
            }
        };
        Some(ok_with_cookie(request, cookie(ax_db::sessions::SESSION_COOKIE, &token, tls)))
    }

    /// POST /logout: the session's row goes, and the cookie is cleared.
    pub(crate) async fn logout(&self, request: &HeaderMap, tls: bool) -> Option<Response<Body>> {
        let header = request.get_all(hyper::header::COOKIE).iter().filter_map(|v| v.to_str().ok()).collect::<Vec<_>>().join("; ");
        if let Some(token) = ax_db::sessions::cookie_value(&header, ax_db::sessions::SESSION_COOKIE) {
            if let Err(e) = self.writer.end_session(token).await {
                tracing::error!("sign-out could not be stored: {e}");
                return None;
            }
        }
        Some(ok_with_cookie(request, cleared_cookie(SystemTime::now(), tls)))
    }
}

/// Starlette's `delete_cookie` for the session cookie.
pub fn cleared_cookie(at: SystemTime, secure: bool) -> String {
    format!(
        "{}=\"\"; expires={}; HttpOnly; Max-Age=0; Path=/; SameSite=strict{}",
        ax_db::sessions::SESSION_COOKIE,
        httpdate::fmt_http_date(at),
        if secure { "; Secure" } else { "" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Recorded from Python by tools/parity/gen_login_vectors.py.
    fn cases() -> Value {
        serde_json::from_str(&std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/login_cases.json")).unwrap()).unwrap()
    }

    #[test]
    fn pbkdf2_matches_hashlib() {
        let all = cases();
        let list = all["pbkdf2"].as_array().unwrap();
        assert!(list.len() >= 6);
        for c in list {
            let (password, salt) = (unhex(c["password"].as_str().unwrap()).unwrap(), unhex(c["salt"].as_str().unwrap()).unwrap());
            assert_eq!(hex(&pbkdf2_sha256(&password, &salt, c["rounds"].as_u64().unwrap() as u32)), c["digest"].as_str().unwrap(), "{c}");
        }
    }

    #[test]
    fn the_check_agrees_with_verify_password_whenever_it_answers() {
        let all = cases();
        let (mut answered, mut left) = (0, 0);
        for c in all["verify"].as_array().unwrap() {
            let (stored, password, python) = (c["stored"].as_str().unwrap(), c["password"].as_str().unwrap(), c["python"].as_bool().unwrap());
            let ours = match parse_hash(stored) {
                Err(()) => {
                    left += 1;
                    continue;
                }
                Ok(None) => false,
                Ok(Some((rounds, salt, digest))) => same(&hex(&pbkdf2_sha256(password.as_bytes(), &salt, rounds)), &digest),
            };
            assert_eq!(ours, python, "{c}");
            answered += 1;
        }
        assert!(answered >= 30 && left >= 4, "{answered} answered here, {left} left to Python");
    }

    #[test]
    fn hashes_are_read_like_verify_password_reads_them() {
        assert_eq!(parse_hash("pbkdf2_sha256$1000$73616c74$abc"), Ok(Some((1000, b"salt".to_vec(), "abc".into()))));
        assert_eq!(parse_hash("pbkdf2_sha256$1000$73616C74$abc"), Ok(Some((1000, b"salt".to_vec(), "abc".into()))));
        assert_eq!(parse_hash("pbkdf2_sha256$1000$73616c74"), Ok(None), "three parts: False");
        assert_eq!(parse_hash("md5$1000$73616c74$abc"), Ok(None));
        assert_eq!(parse_hash("pbkdf2_sha256$0$73616c74$abc"), Ok(None));
        assert_eq!(parse_hash("pbkdf2_sha256$1000$73616c74$é"), Ok(None));
        assert_eq!(parse_hash("pbkdf2_sha256$1000$73616c74$a$b"), Ok(Some((1000, b"salt".to_vec(), "a$b".into()))), "split('$', 3)");
        for odd in [
            "pbkdf2_sha256$ 1000$73616c74$abc",
            "pbkdf2_sha256$+1000$73616c74$abc",
            "pbkdf2_sha256$1_000$73616c74$abc",
            "pbkdf2_sha256$1000$73 61$abc",
            "pbkdf2_sha256$99999999999$73$abc",
        ] {
            assert_eq!(parse_hash(odd), Err(()), "{odd}");
        }
    }

    #[test]
    fn the_limiter_counts_like_python() {
        let l = Limiter::default();
        for i in 0..8 {
            assert_eq!(l.blocked("a", 1000.0 + i as f64), None);
            l.record("a", 1000.0 + i as f64);
        }
        assert_eq!(l.blocked("a", 1010.5), Some(289), "int(300 - 10.5)");
        assert_eq!(l.blocked("b", 1010.0), None, "per address");
        assert_eq!(l.blocked("a", 1299.9), Some(1));
        assert_eq!(l.blocked("a", 1300.0), None, "the first attempt left the window");
        l.clear("a");
        assert_eq!(l.attempts.lock().unwrap().get("a"), None);
    }

    #[test]
    fn settings_read_like_python() {
        use serde_json::json;
        assert_eq!(setup_required(&Value::Null), Some(true));
        assert_eq!(setup_required(&json!("  \x1c")), Some(true));
        assert_eq!(setup_required(&json!("2026-01-01")), Some(false));
        assert_eq!(setup_required(&json!(5)), None);
        assert!(login_required(&Value::Null));
        assert!(login_required(&json!("1")));
        assert!(login_required(&json!(0)), "0 or '1' is '1'");
        assert!(!login_required(&json!("0")));
        assert_eq!(py_strip("\x1f admin \x0b"), "admin");
    }

    #[test]
    fn the_cleared_cookie_reads_like_starlette_writes_it() {
        let at = UNIX_EPOCH + std::time::Duration::from_secs(1_796_789_091);
        assert_eq!(cleared_cookie(at, false), "session=\"\"; expires=Wed, 09 Dec 2026 04:04:51 GMT; HttpOnly; Max-Age=0; Path=/; SameSite=strict");
        assert!(cleared_cookie(at, true).ends_with("; SameSite=strict; Secure"));
    }
}
