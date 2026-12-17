//! GET /api/ai/history and /api/ai/investigations answered by the front door with ax-ai, but only when nothing has to be repaired.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ax_db::rusqlite::Connection;
use ax_db::sessions::token_hash;
use ax_server::config::{Config, Limits};
use ax_server::server;
use bytes::Bytes;
use http_body_util::{combinators::BoxBody, BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const KEY: &str = "0123456789abcdef0123456789abcdef";
const AUTH: &str = "Cookie: session=tok\r\n";
type B = BoxBody<Bytes, Infallible>;

fn create_table(c: &Connection, snapshot: &serde_json::Value, table: &str) {
    let cols: Vec<String> = snapshot[table]
        .as_array()
        .unwrap()
        .iter()
        .map(|col| format!("\"{}\" {}", col["name"].as_str().unwrap(), col["type"].as_str().unwrap()))
        .collect();
    c.execute_batch(&format!("CREATE TABLE \"{table}\" ({});", cols.join(", "))).unwrap();
}

fn database(extra: impl FnOnce(&Connection)) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let c = Connection::open(&path).unwrap();
    c.pragma_update(None, "journal_mode", "WAL").unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    for t in ["web_sessions", "settings", "ai_investigations", "ai_chat_messages", "ai_observations", "ai_evidence_history"] {
        create_table(&c, &snapshot, t);
    }
    let far = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() + 86_400.0;
    c.execute("INSERT INTO web_sessions VALUES (?1,'admin',?2)", (token_hash("tok"), far)).unwrap();
    c.execute_batch(
        "INSERT INTO ai_investigations(id,title,status,stage,local_session_id,summary,content_mode,created_at,updated_at) VALUES
            (1,'General','ACTIVE','OBSERVE','','','nsfw','2026-01-01T00:00:00+00:00','2026-01-01T00:00:00+00:00'),
            (2,'Uploads stop','ACTIVE','DIAGNOSE','s','Remux silent','nsfw','2026-01-02T00:00:00+00:00','2026-01-05T00:00:00+00:00'),
            (3,'Films look','ACTIVE','OBSERVE','','','sfw','2026-01-03T00:00:00+00:00','2026-01-06T00:00:00+00:00');
         INSERT INTO ai_chat_messages(id,conversation_id,role,content,response_id,created_at,investigation_id) VALUES
            (1,'c','user','first','', '2026-01-02T00:00:01+00:00',2),(2,'c','assistant','second','r','2026-01-02T00:00:02+00:00',2),
            (3,'c','user','other investigation','','2026-01-02T00:00:03+00:00',1),(4,'c','user','about films','','2026-01-03T00:00:01+00:00',3);
         INSERT INTO ai_observations(id,kind,content,created_at,investigation_id) VALUES (1,'PROBLEM','note','2026-01-03T00:00:00+00:00',2);
         INSERT INTO ai_evidence_history(id,evidence_id,investigation_id,kind,reason,scope,source_page,source,status,sha256,summary_json,created_at,updated_at)
            VALUES (1,'e1',2,'logs','','','','','SENT','','{\"lines\": 3}','2026-01-04T00:00:00+00:00','2026-01-04T00:00:00+00:00'),
                   (2,'e2',2,'state','','','','','STAGED','','not json','2026-01-04T00:00:01+00:00','2026-01-04T00:00:01+00:00');",
    )
    .unwrap();
    extra(&c);
    (dir, path)
}

async fn backend(req: Request<Incoming>) -> Result<Response<B>, Infallible> {
    let _ = req;
    Ok(Response::builder().header("content-type", "application/json").body(Full::new(Bytes::from(r#"{"from":"python"}"#)).boxed()).unwrap())
}

struct Door {
    addr: SocketAddr,
    _keep: Vec<tempfile::TempDir>,
}

async fn door(extra: impl FnOnce(&Connection)) -> Door {
    let up = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = up.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = up.accept().await else { break };
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(s), service_fn(backend)).await;
            });
        }
    });
    let dist = tempfile::tempdir().unwrap();
    std::fs::write(dist.path().join("index.html"), "x").unwrap();
    let (dbdir, dbpath) = database(extra);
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
        db: Some(dbpath),
        native_routes: vec!["ai_history".into(), "ai_investigations".into()],
        launch_secret: None,
        session_touch_interval: Duration::from_secs(300),
        rust_jobs: false,
    });
    tokio::spawn(async move {
        let _ = server::serve(l, cfg, std::future::pending()).await;
    });
    Door { addr, _keep: vec![dist, dbdir] }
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

