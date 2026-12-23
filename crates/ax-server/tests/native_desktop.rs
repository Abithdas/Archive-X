//! `/desktop/session` answered by the front door (native_desktop.rs): the desktop app's start-up hand-off, and every case that is
//! left to Python.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
const SECRET: &str = "launch-secret-0123456789";
const TTL: f64 = 30.0 * 24.0 * 3600.0;
type B = BoxBody<Bytes, Infallible>;
/// launch secret, `desktop_landing`, settings rows, address, why Python answers.
type Case<'a> = (Option<&'a str>, Value, &'a [(&'a str, &'a str)], String, &'a str);

struct Door {
    addr: SocketAddr,
    db: PathBuf,
    _keep: Vec<tempfile::TempDir>,
}

/// `landing`: what Python's internal answer gives as `desktop_landing` (`Value::Null` outside desktop mode).
/// `username`: the sealed `web_username`, if any. `rows`: plain settings rows.
async fn door(secret: Option<&str>, landing: Value, username: Option<&str>, rows: &[(&str, &str)]) -> Door {
    let root = tempfile::tempdir().unwrap();
    let (key_dir, secrets, provider_keys) = (root.path().join("key"), root.path().join("auth/secrets.json"), root.path().join("auth/provider_keys.json"));
    std::fs::create_dir_all(secrets.parent().unwrap()).unwrap();
    if let Some(u) = username {
        let vault = Vault { secret: secret_from_env(), key_dir: key_dir.clone(), encrypted_user_files: vec![secrets.clone(), provider_keys.clone()] };
        SecretsStore::new(vault, secrets.clone()).set("web_username", json!(u)).unwrap();
    }
    let internal = Arc::new(
        json!({"desktop_landing": landing, "vault": {
            "key_dir": key_dir, "secrets_path": secrets, "metadata_keys_path": provider_keys, "encrypted_user_files": [secrets, provider_keys],
        }})
        .to_string(),
    );
    let up = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = up.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = up.accept().await else { break };
            let internal = internal.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let body = if req.uri().path() == "/internal/provider-keys" { (*internal).clone() } else { r#"{"from":"python"}"#.to_string() };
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
    c.execute_batch("CREATE UNIQUE INDEX web_sessions_pk ON web_sessions(token_hash)").unwrap();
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
        launch_secret: secret.map(str::to_string),
        session_touch_interval: Duration::from_secs(300),
        rust_jobs: false,
    });
    tokio::spawn(async move {
        let _ = server::serve(l, cfg, std::future::pending()).await;
    });
    Door { addr, db, _keep: vec![dist, root] }
}

impl Door {
    fn sessions(&self) -> Vec<(String, String, f64)> {
        let c = Connection::open(&self.db).unwrap();
        let mut st = c.prepare("SELECT token_hash,username,expires FROM web_sessions").unwrap();
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect();
        rows
    }
}

struct Reply {
    status: u16,
    /// Every header line, lower-case name, in order (two `set-cookie` lines stay two).
    headers: Vec<(String, String)>,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
    fn all(&self, name: &str) -> Vec<&str> {
        self.headers.iter().filter(|(k, _)| k == name).map(|(_, v)| v.as_str()).collect()
    }
}

async fn get(addr: SocketAddr, path: &str, extra: &str) -> Reply {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n{extra}\r\n").as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut lines = head.lines();
    let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
    let headers = lines.filter_map(|l| l.split_once(": ")).map(|(k, v)| (k.to_ascii_lowercase(), v.to_string())).collect();
    Reply { status, headers, body: String::from_utf8_lossy(&raw[split + 4..]).to_string() }
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
}

