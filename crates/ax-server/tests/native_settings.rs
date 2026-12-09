//! The settings pages answered by the front door (native_settings.rs), and handed to Python whenever Python's read would write.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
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
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const KEY: &str = "0123456789abcdef0123456789abcdef";
const AUTH: &str = "Cookie: session=tok\r\n";
const PAGES: [&str; 4] = ["/api/settings/scan-schedule", "/api/settings/metadata", "/api/settings/folder-preference?key=transfer_source", "/api/settings/weblogin"];
type B = BoxBody<Bytes, Infallible>;

struct Paths {
    key_dir: PathBuf,
    secrets: PathBuf,
    provider_keys: PathBuf,
}

impl Paths {
    fn new(root: &Path) -> Paths {
        Paths { key_dir: root.join("key"), secrets: root.join("auth/secrets.json"), provider_keys: root.join("auth/provider_keys.json") }
    }
    fn vault(&self) -> Vault {
        Vault { secret: secret_from_env(), key_dir: self.key_dir.clone(), encrypted_user_files: vec![self.secrets.clone(), self.provider_keys.clone()] }
    }
    fn internal(&self) -> String {
        json!({"vault": {
            "key_dir": self.key_dir, "secrets_path": self.secrets, "metadata_keys_path": self.provider_keys,
            "encrypted_user_files": [self.secrets, self.provider_keys],
        }})
        .to_string()
    }
}

struct Door {
    addr: SocketAddr,
    db: PathBuf,
    paths: Paths,
    _keep: Vec<tempfile::TempDir>,
}

/// `vault: false`: Python's internal answer has no vault details (an older backend).
async fn door(rows: &[(&str, &str)], vault: bool) -> Door {
    let root = tempfile::tempdir().unwrap();
    let paths = Paths::new(root.path());
    std::fs::create_dir_all(paths.secrets.parent().unwrap()).unwrap();
    let internal = Arc::new(if vault { paths.internal() } else { "{}".into() });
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
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    for table in ["web_sessions", "settings"] {
        let cols: Vec<String> = snapshot[table]
            .as_array()
            .unwrap()
            .iter()
            .map(|col| format!("\"{}\" {}", col["name"].as_str().unwrap(), col["type"].as_str().unwrap()))
            .collect();
        c.execute_batch(&format!("CREATE TABLE \"{table}\" ({});", cols.join(", "))).unwrap();
    }
    let far = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() + 86_400.0;
    c.execute("INSERT INTO web_sessions VALUES (?1,'admin',?2)", (token_hash("tok"), far)).unwrap();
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
        native_routes: vec![
            "settings_scan_schedule".into(),
            "settings_metadata".into(),
            "settings_folder_preference".into(),
            "settings_weblogin".into(),
            "settings_experience".into(),
        ],
        launch_secret: None,
        session_touch_interval: Duration::from_secs(300),
    });
    tokio::spawn(async move {
        let _ = server::serve(l, cfg, std::future::pending()).await;
    });
    Door { addr, db, paths, _keep: vec![dist, root] }
}

impl Door {
    fn settings(&self) -> Vec<(String, String)> {
        let c = Connection::open(&self.db).unwrap();
        let mut st = c.prepare("SELECT key,value FROM settings ORDER BY key").unwrap();
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect();
        rows
    }
}

