//! Sign-in and sign-out answered by the front door (native_login.rs): `/login`, `/logout`, `/api/auth/open`, the failed-attempt
//! limiter, the audit lines Python writes for it, and every case left to Python.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ax_config::secrets::SecretsStore;
use ax_core::vault::{secret_from_env, Vault};
use ax_db::rusqlite::Connection;
use ax_db::sessions::token_hash;
use ax_server::config::{Config, Limits};
use ax_server::server;
use bytes::Bytes;
use http_body_util::{combinators::BoxBody, BodyExt, Full};
use hyper::service::service_fn;
use hyper::Response;
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const KEY: &str = "0123456789abcdef0123456789abcdef";
const SETUP_DONE: (&str, &str) = ("web_login_setup_complete_v28_9", "\"2026-01-01T00:00:00+00:00\"");
type B = BoxBody<Bytes, Infallible>;
/// sealed settings, body, why Python answers.
type Case = (Vec<(&'static str, Value)>, String, &'static str);

struct Door {
    addr: SocketAddr,
    db: PathBuf,
    /// The `/internal/log` calls the backend received.
    logged: Arc<Mutex<Vec<String>>>,
    _keep: Vec<tempfile::TempDir>,
}

/// `secrets`: sealed settings (`web_username`, `web_password_hash`); `rows`: plain settings rows.
async fn door(secrets: &[(&str, Value)], rows: &[(&str, &str)]) -> Door {
    let root = tempfile::tempdir().unwrap();
    let (key_dir, secrets_path, provider_keys) = (root.path().join("key"), root.path().join("auth/secrets.json"), root.path().join("auth/provider_keys.json"));
    std::fs::create_dir_all(secrets_path.parent().unwrap()).unwrap();
    let vault = Vault { secret: secret_from_env(), key_dir: key_dir.clone(), encrypted_user_files: vec![secrets_path.clone(), provider_keys.clone()] };
    let store = SecretsStore::new(vault, secrets_path.clone());
    for (k, v) in secrets {
        store.set(k, v.clone()).unwrap();
    }
    let internal = Arc::new(
        json!({"desktop_landing": null, "vault": {
            "key_dir": key_dir, "secrets_path": secrets_path, "metadata_keys_path": provider_keys, "encrypted_user_files": [secrets_path, provider_keys],
        }})
        .to_string(),
    );
    let logged = Arc::new(Mutex::new(Vec::new()));
    let up = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = up.local_addr().unwrap();
    let log_sink = logged.clone();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = up.accept().await else { break };
            let (internal, log_sink) = (internal.clone(), log_sink.clone());
            tokio::spawn(async move {
                let svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let body = match req.uri().path() {
                        "/internal/provider-keys" => (*internal).clone(),
                        "/internal/log" => {
                            assert_eq!(req.headers().get("x-archive-x-internal").and_then(|v| v.to_str().ok()), Some(KEY));
                            log_sink.lock().unwrap().push(req.uri().query().unwrap_or("").to_string());
                            r#"{"ok":true}"#.to_string()
                        }
                        _ => r#"{"from":"python"}"#.to_string(),
                    };
                    async move { Ok::<Response<B>, Infallible>(Response::builder().header("content-type", "application/json").body(Full::new(Bytes::from(body)).boxed()).unwrap()) }
                });
                let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(s), svc).await;
            });
        }
    });
    let db = root.path().join("archive.db");
    let c = Connection::open(&db).unwrap();
    c.pragma_update(None, "journal_mode", "WAL").unwrap();
    let snapshot: Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    for table in ["web_sessions", "settings"] {
        let cols: Vec<String> = snapshot[table]
            .as_array()
            .unwrap()
            .iter()
            .map(|col| format!("\"{}\" {}", col["name"].as_str().unwrap(), col["type"].as_str().unwrap()))
            .collect();
        c.execute_batch(&format!("CREATE TABLE \"{table}\" ({});", cols.join(", "))).unwrap();
    }
    for (k, v) in rows {
        c.execute("INSERT INTO settings(key,value) VALUES (?1,?2)", (k, v)).unwrap();
    }
    let dist = tempfile::tempdir().unwrap();
    std::fs::write(dist.path().join("index.html"), "x").unwrap();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let cfg = Arc::new(Config {
        listen: addr,
        upstream,
        upstream_plain: true,
        dist: dist.path().to_path_buf(),
        cert: None,
        key: None,
        proxy_key: KEY.into(),
        print_ready: false,
        limits: Limits::default(),
        db: Some(db.clone()),
        native_routes: vec!["all".into()],
        launch_secret: None,
        session_touch_interval: Duration::from_secs(300),
        rust_jobs: false,
    });
    tokio::spawn(async move {
        let _ = server::serve(l, cfg, std::future::pending()).await;
    });
    Door { addr, db, logged, _keep: vec![dist, root] }
}