#[tokio::test]
async fn the_desktop_window_gets_a_session_from_rust_and_can_use_it() {
    let d = door(Some(SECRET), json!("/library"), Some("me"), &[]).await;
    let started = now();
    let r = get(d.addr, &format!("/desktop/session?token={SECRET}"), "").await;
    assert_eq!((r.status, r.header("x-served-by")), (200, Some("rust")), "{}", r.body);
    assert_eq!(r.header("cache-control"), Some("no-store"));
    assert_eq!(r.header("content-type"), Some("text/html; charset=utf-8"));
    assert_eq!(
        r.body,
        "<!doctype html><meta charset=\"utf-8\"><title>Archive X</title><meta http-equiv=\"refresh\" content=\"0;url=/library\"><style>html{background:#232833}</style><script>location.replace(\"/library\")</script>"
    );
    let cookies = r.all("set-cookie");
    assert_eq!(cookies.len(), 2, "{cookies:?}");
    let token = cookies[0].strip_prefix("session=").unwrap().split(';').next().unwrap().to_string();
    assert_eq!(cookies[0], format!("session={token}; HttpOnly; Max-Age=2592000; Path=/; SameSite=strict"), "not Secure over http, as in Python");
    assert_eq!(token.len(), 43, "secrets.token_urlsafe(32)");
    let guard_cookie = cookies[1].strip_prefix("ax_desktop=").unwrap().split(';').next().unwrap().to_string();
    assert_eq!(cookies[1], format!("ax_desktop={guard_cookie}; HttpOnly; Max-Age=2592000; Path=/; SameSite=strict"));
    let rows = d.sessions();
    assert_eq!(rows.len(), 1);
    let (hash, user, expires) = &rows[0];
    assert_eq!((hash.as_str(), user.as_str()), (token_hash(&token).as_str(), "me"), "only the hash is stored, under the sealed user name");
    assert!(*expires >= started + TTL && *expires <= now() + TTL, "{expires}");
    // The two cookies are all the window needs for the routes the front door answers.
    let cookie = format!("Cookie: session={token}; ax_desktop={guard_cookie}\r\n");
    let w = get(d.addr, "/api/settings/weblogin", &cookie).await;
    assert_eq!((w.status, w.header("x-served-by")), (200, Some("rust")), "{}", w.body);
    // Without the guard cookie the request is not answered here (Python gives its 403).
    let w = get(d.addr, "/api/settings/weblogin", &format!("Cookie: session={token}\r\n")).await;
    assert_eq!(w.header("x-served-by"), Some("python"));
}

#[tokio::test]
async fn the_guard_cookie_is_the_hmac_python_computes() {
    let d = door(Some(SECRET), json!("/"), None, &[]).await;
    let r = get(d.addr, &format!("/desktop/session?token={SECRET}"), "").await;
    assert_eq!(r.status, 200, "{}", r.body);
    // python3 -c "import hmac,hashlib;print(hmac.new(b'launch-secret-0123456789',b'archive-x-desktop-cookie',hashlib.sha256).hexdigest())"
    let expected = "0f327b44837abb29857b402d22bda2c4c6c64929a8d07d5187b4810c2e3bd026";
    let cookie = r.all("set-cookie")[1];
    assert!(cookie.starts_with(&format!("ax_desktop={expected};")), "{cookie}");
    assert_eq!(d.sessions()[0].1, "admin", "no stored user name: Python's default");
}

#[tokio::test]
async fn a_wrong_or_missing_token_is_refused_like_python_refuses_it() {
    let d = door(Some(SECRET), json!("/"), Some("me"), &[]).await;
    for path in ["/desktop/session?token=nope", "/desktop/session", "/desktop/session?token=", &format!("/desktop/session?token={SECRET}x")] {
        let r = get(d.addr, path, "").await;
        assert_eq!((r.status, r.header("x-served-by"), r.body.as_str()), (403, Some("rust"), r#"{"detail":"Invalid desktop token"}"#), "{path}");
        assert!(r.all("set-cookie").is_empty());
    }
    assert!(d.sessions().is_empty());
}

#[tokio::test]
async fn python_answers_whatever_the_front_door_cannot_answer_the_same_way() {
    let ok = format!("/desktop/session?token={SECRET}");
    let cases: Vec<Case> = vec![
        (None, json!("/"), &[], ok.clone(), "no launch secret given to the front door"),
        (Some(SECRET), Value::Null, &[], ok.clone(), "the backend is not in desktop mode"),
        (Some(SECRET), json!("/"), &[("web_username", "\"old\"")], ok.clone(), "Python would move the old clear-text user name first"),
        (Some(SECRET), json!("/"), &[], format!("{ok}&token={SECRET}"), "a repeated token"),
    ];
    for (secret, landing, rows, path, why) in cases {
        let d = door(secret, landing, None, rows).await;
        let r = get(d.addr, &path, "").await;
        assert_eq!(r.header("x-served-by"), Some("python"), "{why}");
        assert!(d.sessions().is_empty(), "{why}: nothing written");
    }
}

#[test]
fn the_sessions_table_has_the_shape_the_writer_expects() {
    let snapshot: Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    let names: Vec<&str> = snapshot["web_sessions"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["token_hash", "username", "expires"]);
}