fn active(id: &'static str) -> impl FnOnce(&Connection) {
    move |c: &Connection| {
        c.execute("INSERT INTO settings(key,value) VALUES ('ai_active_investigation_id',?1)", [id]).unwrap();
        c.execute("INSERT INTO settings(key,value) VALUES ('content_mode','\"nsfw\"')", []).unwrap();
    }
}

#[tokio::test]
async fn each_content_mode_sees_only_its_own_investigations() {
    // SFW keeps its own active investigation: the NSFW one, and its messages, are never shown there
    let d = door(|c: &Connection| {
        c.execute_batch("INSERT INTO settings(key,value) VALUES ('ai_active_investigation_id','2'),('ai_active_investigation_id_sfw','3'),('content_mode','\"sfw\"');")
            .unwrap();
    })
    .await;
    let r = get(d.addr, "/api/ai/history", "").await;
    assert_eq!(r.headers["x-served-by"], "rust");
    let v = json(&r);
    assert_eq!(v["investigation"]["title"], "Films look");
    let texts: Vec<&str> = v["messages"].as_array().unwrap().iter().map(|m| m["content"].as_str().unwrap()).collect();
    assert_eq!(texts, ["about films"]);
    let v = json(&get(d.addr, "/api/ai/investigations", "").await);
    let ids: Vec<i64> = v["investigations"].as_array().unwrap().iter().map(|i| i["id"].as_i64().unwrap()).collect();
    assert_eq!((v["active_id"].as_i64(), ids), (Some(3), vec![3]));
    // the SFW choice naming an NSFW investigation is not followed: Python picks the mode's own
    for setup in ["('ai_active_investigation_id','2'),('content_mode','\"sfw\"')", "('ai_active_investigation_id_sfw','2'),('content_mode','\"sfw\"')"] {
        let d = door(move |c: &Connection| c.execute_batch(&format!("INSERT INTO settings(key,value) VALUES {setup};")).unwrap()).await;
        assert_eq!(json(&get(d.addr, "/api/ai/history", "").await)["from"], "python", "{setup}");
    }
}

#[tokio::test]
async fn the_active_investigation_and_its_notes_come_from_rust() {
    let d = door(active("2")).await;
    let r = get(d.addr, "/api/ai/history", "").await;
    assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"));
    let v = json(&r);
    assert_eq!(v["investigation"]["title"], "Uploads stop");
    let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["investigation", "messages", "observations", "evidence"], "Python's key order");
    let texts: Vec<&str> = v["messages"].as_array().unwrap().iter().map(|m| m["content"].as_str().unwrap()).collect();
    assert_eq!(texts, ["first", "second"], "oldest first, only this investigation");
    assert_eq!(v["observations"][0]["kind"], "PROBLEM");
    assert_eq!(v["evidence"][0]["evidence_id"], "e2", "newest first");
    assert_eq!(v["evidence"][0]["summary"], serde_json::json!({}), "a summary that is not JSON reads as {{}}");
    assert_eq!(v["evidence"][1]["summary"], serde_json::json!({"lines": 3}));
    let r = get(d.addr, "/api/ai/investigations", "").await;
    assert_eq!(r.headers["x-served-by"], "rust");
    let v = json(&r);
    assert_eq!(v["active_id"], 2);
    let ids: Vec<i64> = v["investigations"].as_array().unwrap().iter().map(|i| i["id"].as_i64().unwrap()).collect();
    assert_eq!(ids, [2, 1], "most recently changed first");
}

#[tokio::test]
async fn a_text_id_is_read_like_python_s_int() {
    let d = door(active("\"2\"")).await;
    assert_eq!(get(d.addr, "/api/ai/history", "").await.headers["x-served-by"], "rust");
}

#[tokio::test]
async fn anything_python_would_repair_goes_to_python() {
    for setup in [None, Some("99"), Some("0"), Some("\"abc\""), Some("null"), Some("[2]")] {
        let d = door(move |c: &Connection| {
            c.execute("INSERT INTO settings(key,value) VALUES ('content_mode','\"nsfw\"')", []).unwrap();
            if let Some(v) = setup {
                c.execute("INSERT INTO settings(key,value) VALUES ('ai_active_investigation_id',?1)", [v]).unwrap();
            }
        })
        .await;
        for path in ["/api/ai/history", "/api/ai/investigations"] {
            let r = get(d.addr, path, "").await;
            assert_eq!(json(&r)["from"], "python", "{setup:?} {path}");
        }
    }
}

#[tokio::test]
async fn a_login_is_required() {
    let d = door(active("2")).await;
    let mut s = TcpStream::connect(d.addr).await.unwrap();
    s.write_all(b"GET /api/ai/history HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n").await.unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).await.unwrap();
    assert!(raw.starts_with("HTTP/1.1 401"), "{raw}");
}