impl Door {
    fn sessions(&self) -> Vec<(String, String)> {
        let c = Connection::open(&self.db).unwrap();
        let mut st = c.prepare("SELECT token_hash,username FROM web_sessions").unwrap();
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect();
        rows
    }
    /// The audit lines, once the background calls have landed.
    async fn logged(&self, n: usize) -> Vec<String> {
        for _ in 0..100 {
            if self.logged.lock().unwrap().len() >= n {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.logged.lock().unwrap().clone()
    }
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
    fn served_by(&self) -> &str {
        self.header("x-served-by").unwrap_or("")
    }
    fn session_cookie(&self) -> String {
        let c = self.header("set-cookie").unwrap();
        c.strip_prefix("session=").unwrap().split(';').next().unwrap().to_string()
    }
}

async fn send(addr: SocketAddr, method: &str, path: &str, body: &str, extra: &str) -> Reply {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: archive.test\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra}\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut lines = head.lines();
    let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
    let headers = lines.filter_map(|l| l.split_once(": ")).map(|(k, v)| (k.to_ascii_lowercase(), v.to_string())).collect();
    Reply { status, headers, body: String::from_utf8_lossy(&raw[split + 4..]).to_string() }
}

/// The test account, recorded from Python by tools/parity/gen_login_vectors.py (so no password is written in this file).
struct Account {
    password: String,
    stored_hash: String,
    wrong: Vec<String>,
}

fn account() -> Account {
    let all: Value = serde_json::from_str(&std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/login_cases.json")).unwrap()).unwrap();
    let a = &all["account"];
    let text = |v: &Value| v.as_str().unwrap().to_string();
    Account { password: text(&a["password"]), stored_hash: text(&a["stored_hash"]), wrong: a["wrong_passwords"].as_array().unwrap().iter().map(text).collect() }
}

fn creds(user: &str, secret: &str) -> String {
    json!({"username": user, "password": secret}).to_string()
}

fn signed_in() -> Vec<(&'static str, Value)> {
    vec![("web_username", json!("me")), ("web_password_hash", json!(account().stored_hash))]
}

#[tokio::test]
async fn the_right_password_signs_in_and_the_session_works() {
    let a = account();
    let d = door(&signed_in(), &[SETUP_DONE]).await;
    let r = send(d.addr, "POST", "/login", &creds("  me \t", &a.password), "").await;
    assert_eq!((r.status, r.served_by(), r.body.as_str()), (200, "rust", r#"{"ok":true}"#));
    let token = r.session_cookie();
    assert_eq!(r.header("set-cookie").unwrap(), format!("session={token}; HttpOnly; Max-Age=2592000; Path=/; SameSite=strict"));
    assert_eq!(d.sessions(), [(token_hash(&token), "me".to_string())], "stored under the name as typed, stripped");
    assert_eq!(d.logged(1).await, ["level=INFO&message=Web%20login%20succeeded%20from%20127%2E0%2E0%2E1"]);
    let w = send(d.addr, "GET", "/api/settings/weblogin", "", &format!("Cookie: session={token}\r\n")).await;
    assert_eq!((w.status, w.served_by()), (200, "rust"), "{}", w.body);
}

#[tokio::test]
async fn wrong_details_are_refused_and_counted_until_the_limit() {
    let a = account();
    let d = door(&signed_in(), &[SETUP_DONE]).await;
    for (i, body) in [creds("you", &a.password), creds("ME", &a.password), json!({}).to_string()]
        .into_iter()
        .chain(a.wrong[..5].iter().map(|w| creds("me", w)))
        .collect::<Vec<_>>()
        .iter()
        .enumerate()
    {
        let r = send(d.addr, "POST", "/login", body, "").await;
        assert_eq!((r.status, r.served_by(), r.body.as_str()), (401, "rust", r#"{"detail":"Invalid username or password"}"#), "attempt {i}: {body}");
        assert!(r.header("set-cookie").is_none());
    }
    let logged = d.logged(8).await;
    assert_eq!(logged.len(), 8);
    assert!(logged.iter().all(|l| l == "level=WARN&message=Failed%20web%20login%20attempt%20from%20127%2E0%2E0%2E1"), "{logged:?}");
    // the ninth, even with the right password, waits out the window
    let r = send(d.addr, "POST", "/login", &creds("me", &a.password), "").await;
    assert_eq!((r.status, r.served_by()), (429, "rust"));
    assert!(r.body.starts_with(r#"{"detail":"Too many login attempts. Try again in 29"#), "{}", r.body);
    // so does a body Python would read differently: the limit comes first, as in Python
    let r = send(d.addr, "POST", "/login", "not json", "").await;
    assert_eq!((r.status, r.served_by()), (429, "rust"));
    assert!(d.sessions().is_empty());
}

#[tokio::test]
async fn sign_in_waits_for_the_first_run_setup() {
    let a = account();
    let d = door(&signed_in(), &[]).await;
    let r = send(d.addr, "POST", "/login", &creds("me", &a.password), "").await;
    assert_eq!((r.status, r.served_by(), r.body.as_str()), (428, "rust", r#"{"detail":"Administrator credential setup is required"}"#));
    let d = door(&[("web_password_hash", json!(a.stored_hash))], &[SETUP_DONE]).await;
    let r = send(d.addr, "POST", "/login", &creds("admin", &a.password), "").await;
    assert_eq!((r.status, r.served_by()), (200, "rust"), "no stored name: Python's default admin");
    let d = door(&[("web_username", json!("me"))], &[SETUP_DONE]).await;
    let r = send(d.addr, "POST", "/login", &creds("me", &a.password), "").await;
    assert_eq!((r.status, r.served_by()), (401, "rust"), "no stored password: nobody signs in");
}

#[tokio::test]
async fn python_answers_what_it_could_read_differently() {
    let a = account();
    let odd_hash = a.stored_hash.replacen("$1000$", "$ 1000$", 1);
    let cases: Vec<Case> = vec![
        (signed_in(), "not json".into(), "a body that is not JSON"),
        (signed_in(), "[1]".into(), "a body that is not an object"),
        (signed_in(), json!({"username": null, "password": a.password}).to_string(), "a name that is not text"),
        (signed_in(), json!({"username": "me", "password": 5}).to_string(), "a password that is not text"),
        (signed_in(), creds("mé", &a.password), "a non-ASCII name"),
        (vec![("web_username", json!("mé")), ("web_password_hash", json!(a.stored_hash))], creds("me", &a.password), "a non-ASCII stored name"),
        (vec![("web_username", json!(7)), ("web_password_hash", json!(a.stored_hash))], creds("7", &a.password), "a stored name that is not text"),
        (vec![("web_username", json!("me")), ("web_password_hash", json!(odd_hash))], creds("me", &a.password), "an unusual hash spelling"),
    ];
    for (secrets, body, why) in cases {
        let d = door(&secrets, &[SETUP_DONE]).await;
        let r = send(d.addr, "POST", "/login", &body, "").await;
        assert_eq!((r.served_by(), r.body.as_str()), ("python", r#"{"from":"python"}"#), "{why}");
        assert!(d.sessions().is_empty() && d.logged(0).await.is_empty(), "{why}: nothing written or logged");
    }
}

#[tokio::test]
async fn a_cross_site_sign_in_is_refused() {
    let a = account();
    let d = door(&signed_in(), &[SETUP_DONE]).await;
    for path in ["/login", "/logout", "/api/auth/open"] {
        let r = send(d.addr, "POST", path, &creds("me", &a.password), "Origin: https://evil.example\r\n").await;
        assert_eq!((r.status, r.served_by(), r.body.as_str()), (403, "rust", r#"{"detail":"Cross-origin mutation rejected"}"#), "{path}");
    }
    assert!(d.sessions().is_empty());
}

#[tokio::test]
async fn sign_out_ends_the_session_and_clears_the_cookie() {
    let a = account();
    let d = door(&signed_in(), &[SETUP_DONE]).await;
    let token = send(d.addr, "POST", "/login", &creds("me", &a.password), "").await.session_cookie();
    let other = send(d.addr, "POST", "/login", &creds("me", &a.password), "").await.session_cookie();
    assert_eq!(d.sessions().len(), 2);
    let r = send(d.addr, "POST", "/logout", "", &format!("Cookie: session={token}\r\n")).await;
    assert_eq!((r.status, r.served_by(), r.body.as_str()), (200, "rust", r#"{"ok":true}"#));
    let cleared = r.header("set-cookie").unwrap();
    assert!(cleared.starts_with("session=\"\"; expires=") && cleared.ends_with(" GMT; HttpOnly; Max-Age=0; Path=/; SameSite=strict"), "{cleared}");
    assert_eq!(d.sessions(), [(token_hash(&other), "me".to_string())], "only this session ends");
    let w = send(d.addr, "GET", "/api/settings/weblogin", "", &format!("Cookie: session={token}\r\n")).await;
    assert_eq!((w.status, w.served_by()), (401, "rust"));
    // without a session it is still an ordinary goodbye
    let r = send(d.addr, "POST", "/logout", "", "").await;
    assert_eq!((r.status, r.served_by(), r.body.as_str()), (200, "rust", r#"{"ok":true}"#));
}

#[tokio::test]
async fn this_pc_opens_without_a_login_only_when_it_is_switched_off() {
    for (rows, why) in [
        (vec![SETUP_DONE], "the login is on by default"),
        (vec![SETUP_DONE, ("app_login_required", "\"1\"")], "the login is on"),
        (vec![("app_login_required", "\"0\"")], "setup is not done"),
    ] {
        let d = door(&signed_in(), &rows).await;
        let r = send(d.addr, "POST", "/api/auth/open", "", "").await;
        assert_eq!((r.status, r.served_by(), r.body.as_str()), (403, "rust", r#"{"detail":"Sign in with your username and password"}"#), "{why}");
        assert!(d.sessions().is_empty());
    }
    let d = door(&signed_in(), &[SETUP_DONE, ("app_login_required", "\"0\"")]).await;
    let r = send(d.addr, "POST", "/api/auth/open", "", "").await;
    assert_eq!((r.status, r.served_by(), r.body.as_str()), (200, "rust", r#"{"ok":true}"#));
    assert_eq!(d.sessions(), [(token_hash(&r.session_cookie()), "me".to_string())]);
    assert!(d.logged(0).await.is_empty(), "Python logs nothing here either");
}

#[tokio::test]
async fn a_session_in_use_on_the_front_door_slides_its_own_expiry() {
    let a = account();
    let d = door(&signed_in(), &[SETUP_DONE]).await;
    let token = send(d.addr, "POST", "/login", &creds("me", &a.password), "").await.session_cookie();
    let soon = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() + 100.0;
    let c = Connection::open(&d.db).unwrap();
    c.execute("UPDATE web_sessions SET expires=?1", [soon]).unwrap();
    let expires = || -> f64 { c.query_row("SELECT expires FROM web_sessions", [], |r| r.get(0)).unwrap() };
    let w = send(d.addr, "GET", "/api/settings/weblogin", "", &format!("Cookie: session={token}\r\n")).await;
    assert_eq!((w.status, w.served_by()), (200, "rust"));
    for _ in 0..100 {
        if expires() > soon {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(expires() > soon + 29.0 * 24.0 * 3600.0, "written by the front door itself, 30 days from now: {}", expires() - soon);
    // signed out meanwhile: a later use does not bring the session back
    send(d.addr, "POST", "/logout", "", &format!("Cookie: session={token}\r\n")).await;
    assert_eq!(c.query_row("SELECT COUNT(*) FROM web_sessions", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
}