struct Reply {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn get(addr: SocketAddr, path: &str, extra: &str) -> Reply {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: archive.test\r\nConnection: close\r\n{AUTH}{extra}\r\n").as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut lines = head.lines();
    let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
    let headers: HashMap<String, String> = lines.filter_map(|l| l.split_once(": ")).map(|(k, v)| (k.to_ascii_lowercase(), v.to_string())).collect();
    let mut body = raw[split + 4..].to_vec();
    if headers.get("transfer-encoding").map(|v| v == "chunked").unwrap_or(false) {
        let mut out = Vec::new();
        let mut b = &body[..];
        while let Some(p) = b.windows(2).position(|w| w == b"\r\n") {
            let n = usize::from_str_radix(std::str::from_utf8(&b[..p]).unwrap().trim(), 16).unwrap_or(0);
            if n == 0 {
                break;
            }
            out.extend_from_slice(&b[p + 2..p + 2 + n]);
            b = &b[p + 2 + n + 2..];
        }
        body = out;
    }
    Reply { status, headers, body }
}

fn json(r: &Reply) -> serde_json::Value {
    serde_json::from_slice(&r.body).unwrap()
}

#[tokio::test]
async fn the_pages_come_from_rust_and_read_like_python() {
    let rows = [
        ("metadata_scan_window_enabled", "\"1\""),
        ("metadata_scan_window_end", "\"06:15\""),
        ("ax_folder_pref_transfer_source", "\"D:\\\\Incoming\""),
        ("web_login_setup_complete_v28_9", "\"2026-01-01T00:00:00+00:00\""),
        ("app_login_required", "\"0\""),
    ];
    let d = door(&rows, true).await;
    // web_username is a secret (config.SECRET_KEYS): it lives in the sealed file, not the table
    SecretsStore::new(d.paths.vault(), d.paths.secrets.clone()).set("web_username", json!("me")).unwrap();
    let before = d.settings();
    let mut answers = Vec::new();
    for page in PAGES {
        let r = get(d.addr, page, "").await;
        assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"), "{page}");
        answers.push(String::from_utf8(r.body).unwrap());
    }
    assert_eq!(
        answers,
        [
            r#"{"enabled":true,"start":"01:00","end":"06:15"}"#,
            r#"{"stashdb_api_key":"","stashdb_configured":false,"tpdb_token":"","tpdb_configured":false}"#,
            r#"{"ok":true,"key":"transfer_source","path":"D:\\Incoming"}"#,
            r#"{"username":"me","default_login":false,"login_required":false}"#,
        ],
        "FastAPI's compact JSON, in Python's key order"
    );
    assert_eq!(d.settings(), before, "nothing written");
    let sealed = std::fs::read(&d.paths.secrets).unwrap();
    for page in PAGES {
        get(d.addr, page, "").await;
    }
    assert_eq!(std::fs::read(&d.paths.secrets).unwrap(), sealed, "the vault file is left alone");
}

#[tokio::test]
async fn provider_keys_are_read_from_the_sealed_file() {
    let d = door(&[], true).await;
    // the provider keys are secrets, so Python never looks at the old provider-keys file for them
    std::fs::write(&d.paths.provider_keys, "{}").unwrap();
    let store = SecretsStore::new(d.paths.vault(), d.paths.secrets.clone());
    store.set("stashdb_api_key", json!("stash-0123456789")).unwrap();
    store.set("tpdb_api_token", json!("tp")).unwrap();
    let r = get(d.addr, "/api/settings/metadata", "").await;
    assert_eq!(r.headers["x-served-by"], "rust");
    assert_eq!(json(&r), json!({"stashdb_api_key": "stas…6789", "stashdb_configured": true, "tpdb_token": "set", "tpdb_configured": true}));
}

#[tokio::test]
async fn reads_python_would_repair_go_to_python() {
    // a provider key left in the table by an old version: Python moves it into the vault
    let d = door(&[("stashdb_api_key", "\"old\"")], true).await;
    assert_eq!(json(&get(d.addr, "/api/settings/metadata", "").await)["from"], "python");
    let d = door(&[("web_username", "\"old\"")], true).await;
    assert_eq!(json(&get(d.addr, "/api/settings/weblogin", "").await)["from"], "python");
    // a clear-text secrets file: Python seals it on the way
    let d = door(&[], true).await;
    std::fs::write(&d.paths.secrets, r#"{"stashdb_api_key": "x"}"#).unwrap();
    assert_eq!(json(&get(d.addr, "/api/settings/metadata", "").await)["from"], "python");
}

#[tokio::test]
async fn values_python_answers_itself() {
    for (rows, page) in
        [(vec![("web_username", "7")], "/api/settings/weblogin"), (vec![], "/api/settings/folder-preference?key=other"), (vec![], "/api/settings/folder-preference")]
    {
        let d = door(&rows, true).await;
        assert_eq!(json(&get(d.addr, page, "").await)["from"], "python", "{page}");
    }
}

#[tokio::test]
async fn an_older_backend_without_vault_details_keeps_the_pages() {
    let d = door(&[], false).await;
    for page in PAGES {
        assert_eq!(json(&get(d.addr, page, "").await)["from"], "python", "{page}");
    }
}

#[tokio::test]
async fn a_login_is_required() {
    let d = door(&[], true).await;
    let mut s = TcpStream::connect(d.addr).await.unwrap();
    s.write_all(b"GET /api/settings/weblogin HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n").await.unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).await.unwrap();
    assert!(raw.starts_with("HTTP/1.1 401"), "{raw}");
}

#[tokio::test]
async fn the_experience_settings_read_like_python() {
    let d = door(&[], true).await;
    let r = get(d.addr, "/api/settings/experience", "").await;
    assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"));
    assert_eq!(
        String::from_utf8(r.body).unwrap(),
        concat!(
            r#"{"autoplay":true,"autonext":true,"autonext_mode":"context","theme_mode":"system","theme_preset":"nord","grid_density":"default","#,
            r#""ui_scale":100,"live_seek_preview":true,"hover_trailers":true,"pages_sfw":[],"pages_nsfw":[],"resume_prompt":true,"partial_cache_prompt":false}"#
        )
    );
    let rows = [
        ("ta_autoplay", "\"0\""),
        ("ta_autonext_mode", "\"channel\""),
        ("ax_theme_mode", "\"auto-time\""),
        ("ax_theme_preset", "\"Teal-Coral\""),
        ("ax_ui_scale", "\"85\""),
        ("ta_pages_nsfw", "\"/ai,/photos\""),
        ("ta_partial_cache_prompt", "\"1\""),
    ];
    let d = door(&rows, true).await;
    let before = d.settings();
    let r = get(d.addr, "/api/settings/experience", "").await;
    assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"));
    assert_eq!(
        String::from_utf8(r.body).unwrap(),
        concat!(
            r#"{"autoplay":false,"autonext":true,"autonext_mode":"channel","theme_mode":"system","theme_preset":"teal-coral","grid_density":"default","#,
            r#""ui_scale":85,"live_seek_preview":true,"hover_trailers":true,"pages_sfw":[],"pages_nsfw":["/photos","/ai"],"resume_prompt":true,"partial_cache_prompt":true}"#
        )
    );
    assert_eq!(d.settings(), before, "nothing written");
    // a value Python fails on (a list cannot be looked up in a set) or reads its own way goes to Python
    for value in ["[\"0\"]", "\"1_00\""] {
        let key = if value.starts_with('[') { "ta_autoplay" } else { "ax_ui_scale" };
        let d = door(&[(key, value)], true).await;
        assert_eq!(get(d.addr, "/api/settings/experience", "").await.headers["x-served-by"], "python", "{key}={value}");
    }
}
