//! A route answered by the front door itself (GET /api/photos/channels): same answer as Python, same login rules, same
//! caching rules, switchable, and the session kept alive on the Python side.

use std::collections::HashMap;
use std::convert::Infallible;
use std::io::Read;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ax_db::rusqlite::Connection;
use ax_db::sessions::token_hash;
use ax_server::config::{Config, Limits};
use ax_server::{native, server};
use bytes::Bytes;
use http_body_util::{combinators::BoxBody, BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const KEY: &str = "0123456789abcdef0123456789abcdef";
type B = BoxBody<Bytes, Infallible>;

/// Table layouts straight from the committed snapshot of the Python schema (columns and types; constraints left out so the
/// test can insert only what it needs).
fn create_table(c: &Connection, snapshot: &serde_json::Value, table: &str) {
    let cols: Vec<String> = snapshot[table]
        .as_array()
        .unwrap()
        .iter()
        .map(|col| format!("\"{}\" {}", col["name"].as_str().unwrap(), col["type"].as_str().unwrap()))
        .collect();
    c.execute_batch(&format!("CREATE TABLE \"{table}\" ({});", cols.join(", "))).unwrap();
}

fn far() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() + 86_400.0
}

fn database(with_channels: bool) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let c = Connection::open(&path).unwrap();
    c.pragma_update(None, "journal_mode", "WAL").unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    for t in ["web_sessions", "channels", "photo_library_items", "photo_library_scan_state"] {
        create_table(&c, &snapshot, t);
    }
    c.execute("INSERT INTO web_sessions VALUES (?1,'admin',?2)", (token_hash("tok"), far())).unwrap();
    if with_channels {
        // titles chosen to prove the order is case-insensitive for ASCII only (SQLite's NOCASE does not fold \u{c9}, so \"Zed\" comes before \"\u{c9}mile\", in Python too); one without scan state; one with a non-ASCII name
        for (id, title, user, image) in
            [("-1002", "beta", "b", None), ("-1001", "Alpha", "a", Some("manual-upload:x")), ("-1003", "Émile ☕", "e", None), ("-1004", "Zed", "z", None)]
        {
            c.execute("INSERT INTO channels(telegram_id,title,username,image,updated_at) VALUES (?1,?2,?3,?4,'2025-01-01')", (id, title, user, image))
                .unwrap();
        }
        let mut id = 0;
        for (ch, n) in [("-1001", 3), ("-1002", 1), ("-1003", 2), ("-9999", 2)] {
            for _ in 0..n {
                id += 1;
                c.execute("INSERT INTO photo_library_items(id,channel_id) VALUES (?1,?2)", (id, ch)).unwrap();
            }
        }
        c.execute(
            "INSERT INTO photo_library_scan_state(channel_id,status,last_scan_at,messages_scanned,photos_found,last_error) VALUES ('-1001','COMPLETE','2025-01-02',3,3,'')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO photo_library_scan_state(channel_id,status,last_scan_at,messages_scanned,photos_found,last_error) VALUES ('-1002','FAILED',NULL,0,0,'flood wait')",
            [],
        )
        .unwrap();
    }
    (dir, path)
}

/// The expected body, written out by hand: Python's compact JSON, columns in query order, orphans last.
const EXPECTED: &str = concat!(
    r#"[{"telegram_id":"-1001","title":"Alpha","username":"a","image":"manual-upload:x","updated_at":"2025-01-01","photo_count":3,"photo_scan_status":"COMPLETE","photo_last_scan_at":"2025-01-02","photo_messages_scanned":3,"photo_photos_found":3,"photo_scan_error":""},"#,
    r#"{"telegram_id":"-1002","title":"beta","username":"b","image":null,"updated_at":"2025-01-01","photo_count":1,"photo_scan_status":"FAILED","photo_last_scan_at":null,"photo_messages_scanned":0,"photo_photos_found":0,"photo_scan_error":"flood wait"},"#,
    r#"{"telegram_id":"-1004","title":"Zed","username":"z","image":null,"updated_at":"2025-01-01","photo_count":0,"photo_scan_status":"NEVER","photo_last_scan_at":null,"photo_messages_scanned":0,"photo_photos_found":0,"photo_scan_error":""},"#,
    r#"{"telegram_id":"-1003","title":"Émile ☕","username":"e","image":null,"updated_at":"2025-01-01","photo_count":2,"photo_scan_status":"NEVER","photo_last_scan_at":null,"photo_messages_scanned":0,"photo_photos_found":0,"photo_scan_error":""},"#,
    r#"{"telegram_id":"-9999","photo_count":2,"title":"Unknown channel","username":"","image":"","updated_at":"","photo_scan_status":"UNKNOWN","photo_last_scan_at":null,"photo_messages_scanned":0,"photo_photos_found":2,"photo_scan_error":""}]"#
);

#[derive(Default)]
struct Seen {
    pings: AtomicUsize,
    ping_cookies: Mutex<Vec<String>>,
    ping_peers: Mutex<Vec<String>>,
    /// The ThePornDB token `/internal/provider-keys` gives (empty: none).
    tpdb: Mutex<String>,
    /// The cache folder `/internal/provider-keys` gives (empty: not given).
    cache_dir: Mutex<String>,
}

async fn backend_handler(seen: Arc<Seen>, req: Request<Incoming>) -> Result<Response<B>, Infallible> {
    if req.uri().path() == "/api/app/ping" {
        seen.pings.fetch_add(1, Ordering::SeqCst);
        seen.ping_cookies.lock().unwrap().push(req.headers().get("cookie").and_then(|v| v.to_str().ok()).unwrap_or("").to_string());
        seen.ping_peers.lock().unwrap().push(req.headers().get("x-archive-x-peer").and_then(|v| v.to_str().ok()).unwrap_or("").to_string());
        return Ok(Response::builder().header("content-type", "application/json").body(Full::new(Bytes::from(r#"{"ok":true}"#)).boxed()).unwrap());
    }
    if req.uri().path() == "/internal/provider-keys" {
        let mut body = serde_json::json!({ "tpdb": *seen.tpdb.lock().unwrap() });
        let cache = seen.cache_dir.lock().unwrap().clone();
        if !cache.is_empty() {
            body["user_data_dir"] = serde_json::Value::from(cache.clone());
            body["cache_dir"] = serde_json::Value::from(cache);
        }
        let body = body.to_string();
        return Ok(Response::builder().header("content-type", "application/json").body(Full::new(Bytes::from(body)).boxed()).unwrap());
    }
    Ok(Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(r#"{"from":"python"}"#)).boxed())
        .unwrap())
}

async fn start_backend() -> (SocketAddr, Arc<Seen>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let seen = Arc::new(Seen::default());
    let s2 = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = l.accept().await else { break };
            let seen = s2.clone();
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(s), service_fn(move |r| backend_handler(seen.clone(), r))).await;
            });
        }
    });
    (addr, seen)
}

struct Door {
    addr: SocketAddr,
    db: std::path::PathBuf,
    _keep: Vec<tempfile::TempDir>,
}

async fn start_door(routes: &[&str], with_channels: bool, touch: Duration) -> (Door, Arc<Seen>) {
    start_door_over(routes, with_channels, touch, |_| {}).await
}

/// `start_door` over a database `setup` has filled first: the door's first read connection is opened at start, and the mode's views are
/// only installed on a connection that opens over a set-up database (as the backend always leaves it).
async fn start_door_over(routes: &[&str], with_channels: bool, touch: Duration, setup: impl FnOnce(&Connection)) -> (Door, Arc<Seen>) {
    let (upstream, seen) = start_backend().await;
    let dist = tempfile::tempdir().unwrap();
    std::fs::write(dist.path().join("index.html"), "<html>shell</html>").unwrap();
    let (dbdir, dbpath) = database(with_channels);
    setup(&Connection::open(&dbpath).unwrap());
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
        db: Some(dbpath.clone()),
        native_routes: routes.iter().map(|s| s.to_string()).collect(),
        launch_secret: None,
        session_touch_interval: touch,
        rust_jobs: false,
    });
    tokio::spawn(async move {
        let _ = server::serve(l, cfg, std::future::pending()).await;
    });
    (Door { addr, db: dbpath, _keep: vec![dist, dbdir] }, seen)
}

struct Reply {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn get(addr: SocketAddr, path: &str, extra: &str) -> Reply {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: archive.test\r\nConnection: close\r\n{extra}\r\n").as_bytes()).await.unwrap();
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

const AUTH: &str = "Cookie: session=tok\r\n";

#[tokio::test]
async fn it_answers_exactly_like_python_when_switched_on() {
    let (door, _) = start_door(&["photos_channels"], true, Duration::from_secs(300)).await;
    let r = get(door.addr, "/api/photos/channels", AUTH).await;
    assert_eq!(r.status, 200);
    assert_eq!(String::from_utf8(r.body).unwrap(), EXPECTED);
    assert_eq!(r.headers["x-served-by"], "rust");
    assert_eq!(r.headers["content-type"], "application/json");
    assert_eq!(r.headers["cache-control"], "private, no-cache");
    assert!(r.headers["etag"].starts_with('"') && r.headers["etag"].len() == 10, "{:?}", r.headers["etag"]);
    assert_eq!(r.headers["x-content-type-options"], "nosniff", "the same security headers as every other answer");
}

#[tokio::test]
async fn without_a_live_session_it_is_the_same_401() {
    let (door, _) = start_door(&["photos_channels"], true, Duration::from_secs(300)).await;
    for extra in ["", "Cookie: session=nope\r\n", "Cookie: other=tok\r\n"] {
        let r = get(door.addr, "/api/photos/channels", extra).await;
        assert_eq!(r.status, 401);
        assert_eq!(String::from_utf8(r.body).unwrap(), r#"{"detail":"Authentication required"}"#);
        assert_eq!(r.headers["x-served-by"], "rust");
    }
}

#[tokio::test]
async fn switched_off_it_goes_to_python_as_before() {
    for routes in [&[][..], &["none"][..]] {
        let (door, _) = start_door(routes, true, Duration::from_secs(300)).await;
        let r = get(door.addr, "/api/photos/channels", AUTH).await;
        assert_eq!(String::from_utf8(r.body).unwrap(), r#"{"from":"python"}"#, "routes {routes:?}");
        assert_eq!(r.headers["x-served-by"], "python");
    }
    // other methods and other paths never reach the native route
    let (door, _) = start_door(&["photos_channels"], true, Duration::from_secs(300)).await;
    let r = get(door.addr, "/api/photos/channels/extra", AUTH).await;
    assert_eq!(r.headers["x-served-by"], "python");
}

#[tokio::test]
async fn etag_304_and_gzip_follow_the_pythons_rules() {
    let (door, _) = start_door(&["photos_channels"], true, Duration::from_secs(300)).await;
    let plain = get(door.addr, "/api/photos/channels", AUTH).await;
    // this answer is under 1,024 bytes? make sure the test data is big enough to be compressed
    assert!(plain.body.len() >= 1024, "the test data must be at least 1,024 bytes (got {})", plain.body.len());
    assert!(!plain.headers.contains_key("content-encoding"));
    let etag = plain.headers["etag"].clone();

    let gz = get(door.addr, "/api/photos/channels", &format!("{AUTH}Accept-Encoding: gzip, deflate, br\r\n")).await;
    assert_eq!(gz.headers["content-encoding"], "gzip");
    assert_eq!(gz.headers["vary"], "Accept-Encoding");
    assert_eq!(gz.headers["etag"], etag, "the ETag is of the uncompressed body, as in Python");
    let mut unzipped = String::new();
    flate2::read::GzDecoder::new(&gz.body[..]).read_to_string(&mut unzipped).unwrap();
    assert_eq!(unzipped.as_bytes(), &plain.body[..]);
    assert!(gz.body.len() < plain.body.len());

    let again = get(door.addr, "/api/photos/channels", &format!("{AUTH}If-None-Match: {etag}\r\n")).await;
    assert_eq!(again.status, 304);
    assert!(again.body.is_empty());
    assert_eq!(again.headers["etag"], etag);
    let other = get(door.addr, "/api/photos/channels", &format!("{AUTH}If-None-Match: \"00000000\"\r\n")).await;
    assert_eq!(other.status, 200);
}

#[tokio::test]
async fn an_empty_library_is_an_empty_list() {
    let (door, _) = start_door(&["photos_channels"], false, Duration::from_secs(300)).await;
    let r = get(door.addr, "/api/photos/channels", AUTH).await;
    assert_eq!((r.status, String::from_utf8(r.body).unwrap().as_str()), (200, "[]"));
}

#[tokio::test]
async fn a_session_in_use_here_slides_its_expiry_now_and_then() {
    // the interval is wide enough that a slow runner stays inside it between the first write and the check below
    let (door, seen) = start_door(&["photos_channels"], true, Duration::from_millis(1500)).await;
    let c = Connection::open(&door.db).unwrap();
    let soon = || far() - 86_000.0; // 400 s from now
    let set = |v: f64| c.execute("UPDATE web_sessions SET expires=?1", [v]).unwrap();
    let expires = || -> f64 { c.query_row("SELECT expires FROM web_sessions", [], |r| r.get(0)).unwrap() };
    let month = 29.0 * 24.0 * 3600.0;
    // the write is a spawned task, so wait for it (up to 10 s on a slow runner) instead of a fixed sleep
    let slid = || async {
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while expires() <= soon() + month && std::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        expires() > soon() + month
    };
    set(soon());
    for _ in 0..4 {
        assert_eq!(get(door.addr, "/api/photos/channels", AUTH).await.status, 200);
    }
    assert!(slid().await, "slid to 30 days from now by the front door itself");
    set(soon());
    assert_eq!(get(door.addr, "/api/photos/channels", AUTH).await.status, 200);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(expires() < soon() + 10.0, "inside the interval nothing more is written");
    tokio::time::sleep(Duration::from_millis(1600)).await;
    assert_eq!(get(door.addr, "/api/photos/channels", AUTH).await.status, 200);
    assert!(slid().await, "after the interval it is written again");
    // a refused session writes nothing, and the backend is never asked
    get(door.addr, "/api/photos/channels", "Cookie: session=nope\r\n").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(c.query_row("SELECT COUNT(*) FROM web_sessions", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    assert_eq!(seen.pings.load(Ordering::SeqCst), 0, "Python is no longer pinged to keep it alive");
}

#[tokio::test]
async fn an_unreadable_library_is_a_503_not_a_wrong_answer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let c = Connection::open(&path).unwrap();
    c.execute_batch("CREATE TABLE web_sessions (token_hash TEXT PRIMARY KEY, username TEXT NOT NULL, expires REAL NOT NULL);").unwrap();
    c.execute("INSERT INTO web_sessions VALUES (?1,'admin',?2)", (token_hash("tok"), far())).unwrap();
    let (upstream, _) = start_backend().await;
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
        db: Some(path),
        native_routes: vec!["photos_channels".into()],
        launch_secret: None,
        session_touch_interval: Duration::from_secs(300),
        rust_jobs: false,
    });
    tokio::spawn(async move {
        let _ = server::serve(l, cfg, std::future::pending()).await;
    });
    let r = get(addr, "/api/photos/channels", AUTH).await;
    assert_eq!(r.status, 503);
    assert!(String::from_utf8_lossy(&r.body).contains("could not be read"));
}

#[test]
fn an_unknown_route_name_is_refused_at_start() {
    let proxy = ax_server::proxy::Proxy::new(&Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        upstream: "127.0.0.1:1".parse().unwrap(),
        upstream_plain: true,
        dist: ".".into(),
        cert: None,
        key: None,
        proxy_key: KEY.into(),
        print_ready: false,
        limits: Limits::default(),
        db: None,
        native_routes: vec![],
        launch_secret: None,
        session_touch_interval: Duration::from_secs(300),
        rust_jobs: false,
    });
    let e = native::Native::new(&["nonsense".to_string()], None, proxy, Duration::from_secs(1)).err().unwrap();
    assert!(e.contains("unknown native route") && e.contains("photos_channels"), "{e}");
}

/// One channel of each rating, a video and a photo in each, a performer and a studio of each, and the mode stored the way Python stores it.
fn add_both_modes(db: &std::path::Path, mode: &str) {
    let c = Connection::open(db).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    for t in ["settings", "media", "performers", "studios", "video_performers", "video_studios"] {
        create_table(&c, &snapshot, t);
    }
    c.execute("INSERT INTO settings(key,value) VALUES ('content_mode', ?1)", [format!("\"{mode}\"")]).unwrap();
    for (ch, rating) in [("-501", "sfw"), ("-502", "nsfw")] {
        c.execute("INSERT INTO channels(telegram_id,title,content_rating) VALUES (?1,?1,?2)", (ch, rating)).unwrap();
        c.execute("INSERT INTO media(source_channel,source_message_id) VALUES (?1,7)", [ch]).unwrap();
        c.execute("INSERT INTO photo_library_items(channel_id,message_id) VALUES (?1,8)", [ch]).unwrap();
    }
    for (id, rating) in [(11, "sfw"), (12, "nsfw")] {
        c.execute("INSERT INTO performers(id,name,content_rating) VALUES (?1,'p',?2)", (id, rating)).unwrap();
        c.execute("INSERT INTO studios(id,name,content_rating) VALUES (?1,'s',?2)", (id, rating)).unwrap();
    }
}

async fn send(addr: SocketAddr, head: &str) -> Reply {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(format!("{head}Host: archive.test\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut lines = head.lines();
    let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
    let headers = lines.filter_map(|l| l.split_once(": ")).map(|(k, v)| (k.to_ascii_lowercase(), v.to_string())).collect();
    Reply { status, headers, body: raw[split + 4..].to_vec() }
}

#[tokio::test]
async fn an_item_of_the_other_mode_is_not_found_whatever_the_address() {
    let (door, _) = start_door(&["photos_channels"], false, Duration::from_secs(300)).await;
    add_both_modes(&door.db, "sfw");
    let other = [
        "/stream/-502/7",
        "/hls/-502/7.m3u8",
        "/api/thumb/-502/7",
        "/api/play/progress-x/-502/7",
        "/api/photos/-502/8/preview",
        "/api/channels/-502",
        "/api/channels/%2D502/videos",
        "/api/performers/12",
        "/api/studios/12",
    ];
    for path in other {
        let r = get(door.addr, path, AUTH).await;
        assert_eq!((r.status, r.headers["x-served-by"].as_str()), (404, "rust"), "{path}");
        assert_eq!(String::from_utf8(r.body).unwrap(), r#"{"detail":"Not found"}"#, "{path}");
        assert_eq!(r.headers["x-content-type-options"], "nosniff");
    }
    // the same addresses for this mode's items, items that do not exist, and other paths are Python's to answer
    for path in
        ["/stream/-501/7", "/api/photos/-501/8/preview", "/api/channels/-501", "/api/performers/11", "/api/studios/11", "/stream/-502/99", "/api/performers/99", "/api/library"]
    {
        let r = get(door.addr, path, AUTH).await;
        assert_eq!(r.headers["x-served-by"], "python", "{path}");
    }
    // switching the mode switches which side is hidden, with no restart
    Connection::open(&door.db).unwrap().execute("UPDATE settings SET value='\"nsfw\"' WHERE key='content_mode'", []).unwrap();
    assert_eq!(get(door.addr, "/stream/-502/7", AUTH).await.headers["x-served-by"], "python");
    assert_eq!(get(door.addr, "/stream/-501/7", AUTH).await.status, 404);
}

#[tokio::test]
async fn python_answers_first_where_its_own_checks_come_before_the_content_check() {
    let (door, _) = start_door(&["photos_channels"], false, Duration::from_secs(300)).await;
    add_both_modes(&door.db, "sfw");
    // a cross-site write gets Python's 403, not this 404; a websocket upgrade is passed straight through
    let r = send(door.addr, "POST /api/channels/-502 HTTP/1.1\r\nOrigin: https://evil.test\r\n").await;
    assert_eq!(r.headers["x-served-by"], "python");
    let r = send(door.addr, "GET /stream/-502/7 HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n").await;
    assert_ne!(r.headers.get("x-served-by").map(String::as_str), Some("rust"));
    // a same-site write to a hidden item is the 404
    let r = send(door.addr, "POST /api/channels/-502 HTTP/1.1\r\nOrigin: http://archive.test\r\n").await;
    assert_eq!((r.status, r.headers["x-served-by"].as_str()), (404, "rust"));
}

#[tokio::test]
async fn the_missing_gender_count_covers_both_modes_like_python() {
    let (door, _) = start_door(&["performer_gender_missing"], false, Duration::from_secs(300)).await;
    add_both_modes(&door.db, "sfw");
    let c = Connection::open(&door.db).unwrap();
    for (id, name, gender) in [(21, "A", Some("")), (22, "B", None), (23, " unknown PERFORMER ", Some("")), (24, "C", Some("female"))] {
        c.execute("INSERT INTO performers(id,name,gender,content_rating) VALUES (?1,?2,?3,'sfw')", (id, name, gender)).unwrap();
    }
    // performers 11 (sfw) and 12 (nsfw) from add_both_modes have no gender either: Python counts the whole table
    let r = get(door.addr, "/api/performer-gender/missing", AUTH).await;
    assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"));
    assert_eq!(String::from_utf8(r.body).unwrap(), r#"{"ok":true,"count":4}"#);
    assert_eq!(get(door.addr, "/api/performer-gender/missing", "").await.status, 401);
}

#[tokio::test]
async fn the_library_health_report_lists_only_this_modes_previews() {
    let (door, _) = start_door(&["library_health"], false, Duration::from_secs(300)).await;
    add_both_modes(&door.db, "sfw");
    let files = tempfile::tempdir().unwrap();
    let sheet = files.path().join("sheet.jpg");
    std::fs::write(&sheet, vec![0u8; 5000]).unwrap();
    let frames = files.path().join("frames");
    std::fs::create_dir(&frames).unwrap();
    for i in 0..36 {
        std::fs::write(frames.join(format!("frame_{i}.jpg")), b"x").unwrap();
    }
    let c = Connection::open(&door.db).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    for t in ["thumbnail_cache", "timeline_preview_cache", "performer_image_cache", "studio_image_cache", "jobs"] {
        create_table(&c, &snapshot, t);
    }
    c.execute("INSERT INTO media(source_channel,source_message_id,status) VALUES ('-501',9,'SOURCE_DELETED')", []).unwrap();
    c.execute(
        "INSERT INTO thumbnail_cache(source_channel,video_message_id,data,source,mime,updated_at) VALUES ('-501',7,x'ff','playback-snapshot','image/jpeg','x')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO thumbnail_cache(source_channel,video_message_id,data,source,mime,updated_at) VALUES ('-502',7,x'','playback-snapshot','image/jpeg','x')",
        [],
    )
    .unwrap();
    let nowhere = files.path().join("nowhere.jpg");
    let (s, f, n) = (sheet.to_str().unwrap(), frames.to_str().unwrap(), nowhere.to_str().unwrap());
    for (ch, msg, path, frames_path, count, at) in
        [("-501", 1, s, f, 36, "3"), ("-501", 2, s, "", 0, "2"), ("-501", 3, n, f, 4, "1"), ("-502", 4, "", "", 0, "4"), ("-999", 5, "", "", 0, "5")]
    {
        c.execute(
            "INSERT INTO timeline_preview_cache(source_channel,video_message_id,path,frames_path,frame_count,status,updated_at) VALUES (?1,?2,?3,?4,?5,'READY',?6)",
            (ch, msg, path, frames_path, count, at),
        )
        .unwrap();
    }
    c.execute(
        "INSERT INTO performer_image_cache(performer_id,url,data,updated_at) VALUES (1,'http://x',NULL,'x'),(2,'',NULL,'x'),(3,'http://y',x'01','x')",
        [],
    )
    .unwrap();
    c.execute("INSERT INTO studio_image_cache(studio_id,url,data,updated_at) VALUES (1,'http://x',x'','x')", []).unwrap();

    let read = |r: Reply| -> serde_json::Value {
        assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"));
        let mut v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        let at = v.as_object_mut().unwrap().shift_remove("checked_at").unwrap();
        assert!(at.as_str().unwrap().ends_with("+00:00") && at.as_str().unwrap().len() == 25, "{at}");
        v
    };
    let v = read(get(door.addr, "/api/operations/library-health?limit=100&stale_job_hours=24", AUTH).await);
    let expected = serde_json::json!({
        "schema": 1,
        "summary": {"active_media": 2, "missing_snapshot_cache": 1, "empty_snapshot_blobs": 1, "ready_preview_rows_checked": 3, "missing_preview_files": 2,
                    "artwork_cache_missing_bytes": {"performer_image_cache": 1, "studio_image_cache": 1}, "stale_jobs": 0, "finding_count": 5},
        "findings": [
            {"code": "SNAPSHOT_CACHE_MISSING", "severity": "warning", "count": 1, "message": "Active media items missing an Archive X representative snapshot."},
            {"code": "SNAPSHOT_CACHE_EMPTY", "severity": "error", "count": 1, "message": "Snapshot cache rows exist but contain no image bytes."},
            {"code": "PREVIEW_FILES_MISSING", "severity": "warning", "count": 2, "message": "Ready preview manifest entries have missing or incomplete local files."},
            {"code": "ARTWORK_CACHE_BYTES_MISSING", "severity": "warning", "count": 1, "table": "performer_image_cache", "message": "Artwork cache has a URL but no cached bytes; local artwork recovery may be possible."},
            {"code": "ARTWORK_CACHE_BYTES_MISSING", "severity": "warning", "count": 1, "table": "studio_image_cache", "message": "Artwork cache has a URL but no cached bytes; local artwork recovery may be possible."},
        ],
        "details": {"missing_preview_files": [
            {"channel_id": "-501", "message_id": 2, "sheet_missing": false, "frames_missing_or_incomplete": true, "frame_count_recorded": 0},
            {"channel_id": "-501", "message_id": 3, "sheet_missing": true, "frames_missing_or_incomplete": false, "frame_count_recorded": 4},
        ], "stale_jobs": []},
        "repair_policy": "Only local artwork cache recovery is automatic; no Telegram message/channel is modified.",
    });
    assert_eq!(v, expected);
    assert_eq!(serde_json::to_string(&v).unwrap(), serde_json::to_string(&expected).unwrap(), "keys in Python's order");
    let one = read(get(door.addr, "/api/operations/library-health?limit=1", AUTH).await);
    assert_eq!(one["details"]["missing_preview_files"].as_array().unwrap().len(), 1);
    assert_eq!(one["summary"]["ready_preview_rows_checked"], 3, "limit*5 rows are read");

    // in NSFW the other channel's row and the unknown channel's are listed instead
    c.execute("UPDATE settings SET value='\"nsfw\"' WHERE key='content_mode'", []).unwrap();
    let v = read(get(door.addr, "/api/operations/library-health", AUTH).await);
    let listed: Vec<(String, i64)> = v["details"]["missing_preview_files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["channel_id"].as_str().unwrap().to_string(), p["message_id"].as_i64().unwrap()))
        .collect();
    assert_eq!(listed, vec![("-999".to_string(), 5), ("-502".to_string(), 4)]);

    // what only Python can answer: other spellings of a number, a relative stored path, a stale job (its mode is job_mode.py's reading)
    for q in ["limit=abc", "limit=%2B5", "limit=1&limit=2"] {
        assert_eq!(get(door.addr, &format!("/api/operations/library-health?{q}"), AUTH).await.headers["x-served-by"], "python", "{q}");
    }
    c.execute(
        "INSERT INTO timeline_preview_cache(source_channel,video_message_id,path,status,updated_at) VALUES ('-502',6,'relative/sheet.jpg','READY','9')",
        [],
    )
    .unwrap();
    assert_eq!(get(door.addr, "/api/operations/library-health", AUTH).await.headers["x-served-by"], "python");
    c.execute("DELETE FROM timeline_preview_cache WHERE video_message_id=6", []).unwrap();
    c.execute("INSERT INTO jobs(id,job_type,status,created_at,updated_at) VALUES ('j','X','PAUSED','2020-01-01','2020-01-01')", []).unwrap();
    assert_eq!(get(door.addr, "/api/operations/library-health", AUTH).await.headers["x-served-by"], "python");
    c.execute("UPDATE jobs SET updated_at=datetime('now')", []).unwrap();
    assert_eq!(get(door.addr, "/api/operations/library-health", AUTH).await.headers["x-served-by"], "rust", "a job updated recently is not stale");
}

#[tokio::test]
async fn the_people_page_reads_see_only_this_modes_performers_and_photos() {
    let (door, _) = start_door(&["face_performer_search", "faces_of_photo"], false, Duration::from_secs(300)).await;
    add_both_modes(&door.db, "sfw");
    let c = Connection::open(&door.db).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    for t in ["photo_face_detections", "photo_face_groups"] {
        create_table(&c, &snapshot, t);
    }
    for (id, name, aliases, rating) in [
        (31, "Ava Stone", None, "sfw"),
        (32, "Avalon", Some("Stone Cold"), "sfw"),
        (33, "Zed Stone-Ava", None, "sfw"),
        (34, "Ava Stoner", None, "nsfw"),
        (35, "ava 50%", None, "sfw"),
        (36, "Stone Age", None, "sfw"),
    ] {
        c.execute("INSERT INTO performers(id,name,aliases,content_rating) VALUES (?1,?2,?3,?4)", (id, name, aliases, rating)).unwrap();
    }
    let body = |r: Reply| {
        assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"));
        String::from_utf8(r.body).unwrap()
    };
    // every word somewhere in the name or the aliases, in any order (none starts with the whole query, so by name); the NSFW one hidden in SFW
    assert_eq!(
        body(get(door.addr, "/api/photos/faces/performers?q=stone%20ava", AUTH).await),
        r#"{"ok":true,"items":[{"id":31,"name":"Ava Stone","image_url":"/api/performers/31/image"},{"id":32,"name":"Avalon","image_url":"/api/performers/32/image"},{"id":33,"name":"Zed Stone-Ava","image_url":"/api/performers/33/image"}]}"#
    );
    assert_eq!(
        body(get(door.addr, "/api/photos/faces/performers?q=ava%20st&limit=1", AUTH).await),
        r#"{"ok":true,"items":[{"id":31,"name":"Ava Stone","image_url":"/api/performers/31/image"}]}"#
    );
    assert_eq!(body(get(door.addr, "/api/photos/faces/performers?q=a", AUTH).await), r#"{"ok":true,"items":[]}"#);
    let ids = |b: String| -> Vec<i64> { serde_json::from_str::<serde_json::Value>(&b).unwrap()["items"].as_array().unwrap().iter().map(|i| i["id"].as_i64().unwrap()).collect() };
    assert_eq!(
        ids(body(get(door.addr, "/api/photos/faces/performers?q=STONE", AUTH).await)),
        vec![36, 31, 32, 33],
        "names starting with the query first, then by name"
    );
    assert_eq!(
        body(get(door.addr, "/api/photos/faces/performers?q=50%25", AUTH).await),
        r#"{"ok":true,"items":[{"id":35,"name":"ava 50%","image_url":"/api/performers/35/image"}]}"#
    );
    c.execute("UPDATE settings SET value='\"nsfw\"' WHERE key='content_mode'", []).unwrap();
    assert!(body(get(door.addr, "/api/photos/faces/performers?q=stoner", AUTH).await).contains(r#""id":34"#));
    c.execute("UPDATE settings SET value='\"sfw\"' WHERE key='content_mode'", []).unwrap();
    assert_eq!(body(get(door.addr, "/api/photos/faces/performers?q=stoner", AUTH).await), r#"{"ok":true,"items":[]}"#);

    // faces of one photo: an SFW photo with a named and an unnamed face, an NSFW photo whose faces stay hidden in SFW
    c.execute("INSERT INTO photo_library_items(id,channel_id,message_id) VALUES (501,'-501',20),(502,'-502',20)", []).unwrap();
    c.execute("INSERT INTO photo_face_groups(id,performer_id) VALUES (1,31),(2,NULL),(3,34)", []).unwrap();
    c.execute("INSERT INTO photo_face_detections(id,photo_id,group_id) VALUES (72,501,2),(71,501,1),(73,501,NULL),(81,502,3)", []).unwrap();
    assert_eq!(
        body(get(door.addr, "/api/photos/faces/of-photo?channel_id=-501&message_id=20", AUTH).await),
        concat!(
            r#"{"ok":true,"faces":[{"detection_id":71,"crop_url":"/api/photos/faces/crops/71","group_id":1,"performer_id":31,"performer_name":"Ava Stone"},"#,
            r#"{"detection_id":72,"crop_url":"/api/photos/faces/crops/72","group_id":2,"performer_id":null,"performer_name":""},"#,
            r#"{"detection_id":73,"crop_url":"/api/photos/faces/crops/73","group_id":null,"performer_id":null,"performer_name":""}]}"#
        )
    );
    // the NSFW photo's address is "Not found" in SFW (the content guard); the same photo in NSFW lists its face
    assert_eq!(get(door.addr, "/api/photos/faces/of-photo?channel_id=-502&message_id=20", AUTH).await.status, 200, "the guard reads paths, not queries");
    assert_eq!(body(get(door.addr, "/api/photos/faces/of-photo?channel_id=-502&message_id=20", AUTH).await), r#"{"ok":true,"faces":[]}"#);
    c.execute("UPDATE settings SET value='\"nsfw\"' WHERE key='content_mode'", []).unwrap();
    assert!(body(get(door.addr, "/api/photos/faces/of-photo?channel_id=-502&message_id=20", AUTH).await).contains(r#""performer_name":"Ava Stoner""#));
    let r = get(door.addr, "/api/photos/faces/of-photo?channel_id=-501", AUTH).await;
    assert_eq!((r.status, r.headers["x-served-by"].as_str()), (400, "rust"));
    assert_eq!(String::from_utf8(r.body).unwrap(), r#"{"detail":"A photo (channel_id and message_id) is required"}"#);

    // what only Python can answer
    for path in [
        "/api/photos/faces/performers?q=ab&limit=%2B3",
        "/api/photos/faces/performers?q=,,,",
        "/api/photos/faces/performers?q=ab&q=cd",
        "/api/photos/faces/of-photo?channel_id=-501&message_id=",
        "/api/photos/faces/of-photo?channel_id=-501&message_id=2.0",
    ] {
        assert_eq!(get(door.addr, path, AUTH).await.headers["x-served-by"], "python", "{path}");
    }
    assert_eq!(get(door.addr, "/api/photos/faces/performers?q=ava", "").await.status, 401);
}

#[tokio::test]
async fn career_counts_come_from_the_saved_provider_data_and_python_asks_theporndb() {
    let (door, seen) = start_door(&["performer_career_counts", "studio_career_counts"], false, Duration::from_secs(300)).await;
    add_both_modes(&door.db, "sfw");
    let c = Connection::open(&door.db).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    create_table(&c, &snapshot, "entity_metadata");
    c.execute(
        "INSERT INTO performers(id,name,provider_ids,content_rating) VALUES (21,'Ava',NULL,'sfw'),(22,' unknown Performer ',NULL,'sfw'),(23,'Linked','{\"tpdb\":\"abc\"}','sfw')",
        [],
    )
    .unwrap();
    c.execute("INSERT INTO studios(id,name,content_rating) VALUES (21,'Films','sfw')", []).unwrap();
    let meta = |kind: &str, id: i64, provider: &str, pid: &str, normalized: &str| {
        c.execute(
            "INSERT INTO entity_metadata(entity_type,entity_id,provider,provider_id,normalized,fetched_at,updated_at) VALUES (?1,?2,?3,?4,?5,'','')",
            (kind, id, provider, pid, normalized),
        )
        .unwrap();
    };
    meta("performer", 21, "stashdb", "s1", r#"{"details":{"scene_count":"1,204"}}"#);
    meta("performer", 21, "tpdb", "", r#"{"scenes_count":88.0}"#);
    meta("performer", 22, "stashdb", "s2", r#"{"scene_count":5}"#);
    meta("performer", 23, "theporndb", "", "{}");
    meta("performer", 12, "stashdb", "s3", r#"{"scene_count":5}"#);
    meta("studio", 21, "stashdb", "s4", r#"{"scene_count":5}"#);
    meta("studio", 21, "ThePornDB", "site-9", r#"{"details":{}}"#);
    let body = |r: Reply| {
        assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"));
        String::from_utf8(r.body).unwrap()
    };
    assert_eq!(
        body(get(door.addr, "/api/performers/21/career-counts", AUTH).await),
        r#"{"entity_type":"performer","career_counts":[{"provider":"StashDB","count":1204},{"provider":"ThePornDB","count":88}]}"#
    );
    assert_eq!(body(get(door.addr, "/api/performers/22/career-counts", AUTH).await), r#"{"entity_type":"performer","career_counts":[]}"#);
    // no token: Python would not ask ThePornDB either; StashDB's count is for performers only
    assert_eq!(body(get(door.addr, "/api/performers/23/career-counts", AUTH).await), r#"{"entity_type":"performer","career_counts":[]}"#);
    assert_eq!(body(get(door.addr, "/api/studios/21/career-counts", AUTH).await), r#"{"entity_type":"studio","career_counts":[]}"#);
    // with a token, the linked ones are Python's (it asks ThePornDB); one with a saved count is still answered here
    *seen.tpdb.lock().unwrap() = "token".into();
    for path in ["/api/performers/23/career-counts", "/api/studios/21/career-counts"] {
        assert_eq!(get(door.addr, path, AUTH).await.headers["x-served-by"], "python", "{path}");
    }
    assert!(body(get(door.addr, "/api/performers/21/career-counts", AUTH).await).contains("ThePornDB"));
    // not found, the other mode's, a bad id, odd spellings
    let r = get(door.addr, "/api/performers/99/career-counts", AUTH).await;
    assert_eq!((r.status, String::from_utf8(r.body).unwrap()), (404, r#"{"detail":"Performer not found"}"#.to_string()));
    let r = get(door.addr, "/api/studios/99/career-counts", AUTH).await;
    assert_eq!((r.status, String::from_utf8(r.body).unwrap()), (404, r#"{"detail":"Studio not found"}"#.to_string()));
    assert_eq!(get(door.addr, "/api/performers/12/career-counts", AUTH).await.status, 404, "an NSFW performer in SFW");
    let r = get(door.addr, "/api/performers/0/career-counts", AUTH).await;
    assert_eq!((r.status, String::from_utf8(r.body).unwrap()), (400, r#"{"detail":"Invalid entity"}"#.to_string()));
    assert_eq!(get(door.addr, "/api/performers/%2B21/career-counts", AUTH).await.headers["x-served-by"], "python");
    c.execute("UPDATE settings SET value='\"nsfw\"' WHERE key='content_mode'", []).unwrap();
    assert_eq!(
        body(get(door.addr, "/api/performers/12/career-counts", AUTH).await),
        r#"{"entity_type":"performer","career_counts":[{"provider":"StashDB","count":5}]}"#
    );
    assert_eq!(get(door.addr, "/api/performers/21/career-counts", AUTH).await.status, 404, "an SFW performer in NSFW");
    assert_eq!(get(door.addr, "/api/performers/12/career-counts", "").await.status, 401);
}

#[tokio::test]
async fn metadata_provenance_lists_only_this_modes_videos() {
    let (door, _) = start_door(&["metadata_provenance"], false, Duration::from_secs(300)).await;
    add_both_modes(&door.db, "sfw");
    let c = Connection::open(&door.db).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    create_table(&c, &snapshot, "provider_field_sources");
    // media 1 is on the SFW channel, media 2 on the NSFW one (add_both_modes; create_table makes no primary key, so the ids are given here)
    c.execute("UPDATE media SET id=CASE source_channel WHEN '-501' THEN 1 ELSE 2 END", []).unwrap();
    for (mid, field, provider, record, confidence) in
        [(1, "title", "tpdb", "t-1", 1.0), (1, "date", "stashdb", "s-1", 0.75), (1, "date", "tpdb", "t-1", 0.5), (2, "title", "tpdb", "t-2", 1.0)]
    {
        c.execute(
            "INSERT INTO provider_field_sources(media_id,field,provider,provider_record_id,value_hash,confidence,is_effective,updated_at) VALUES (?1,?2,?3,?4,'h',?5,1,'2026-01-01')",
            (mid, field, provider, record, confidence),
        )
        .unwrap();
    }
    let body = |r: Reply| {
        assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"));
        String::from_utf8(r.body).unwrap()
    };
    assert_eq!(
        body(get(door.addr, "/api/metadata/provenance/1", AUTH).await),
        concat!(
            r#"[{"media_id":1,"field":"date","provider":"stashdb","provider_record_id":"s-1","value_hash":"h","confidence":0.75,"is_effective":1,"updated_at":"2026-01-01"},"#,
            r#"{"media_id":1,"field":"date","provider":"tpdb","provider_record_id":"t-1","value_hash":"h","confidence":0.5,"is_effective":1,"updated_at":"2026-01-01"},"#,
            r#"{"media_id":1,"field":"title","provider":"tpdb","provider_record_id":"t-1","value_hash":"h","confidence":1.0,"is_effective":1,"updated_at":"2026-01-01"}]"#
        )
    );
    assert_eq!(body(get(door.addr, "/api/metadata/provenance/2", AUTH).await), "[]", "the NSFW video's provider ids are not shown in SFW");
    assert_eq!(body(get(door.addr, "/api/metadata/provenance/-5", AUTH).await), "[]");
    c.execute("UPDATE settings SET value='\"nsfw\"' WHERE key='content_mode'", []).unwrap();
    assert!(body(get(door.addr, "/api/metadata/provenance/2", AUTH).await).contains("t-2"));
    assert_eq!(body(get(door.addr, "/api/metadata/provenance/1", AUTH).await), "[]");
    // a float Python writes with an exponent, odd id spellings: Python's
    c.execute("UPDATE provider_field_sources SET confidence=1e-05 WHERE media_id=2", []).unwrap();
    for path in ["/api/metadata/provenance/2", "/api/metadata/provenance/%2B2", "/api/metadata/provenance/x"] {
        assert_eq!(get(door.addr, path, AUTH).await.headers["x-served-by"], "python", "{path}");
    }
    assert_eq!(get(door.addr, "/api/metadata/provenance/1", "").await.status, 401);
}

#[tokio::test]
async fn recommendations_share_a_name_and_stay_in_this_mode() {
    use serde_json::json;
    let (door, _) = start_door(&["media_recommendations"], false, Duration::from_secs(300)).await;
    add_both_modes(&door.db, "sfw");
    let c = Connection::open(&door.db).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    create_table(&c, &snapshot, "tags");
    create_table(&c, &snapshot, "video_tags");
    c.execute_batch("CREATE VIEW archive_x_published_media AS SELECT * FROM media;").unwrap();
    // media 1 SFW and 2 NSFW (add_both_modes); 3, 4, 6 SFW and 5 NSFW
    c.execute("UPDATE media SET id=CASE source_channel WHEN '-501' THEN 1 ELSE 2 END", []).unwrap();
    for (id, ch, msg, title, filename, thumb, date) in [
        (3, "-501", 30, "Third", "c.mp4", None, "2026-03-01"),
        (4, "-501", 40, "", "d.mp4", Some(41), "2026-04-01"),
        (5, "-502", 50, "Adult", "e.mp4", None, "2026-05-01"),
        (6, "-501", 60, "", "", None, "2026-02-01"),
        (7, "-501", 70, "Alone", "g.mp4", None, "2026-01-01"),
    ] {
        c.execute(
            "INSERT INTO media(id,source_channel,source_message_id,title,filename,thumbnail_message_id,upload_date) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            (id, ch, msg, title, filename, thumb, date),
        )
        .unwrap();
    }
    c.execute("UPDATE performers SET name=CASE id WHEN 11 THEN 'Sunny' ELSE 'Night' END", []).unwrap();
    c.execute("INSERT INTO studios(id,name,content_rating) VALUES (21,'Films, Inc','sfw')", []).unwrap();
    c.execute("INSERT INTO tags(id,name,content_rating) VALUES (31,'Drama','sfw')", []).unwrap();
    // 1 shares performer 11 with 3 and 5, studio 21 with 4, tag 31 with 6; 5 also has the NSFW performer 12, which 2 has too; 7 shares nothing
    for (video, performer) in [(1, 11), (3, 11), (5, 11), (5, 12), (2, 12)] {
        c.execute("INSERT INTO video_performers(video_id,performer_id) VALUES (?1,?2)", (video, performer)).unwrap();
    }
    for (video, studio) in [(1, 21), (4, 21)] {
        c.execute("INSERT INTO video_studios(video_id,studio_id) VALUES (?1,?2)", (video, studio)).unwrap();
    }
    for (video, tag) in [(1, 31), (6, 31)] {
        c.execute("INSERT INTO video_tags(video_id,tag_id) VALUES (?1,?2)", (video, tag)).unwrap();
    }
    let items = |r: Reply| -> Vec<serde_json::Value> {
        assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"));
        let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        v["items"].as_array().unwrap().clone()
    };
    let got = items(get(door.addr, "/api/media/1/recommendations", AUTH).await);
    // newest first; the NSFW video 5 is hidden in SFW; id is the message number and the names are lists
    let brief: Vec<_> = got.iter().map(|d| (d["id"].clone(), d["name"].clone(), d["thumbnail_id"].clone(), d["studio"].clone())).collect();
    assert_eq!(
        brief,
        vec![(json!(40), json!("d.mp4"), json!(41), json!("Films")), (json!(30), json!("Third"), json!(30), json!("")), (json!(60), json!("video 60"), json!(60), json!("")),]
    );
    assert_eq!(got[0]["studios"], json!(["Films", " Inc"]), "GROUP_CONCAT's text split on commas, as Python does");
    assert_eq!((got[1]["performers"].clone(), got[2]["tags"].clone(), got[0]["_cid"].clone()), (json!(["Sunny"]), json!(["Drama"]), json!("-501")));
    let keys: Vec<&str> = got[0].as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys[0], "id", "m.* first, with id overwritten in place");
    assert_eq!(&keys[keys.len() - 7..], ["performers", "studios", "tags", "studio", "_cid", "name", "thumbnail_id"]);
    // the NSFW video is "Media not found" in SFW; a video sharing nothing has none; a missing one is Python's 404
    let r = get(door.addr, "/api/media/2/recommendations", AUTH).await;
    assert_eq!((r.status, String::from_utf8(r.body).unwrap()), (404, r#"{"detail":"Media not found"}"#.to_string()));
    assert_eq!(get(door.addr, "/api/media/999/recommendations", AUTH).await.status, 404);
    assert_eq!(items(get(door.addr, "/api/media/7/recommendations", AUTH).await), Vec::<serde_json::Value>::new());
    c.execute("UPDATE settings SET value='\"nsfw\"' WHERE key='content_mode'", []).unwrap();
    assert_eq!(get(door.addr, "/api/media/3/recommendations", AUTH).await.status, 404, "an SFW video in NSFW");
    let got = items(get(door.addr, "/api/media/2/recommendations", AUTH).await);
    assert_eq!(got.iter().map(|d| d["id"].clone()).collect::<Vec<_>>(), vec![json!(50)], "in NSFW only the NSFW video shares performer 12");
    assert_eq!(got[0]["performers"], json!(["Night"]), "5 has performers 11 and 12; the SFW one's name is hidden in NSFW");
    // a message number that is not an integer, odd spellings: Python's
    c.execute("UPDATE media SET source_message_id='m50' WHERE id=5", []).unwrap();
    for path in ["/api/media/2/recommendations", "/api/media/%2B2/recommendations"] {
        assert_eq!(get(door.addr, path, AUTH).await.headers["x-served-by"], "python", "{path}");
    }
    assert_eq!(get(door.addr, "/api/media/2/recommendations", "").await.status, 401);
}

#[tokio::test]
async fn similar_performers_are_ranked_like_python_and_stay_in_this_mode() {
    use serde_json::json;
    let (door, _) = start_door(&["performer_similar"], false, Duration::from_secs(300)).await;
    add_both_modes(&door.db, "sfw");
    let c = Connection::open(&door.db).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    create_table(&c, &snapshot, "entity_metadata");
    create_table(&c, &snapshot, "local_video_performers");
    c.execute_batch("CREATE VIEW archive_x_library_media AS SELECT * FROM media;").unwrap();
    // media 1 is SFW, 2 NSFW (add_both_modes; ids given here as create_table makes no primary key)
    c.execute("UPDATE media SET id=CASE source_channel WHEN '-501' THEN 1 ELSE 2 END", []).unwrap();
    for (id, name, gender, rating) in [
        (21, "Ava", "Female", "sfw"),
        (22, "Bea", "female", "sfw"),
        (23, "Cid", "male", "sfw"),
        (24, "Dee", "", "sfw"),
        (25, "Eve", "female", "sfw"),
        (26, "Fay", "nonbinary", "sfw"),
        (31, "Nia", "female", "nsfw"),
        (32, "Ola", "f", "nsfw"),
    ] {
        c.execute("INSERT INTO performers(id,name,gender,content_rating) VALUES (?1,?2,?3,?4)", (id, name, gender, rating)).unwrap();
    }
    // Eve has no video, so she is never a candidate; Dee comes in through a local link
    for (video, performer) in [(1, 21), (1, 22), (1, 23), (2, 31), (2, 32)] {
        c.execute("INSERT INTO video_performers(video_id,performer_id) VALUES (?1,?2)", (video, performer)).unwrap();
    }
    c.execute("INSERT INTO local_video_performers(video_id,performer_id) VALUES (1,24)", []).unwrap();
    let meta = |id: i64, provider: &str, normalized: &str| {
        c.execute(
            "INSERT INTO entity_metadata(entity_type,entity_id,provider,provider_id,normalized,fetched_at,updated_at) VALUES ('performer',?1,?2,'x',?3,'','')",
            (id, provider, normalized),
        )
        .unwrap();
    };
    meta(21, "stashdb", r#"{"details":{"gender":"Female","country":"Italy","age":"30","hair_color":"Blonde","ethnicity":"Caucasian"}}"#);
    meta(22, "stashdb", r#"{"country":"Italy","hairColor":"blonde","ethnicity":"Caucasian","age":"31"}"#);
    meta(24, "tpdb", r#"{"gender":"female","country":"France","hair_color":"Blonde Hair"}"#);
    meta(25, "stashdb", r#"{"country":"Italy","age":"30"}"#);
    meta(31, "stashdb", r#"{"country":"Italy","age":"30"}"#);
    meta(32, "stashdb", r#"{"country":"Italy"}"#);
    let answer = |r: Reply| -> serde_json::Value {
        assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"));
        serde_json::from_slice(&r.body).unwrap()
    };
    let got = answer(get(door.addr, "/api/performers/21/similar", AUTH).await);
    assert_eq!((got["gender"].clone(), got["performer"]["name"].clone()), (json!("female"), json!("Ava")));
    assert_eq!(got["algorithm"], "same-gender-country-age-ethnicity-hair-breast-cup-v2");
    let items = got["items"].as_array().unwrap();
    // performer_similarity.py on the same details: Bea 0.9821428571428572 (coverage 1.0), Dee 0.625 (coverage 0.5)
    let brief: Vec<_> = items
        .iter()
        .map(|d| (d["id"].clone(), d["gender"].clone(), d["similarity_score"].clone(), d["metadata_coverage"].clone(), d["video_count"].clone()))
        .collect();
    assert_eq!(
        brief,
        vec![(json!(22), json!("female"), json!(0.982), json!(1.0), json!(1)), (json!(24), json!("female"), json!(0.625), json!(0.5), json!(1))]
    );
    assert_eq!(items[0]["matched_fields"], json!(["Gender", "Country", "Age", "Ethnicity", "Hair color"]));
    assert_eq!(
        (items[1]["matched_fields"].clone(), items[1]["compared_fields"].clone()),
        (json!(["Gender", "Hair color"]), json!(["Gender", "Country", "Hair color"]))
    );
    assert_eq!((items[1]["matched_detail_count"].clone(), items[1]["compared_detail_count"].clone()), (json!(1), json!(2)));
    let keys: Vec<&str> = items[0].as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys[0], "id");
    assert_eq!(
        &keys[keys.len() - 7..],
        ["video_count", "similarity_score", "matched_detail_count", "compared_detail_count", "metadata_coverage", "matched_fields", "compared_fields"]
    );
    let limited = answer(get(door.addr, "/api/performers/21/similar?limit=1", AUTH).await);
    assert_eq!(limited["items"].as_array().unwrap().len(), 1);
    for q in ["limit=0", "limit=abc", "limit=-5"] {
        assert_eq!(
            answer(get(door.addr, &format!("/api/performers/21/similar?{q}"), AUTH).await)["items"].as_array().unwrap().len(),
            if q == "limit=abc" { 2 } else { 1 },
            "{q}"
        );
    }
    // a male target has no female candidates; an unusable gender is Python's early answer
    assert_eq!(answer(get(door.addr, "/api/performers/23/similar", AUTH).await)["items"], json!([]));
    let r = answer(get(door.addr, "/api/performers/26/similar", AUTH).await);
    assert_eq!((r["reason"].clone(), r["items"].clone(), r.get("gender").is_none()), (json!("gender_required"), json!([]), true));
    // missing, the other mode's
    let r = get(door.addr, "/api/performers/999/similar", AUTH).await;
    assert_eq!((r.status, String::from_utf8(r.body).unwrap()), (404, r#"{"detail":"Performer not found"}"#.to_string()));
    assert_eq!(get(door.addr, "/api/performers/31/similar", AUTH).await.status, 404, "an NSFW performer in SFW");
    c.execute("UPDATE settings SET value='\"nsfw\"' WHERE key='content_mode'", []).unwrap();
    let got = answer(get(door.addr, "/api/performers/31/similar", AUTH).await);
    assert_eq!(
        got["items"].as_array().unwrap().iter().map(|d| d["id"].clone()).collect::<Vec<_>>(),
        vec![json!(32)],
        "the SFW Ava and Bea are not candidates in NSFW"
    );
    assert_eq!(get(door.addr, "/api/performers/21/similar", AUTH).await.status, 404, "an SFW performer in NSFW");
    // what Python reads its own way: an int() spelling, a non-ASCII name to fold, a float in the details, a provider row that is not JSON text
    assert_eq!(get(door.addr, "/api/performers/31/similar?limit=1_0", AUTH).await.headers["x-served-by"], "python");
    c.execute("UPDATE performers SET name='Ωla' WHERE id=32", []).unwrap();
    assert_eq!(get(door.addr, "/api/performers/31/similar", AUTH).await.headers["x-served-by"], "python");
    c.execute("UPDATE performers SET name='Ola' WHERE id=32", []).unwrap();
    c.execute(r#"UPDATE entity_metadata SET normalized='{"country":"Italy","age":30.5}' WHERE entity_id=32"#, []).unwrap();
    assert_eq!(get(door.addr, "/api/performers/31/similar", AUTH).await.headers["x-served-by"], "python");
    c.execute("UPDATE entity_metadata SET normalized=X'7B7D' WHERE entity_id=32", []).unwrap();
    assert_eq!(get(door.addr, "/api/performers/31/similar", AUTH).await.headers["x-served-by"], "python");
    c.execute("UPDATE entity_metadata SET normalized='not json' WHERE entity_id=32", []).unwrap();
    assert_eq!(get(door.addr, "/api/performers/31/similar", AUTH).await.headers["x-served-by"], "python", "text serde_json refuses");
    // two rows of one provider for one performer come in no set order, so which wins is Python's to say
    c.execute(r#"UPDATE entity_metadata SET normalized='{"country":"Italy"}' WHERE entity_id=32"#, []).unwrap();
    assert_eq!(answer(get(door.addr, "/api/performers/31/similar", AUTH).await)["items"].as_array().unwrap().len(), 1);
    meta(32, "StashDB ", r#"{"country":"Spain"}"#);
    assert_eq!(get(door.addr, "/api/performers/31/similar", AUTH).await.headers["x-served-by"], "python", "a second StashDB row");
    assert_eq!(get(door.addr, "/api/performers/31/similar", "").await.status, 401);
}

#[tokio::test]
async fn the_duplicate_review_groups_saved_identities_of_this_mode_only() {
    use serde_json::json;
    let (door, _) = start_door(&["duplicates_all"], false, Duration::from_secs(300)).await;
    add_both_modes(&door.db, "sfw");
    let c = Connection::open(&door.db).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    for t in ["telegram_document_locations", "telegram_document_registry", "telegram_channel_registry_state"] {
        create_table(&c, &snapshot, t);
    }
    let answer = |r: Reply| -> serde_json::Value {
        assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"));
        serde_json::from_slice(&r.body).unwrap()
    };
    // one video a mode, no shared identity yet
    let got = answer(get(door.addr, "/api/channel-maintenance/duplicates/all", AUTH).await);
    assert_eq!((got["indexed_video_count"].clone(), got["groups"].clone(), got["inventory_complete"].clone()), (json!(1), json!([]), json!(false)));
    assert_eq!(
        got["warning"],
        "Only saved indexed videos are included. 1 of 1 indexed channel(s) do not have a recorded complete scan; newer or unindexed posts may be missing."
    );
    // SFW: 2 and 3 share an OSHASH and size, 4, 5 and 9 a document id (5's thumbnail from the registry); the NSFW 6 has the same OSHASH and
    // size and the NSFW 7 the same document id; 8 is deleted
    c.execute("DELETE FROM media", []).unwrap();
    for (id, ch, msg, title, size, hash, status, thumb) in [
        (2, "-501", 20, "Two", 900, Some("abcdef0123456789"), "ACTIVE", Some(21)),
        (3, "-501", 30, "", 900, Some(" ABCDEF0123456789 "), "ACTIVE", None),
        (4, "-501", 40, "Four", 100, None, "ACTIVE", None),
        (5, "-501", 50, "Five", 200, None, "ACTIVE", None),
        (6, "-502", 60, "Six", 900, Some("abcdef0123456789"), "ACTIVE", None),
        (7, "-502", 70, "Seven", 300, None, "ACTIVE", None),
        (8, "-501", 80, "Gone", 900, Some("abcdef0123456789"), "source_deleted", None),
        (9, "-501", 90, "Nine", 400, None, "ACTIVE", None),
    ] {
        c.execute(
            "INSERT INTO media(id,source_channel,source_message_id,title,filename,size,oshash,status,thumbnail_message_id,duration,fps) VALUES (?1,?2,?3,?4,'f.mp4',?5,?6,?7,?8,61.5,0)",
            (id, ch, msg, title, size, hash, status, thumb),
        )
        .unwrap();
    }
    c.execute("INSERT INTO telegram_document_registry(registry_key,document_id) VALUES ('k','D9')", []).unwrap();
    for (ch, msg, thumb) in [("-501", 40, None), ("-501", 50, Some(55)), ("-502", 70, None), ("-501", 90, None)] {
        c.execute("INSERT INTO telegram_document_locations(channel_id,message_id,registry_key,thumbnail_message_id) VALUES (?1,?2,'k',?3)", (ch, msg, thumb))
            .unwrap();
    }
    c.execute("INSERT INTO telegram_channel_registry_state(channel_id,last_scan_at,last_scan_status) VALUES (' -501','2026-01-02',' complete ')", [])
        .unwrap();
    let got = answer(get(door.addr, "/api/channel-maintenance/duplicates/all", AUTH).await);
    assert_eq!(
        (got["indexed_video_count"].clone(), got["complete_channel_count"].clone(), got["inventory_complete"].clone(), got["last_scan_at"].clone()),
        (json!(5), json!(1), json!(true), json!("2026-01-02"))
    );
    assert_eq!(got["warning"], "This local review uses saved identities only; no Telegram messages were changed.");
    assert_eq!((got["duplicate_group_count"].clone(), got["duplicate_video_count"].clone()), (json!(2), json!(5)));
    let groups = got["groups"].as_array().unwrap();
    assert_eq!(
        groups.iter().map(|g| (g["group_id"].clone(), g["proof"].clone(), g["fingerprint"].clone())).collect::<Vec<_>>(),
        vec![
            (json!("-501:40|-501:50|-501:90"), json!(["Same Telegram document ID"]), json!("")),
            (json!("-501:20|-501:30"), json!(["Matching OSHASH content fingerprint"]), json!("abcdef0123456789")),
        ],
        "the larger group first, then by its first video"
    );
    assert_eq!(
        groups[1]["candidates"][1],
        json!({"media_id":3,"channel_id":"-501","channel_title":"-501","message_id":30,"title":"f.mp4","filename":"f.mp4","size":900,"duration":61.5,
               "width":0,"height":0,"bitrate":0,"fps":0.0,"codec":"","upload_date":"","thumbnail_message_id":null,"document_id":null,"oshash":"abcdef0123456789"})
    );
    assert_eq!((groups[0]["candidates"][1]["thumbnail_message_id"].clone(), groups[0]["candidates"][1]["document_id"].clone()), (json!(55), json!("D9")));
    let keys: Vec<&str> = got.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys[..3], ["ok", "scope", "channel_title"]);
    // NSFW: 6 and 7 have no partner of their own mode
    c.execute("UPDATE settings SET value='\"nsfw\"' WHERE key='content_mode'", []).unwrap();
    let got = answer(get(door.addr, "/api/channel-maintenance/duplicates/all", AUTH).await);
    assert_eq!((got["indexed_video_count"].clone(), got["groups"].clone()), (json!(2), json!([])), "the SFW partners stay hidden in NSFW");
    c.execute("UPDATE settings SET value='\"sfw\"' WHERE key='content_mode'", []).unwrap();
    // what Python reads its own way: a group with two OSHASHes (its pick follows the string hash), a size int() refuses, a float written with
    // an exponent, two scan rows for one channel
    let addr = door.addr;
    let python = |why: &'static str| async move {
        assert_eq!(get(addr, "/api/channel-maintenance/duplicates/all", AUTH).await.headers["x-served-by"], "python", "{why}");
    };
    c.execute("UPDATE media SET oshash='1111111111111111', size=200 WHERE id=4", []).unwrap();
    c.execute("UPDATE media SET oshash='2222222222222222', size=200 WHERE id=5", []).unwrap();
    python("two OSHASHes in one group").await;
    c.execute("UPDATE media SET oshash=NULL WHERE id IN (4,5)", []).unwrap();
    c.execute("UPDATE media SET size='9 MB' WHERE id=2", []).unwrap();
    python("a size int() refuses").await;
    c.execute("UPDATE media SET size=900, duration=1e-05 WHERE id=2", []).unwrap();
    python("an exponent float").await;
    c.execute("UPDATE media SET duration=61.5 WHERE id=2", []).unwrap();
    c.execute("INSERT INTO telegram_channel_registry_state(channel_id,last_scan_at,last_scan_status) VALUES ('-501','2026-01-03','OK')", [])
        .unwrap();
    python("two scan rows for one channel").await;
    assert_eq!(get(door.addr, "/api/channel-maintenance/duplicates/all", "").await.status, 401);
}

#[tokio::test]
async fn the_performer_duplicate_review_is_pythons_and_keeps_to_this_mode() {
    use serde_json::json;
    let (door, _) = start_door(&["performer_duplicate_audit"], false, Duration::from_secs(300)).await;
    add_both_modes(&door.db, "sfw");
    let c = Connection::open(&door.db).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    create_table(&c, &snapshot, "entity_metadata");
    create_table(&c, &snapshot, "local_video_performers");
    // media 1 and 3 SFW, 2 NSFW (create_table makes no primary key, so the ids are set here)
    c.execute("UPDATE media SET id=CASE source_channel WHEN '-501' THEN 1 ELSE 2 END", []).unwrap();
    c.execute("INSERT INTO media(id,source_channel,source_message_id) VALUES (3,'-501',9)", []).unwrap();
    // the same rows as the Python run that gave EXPECTED (performer_duplicate_audit.audit_performer_duplicates), plus the NSFW 31 and 32:
    // an adult namesake of Ava and a third spelling of Nina, which SFW must never see or pair. 24 has more provider ids than 23 but fewer
    // videos (videos order first); Sandra and Sandro are 0.818 alike, under the 0.84 of a suggestion
    for (id, name, aliases, ids, image, locked, rating) in [
        (21, "Ava Stone", Some(r#"["Ava S", "Ava  S", 7, null]"#), Some(r#"{"stashdb": "a1"}"#), Some("x.jpg"), Some(1), "sfw"),
        (22, "ava-stone", None, None, Some("  "), Some(0), "sfw"),
        (23, "Mia Rivera", None, Some(r#"{"StashDB": ["m1"], "tpdb": []}"#), None, None, "sfw"),
        (24, "M. Rivera", None, Some(r#"{"stashdb": "m1", "iafd": ["r-9", " "]}"#), None, None, "sfw"),
        (25, "Priya Raman", None, Some(r#"{"tpdb": "p1"}"#), None, None, "sfw"),
        (26, "Priya R", Some(r#"["Priya Raman"]"#), Some(r#"{"TPDB": ["p2"]}"#), None, None, "sfw"),
        (27, "Nina Volkov", None, None, None, None, "sfw"),
        (28, "Nina Volkova", None, None, None, None, "sfw"),
        (29, "Ava.Stone.1080p", None, None, None, None, "sfw"),
        (30, "Sandra Klein", None, None, None, None, "sfw"),
        (33, "Sandro Kleen", None, None, None, None, "sfw"),
        (31, "AVA STONE!", None, Some(r#"{"stashdb": "a1"}"#), None, None, "nsfw"),
        (32, "Nina Volkovaa", None, None, None, None, "nsfw"),
    ] {
        c.execute(
            "INSERT INTO performers(id,name,aliases,provider_ids,image,name_locked,content_rating) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            (id, name, aliases, ids, image, locked, rating),
        )
        .unwrap();
    }
    for (video, performer) in [(1, 23), (1, 21), (3, 21), (2, 31), (2, 32)] {
        c.execute("INSERT INTO video_performers(video_id,performer_id) VALUES (?1,?2)", (video, performer)).unwrap();
    }
    c.execute("INSERT INTO local_video_performers(video_id,performer_id) VALUES (1,21)", []).unwrap();
    for (id, provider, pid) in [(27, " StashDB ", "n1"), (28, "tpdb", "n2"), (32, "stashdb", "n1")] {
        c.execute(
            "INSERT INTO entity_metadata(entity_type,entity_id,provider,provider_id,fetched_at,updated_at) VALUES ('performer',?1,?2,?3,'','')",
            (id, provider, pid),
        )
        .unwrap();
    }
    c.execute("INSERT INTO entity_metadata(entity_type,entity_id,provider,provider_id,fetched_at,updated_at) VALUES ('performer',25,'tpdb',5,'','')", [])
        .unwrap();
    const EXPECTED: &str = r#"{"ok":true,"performer_count":12,"group_count":5,"strong_merge_groups":1,"candidate_merge_groups":1,"review_groups":1,"suggestion_groups":1,"suggestion_groups_returned":1,"junk_fragment_groups":1,"unmatched_performer_count":3,"suggestions_truncated":false,"groups":[{"kind":"strong_merge","title":"Same canonical name and compatible provider IDs","recommended_treatment":"Eligible for automatic high-confidence cleanup","reason":"The canonical names match after case, punctuation, spacing and diacritic normalization; no conflicting provider identity was found.","performers":[{"id":21,"name":"Ava Stone","aliases":["7","Ava S"],"provider_ids":{"stashdb":["a1"]},"video_count":2,"has_image":true,"name_locked":true},{"id":22,"name":"ava-stone","aliases":[],"provider_ids":{},"video_count":0,"has_image":false,"name_locked":false}],"pair_evidence":1,"auto_merge_eligible":true,"contains_unknown_performer":false,"evidence_types":["canonical_name"]},{"kind":"candidate_merge","title":"Shared alias or provider identity","recommended_treatment":"Eligible for automatic high-confidence cleanup","reason":"The names differ, but at least one namespaced provider ID is identical and no provider-ID conflict was found.","performers":[{"id":23,"name":"Mia Rivera","aliases":[],"provider_ids":{"stashdb":["m1"]},"video_count":1,"has_image":false,"name_locked":false},{"id":24,"name":"M. Rivera","aliases":[],"provider_ids":{"iafd":["r-9"],"stashdb":["m1"]},"video_count":0,"has_image":false,"name_locked":false}],"pair_evidence":1,"auto_merge_eligible":true,"contains_unknown_performer":false,"evidence_types":["provider_id"]},{"kind":"review","title":"Identity evidence conflicts","recommended_treatment":"Review before merging","reason":"The records share a name or alias, but have different confirmed IDs for tpdb. Keep separate until identity is verified.","performers":[{"id":26,"name":"Priya R","aliases":["Priya Raman"],"provider_ids":{"tpdb":["p2"]},"video_count":0,"has_image":false,"name_locked":false},{"id":25,"name":"Priya Raman","aliases":[],"provider_ids":{"tpdb":["5","p1"]},"video_count":0,"has_image":false,"name_locked":false}],"pair_evidence":1,"auto_merge_eligible":false,"contains_unknown_performer":false,"evidence_types":["provider_conflict"]},{"kind":"suggest_review","evidence":"fuzzy_name","auto_merge_eligible":false,"title":"Similar but not identical names","recommended_treatment":"Suggest for review only","reason":"Names are similar (95%) but there is no reliable identity evidence. Keep separate unless another source confirms the match.","similarity":0.952,"performers":[{"id":27,"name":"Nina Volkov","aliases":[],"provider_ids":{"stashdb":["n1"]},"video_count":0,"has_image":false,"name_locked":false},{"id":28,"name":"Nina Volkova","aliases":[],"provider_ids":{"tpdb":["n2"]},"video_count":0,"has_image":false,"name_locked":false}]},{"kind":"junk_fragment","title":"Likely filename/title fragment","recommended_treatment":"Merge into Ava Stone","reason":"Performer name contains a release/technical tag or likely title fragment. Possible keeper: Ava Stone (100% similarity after cleanup). No linked videos; deletion is available after confirmation if no merge target is appropriate.","performers":[{"id":29,"name":"Ava.Stone.1080p","aliases":[],"provider_ids":{},"video_count":0,"has_image":false,"name_locked":false}],"suggested_target":{"id":21,"name":"Ava Stone","aliases":["7","Ava S"],"provider_ids":{"stashdb":["a1"]},"video_count":2,"has_image":true,"name_locked":true},"junk_reason":"release_tag","auto_merge_eligible":false,"video_linked":false}]}"#;
    let body = |r: Reply| {
        assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"));
        String::from_utf8(r.body).unwrap()
    };
    assert_eq!(body(get(door.addr, "/api/performers/duplicate-audit", AUTH).await), EXPECTED, "Python's answer, byte for byte, with no adult record in it");
    // NSFW: Ava's and Nina's adult namesakes have no partner of their own mode, and nothing of SFW shows
    c.execute("UPDATE settings SET value='\"nsfw\"' WHERE key='content_mode'", []).unwrap();
    let got: serde_json::Value = serde_json::from_str(&body(get(door.addr, "/api/performers/duplicate-audit", AUTH).await)).unwrap();
    assert_eq!((got["performer_count"].clone(), got["groups"].clone(), got["unmatched_performer_count"].clone()), (json!(3), json!([]), json!(3)));
    c.execute("UPDATE settings SET value='\"sfw\"' WHERE key='content_mode'", []).unwrap();
    // what Python reads its own way: a name beyond the characters folded here, JSON serde_json refuses, a float provider id, two alias
    // spellings that fold alike (their order follows a set), a link with no performer id
    let addr = door.addr;
    let python = |why: &'static str| async move {
        assert_eq!(get(addr, "/api/performers/duplicate-audit", AUTH).await.headers["x-served-by"], "python", "{why}");
    };
    c.execute("UPDATE performers SET name='Ωmega' WHERE id=27", []).unwrap();
    python("a Greek name").await;
    c.execute("UPDATE performers SET name='Nina Volkov', provider_ids='{\"stashdb\": NaN}' WHERE id=27", []).unwrap();
    python("NaN in the provider ids").await;
    c.execute("UPDATE performers SET provider_ids='{\"stashdb\": 1.5}' WHERE id=27", []).unwrap();
    python("a float provider id").await;
    c.execute("UPDATE performers SET provider_ids=NULL, aliases='[\"Nina V\", \"nina v\"]' WHERE id=27", []).unwrap();
    python("two aliases that fold alike").await;
    c.execute("UPDATE performers SET aliases=NULL WHERE id=27", []).unwrap();
    // two reasons that only the provider-id and alias matches give: their order follows Python's sets
    c.execute(
        "INSERT INTO performers(id,name,provider_ids,content_rating) VALUES (40,'Lena Fox','{\"stashdb\": \"l1\"}','sfw'),(41,'Lena Foxx','{\"stashdb\": \"l1\"}','sfw')",
        [],
    )
    .unwrap();
    c.execute("INSERT INTO performers(id,name,aliases,content_rating) VALUES (42,'L. Fox','[\"Lena Foxx\"]','sfw')", []).unwrap();
    python("two reasons in a set's order").await;
    c.execute("DELETE FROM performers WHERE id IN (40,41,42)", []).unwrap();
    c.execute("INSERT INTO video_performers(video_id,performer_id) VALUES (1,NULL)", []).unwrap();
    python("a link with no performer").await;
    c.execute("DELETE FROM video_performers WHERE performer_id IS NULL", []).unwrap();
    assert_eq!(body(get(door.addr, "/api/performers/duplicate-audit", AUTH).await), EXPECTED, "back to the same rows, the same answer");
    assert_eq!(get(door.addr, "/api/performers/duplicate-audit", "").await.status, 401);
}

#[tokio::test]
async fn the_entity_lookup_is_pythons_and_keeps_to_this_mode() {
    let (door, _) = start_door(&["entity_lookup"], false, Duration::from_secs(300)).await;
    add_both_modes(&door.db, "sfw");
    let c = Connection::open(&door.db).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    for t in ["local_video_performers", "performer_image_cache", "studio_image_cache"] {
        create_table(&c, &snapshot, t);
    }
    // video 3 is not in the library yet (no snapshot, say): its links do not count
    c.execute_batch("CREATE VIEW archive_x_library_media AS SELECT * FROM media WHERE id<>3;").unwrap();
    // media 1, 3 and 4 SFW, 2 NSFW (create_table makes no primary key, so the ids are set here)
    c.execute("UPDATE media SET id=CASE source_channel WHEN '-501' THEN 1 ELSE 2 END", []).unwrap();
    c.execute("INSERT INTO media(id,source_channel,source_message_id) VALUES (3,'-501',9),(4,'-501',10)", []).unwrap();
    // the rows of the Python run that gave the answers below (performer_catalogue.lookup_entities_sync); 31 is an adult namesake of 21
    for (id, name, image, gender, rating) in [
        (21, "Ava Stone", Some("a.jpg"), Some(" Female "), "sfw"),
        (22, "Zoë Lane", None, Some("Trans woman"), "sfw"),
        (23, "MIA", Some(""), Some("nonbinary"), "sfw"),
        (24, "mia", None, None, "sfw"),
        (25, "Ana", None, Some("5"), "sfw"),
        (26, "True", None, Some("MALE"), "sfw"),
        (27, "0", None, None, "sfw"), // the 0 and the empty names asked for are dropped, so neither of these is found
        (28, "", None, None, "sfw"),
        (31, "Ava Stone", Some("n.jpg"), Some("female"), "nsfw"),
        (32, "Nsfw Star", None, Some("male"), "nsfw"),
    ] {
        c.execute("INSERT INTO performers(id,name,image,gender,content_rating) VALUES (?1,?2,?3,?4,?5)", (id, name, image, gender, rating)).unwrap();
    }
    for (id, name, image, rating) in [(21, "Brazzle", Some("b.png"), "sfw"), (22, "Indie Co", None, "sfw"), (31, "Adult Co", Some("c.png"), "nsfw")] {
        c.execute("INSERT INTO studios(id,name,image,content_rating) VALUES (?1,?2,?3,?4)", (id, name, image, rating)).unwrap();
    }
    c.execute_batch(
        "INSERT INTO video_performers(video_id,performer_id) VALUES (1,21),(3,21),(2,21),(2,31),(1,22);
         INSERT INTO local_video_performers(video_id,performer_id) VALUES (1,21),(3,23),(4,23);
         INSERT INTO video_studios(video_id,studio_id) VALUES (1,21),(2,21),(3,22),(2,31);
         INSERT INTO performer_image_cache(performer_id,url,data,updated_at) VALUES (21,'u',x'01','t'),(22,'u',x'','t');
         INSERT INTO studio_image_cache(studio_id,url,data,updated_at) VALUES (21,'b.png',x'01','2026-01-01'),(21,'other',x'01','2026-02-01'),(22,'z',x'01','t'),(31,'c.png',x'01','x');",
    )
    .unwrap();
    let url = |kind: &str, names: &str| format!("/api/entity-lookup?kind={kind}&names={}", percent_encoding::utf8_percent_encode(names, percent_encoding::NON_ALPHANUMERIC));
    let performers = url("performers", r#"["ava stone", "  ZOË LANE ", "mia", 0, true, "Nsfw Star", "ava stone", null, "ana"]"#);
    let studios = url("studios", r#"["brazzle", "Indie Co", "adult co"]"#);
    let body = |r: Reply| {
        assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"));
        String::from_utf8(r.body).unwrap()
    };
    const SFW_PERFORMERS: &str = r#"[{"id":21,"name":"Ava Stone","image":"a.jpg","gender":"female","video_count":1,"has_cached_image":1},{"id":22,"name":"Zoë Lane","image":null,"gender":"trans","video_count":1,"has_cached_image":0},{"id":23,"name":"MIA","image":"","gender":"","video_count":1,"has_cached_image":0},{"id":24,"name":"mia","image":null,"gender":"","video_count":0,"has_cached_image":0},{"id":25,"name":"Ana","image":null,"gender":"","video_count":0,"has_cached_image":0},{"id":26,"name":"True","image":null,"gender":"male","video_count":0,"has_cached_image":0}]"#;
    const SFW_STUDIOS: &str = r#"[{"id":21,"name":"Brazzle","image":"b.png","video_count":1,"image_cache_updated_at":"2026-02-01","has_cached_image":1},{"id":22,"name":"Indie Co","image":null,"video_count":0,"image_cache_updated_at":"t","has_cached_image":1}]"#;
    assert_eq!(body(get(door.addr, &performers, AUTH).await), SFW_PERFORMERS, "Python's answer, with no adult record or adult video in it");
    assert_eq!(body(get(door.addr, &studios, AUTH).await), SFW_STUDIOS);
    assert_eq!(body(get(door.addr, "/api/entity-lookup?kind=studios", AUTH).await), "[]");
    assert_eq!(body(get(door.addr, &url("performers", r#"["", " ", false]"#), AUTH).await), "[]");
    for bad in [url("people", "[]"), url("performers", r#"{"a": 1}"#), url("performers", r#""ava""#)] {
        let r = get(door.addr, &bad, AUTH).await;
        assert_eq!((r.status, r.headers["x-served-by"].as_str()), (400, "rust"), "{bad}");
        assert_eq!(String::from_utf8(r.body).unwrap(), r#"{"detail":"kind must be performers or studios, and names a JSON array"}"#);
    }
    // NSFW: only the adult records, and their counts take in the adult video
    c.execute("UPDATE settings SET value='\"nsfw\"' WHERE key='content_mode'", []).unwrap();
    assert_eq!(
        body(get(door.addr, &performers, AUTH).await),
        r#"[{"id":31,"name":"Ava Stone","image":"n.jpg","gender":"female","video_count":1,"has_cached_image":0},{"id":32,"name":"Nsfw Star","image":null,"gender":"male","video_count":0,"has_cached_image":0}]"#
    );
    assert_eq!(
        body(get(door.addr, &studios, AUTH).await),
        r#"[{"id":31,"name":"Adult Co","image":"c.png","video_count":1,"image_cache_updated_at":"x","has_cached_image":1}]"#
    );
    c.execute("UPDATE settings SET value='\"sfw\"' WHERE key='content_mode'", []).unwrap();
    // what Python reads its own way
    for (path, why) in [
        (url("performers", "[\"ava"), "names Python's json refuses (its own message)"),
        (url("performers", "[NaN]"), "NaN, which Python's json reads"),
        (url("performers", "[1.5]"), "a float name"),
        (url("performers", r#"[["ava"]]"#), "a list among the names"),
        (url("performers", r#"["Σίσυφος"]"#), "a name beyond the characters lowered here"),
        (url("performers", "[\"a\\tb\"]"), "a tab in a name"),
        (format!("{performers}&kind=studios"), "a repeated parameter"),
    ] {
        assert_eq!(get(door.addr, &path, AUTH).await.headers["x-served-by"], "python", "{why}");
    }
    c.execute("UPDATE performers SET gender=x'7472616e73' WHERE id=24", []).unwrap();
    assert_eq!(get(door.addr, &performers, AUTH).await.headers["x-served-by"], "python", "a blob gender");
    c.execute("UPDATE performers SET gender='Männlich' WHERE id=24", []).unwrap();
    assert_eq!(body(get(door.addr, &performers, AUTH).await).matches("\"gender\":\"\"").count(), 3, "a plain-Latin gender is read here");
    c.execute("UPDATE performers SET gender='ΘΗΛΥ' WHERE id=24", []).unwrap();
    assert_eq!(get(door.addr, &performers, AUTH).await.headers["x-served-by"], "python", "a gender beyond the characters lowered here");
    c.execute("UPDATE performers SET gender=NULL WHERE id=24", []).unwrap();
    assert_eq!(body(get(door.addr, &performers, AUTH).await), SFW_PERFORMERS, "back to the same rows, the same answer");
    assert_eq!(get(door.addr, &performers, "").await.status, 401);
}

#[tokio::test]
async fn the_auto_match_review_is_pythons_and_keeps_to_this_mode() {
    let (door, _) = start_door(&["auto_match_review"], false, Duration::from_secs(300)).await;
    add_both_modes(&door.db, "sfw");
    let c = Connection::open(&door.db).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    create_table(&c, &snapshot, "metadata_mapping_locks");
    // the rows of the Python run that gave the answers below (auto_match_review.candidates): a match today's rule would only suggest,
    // one it would still apply (42), a locked one (43), a mark in another case (44, LIKE finds it, Python's `in` does not), a deleted
    // and a verified video, a low one with nothing applied, two performers named in a fused filename, and an adult one (49)
    let rows: serde_json::Value = serde_json::from_str(
        r#"[
 [41, "-501", 1, "Riley Reid Pool Party.mp4", "Pool Party", "Brazzle", {"confidence": "filename search — please confirm", "title": "Office Affair", "performers": ["Riley Reid"], "source": "tpdb"}, "MATCHED", null],
 [42, "-501", 2, "Riley Reid Office Affair.mp4", "Office Affair", null, {"confidence": "filename search — please confirm", "title": "Office Affair", "performers": ["Riley Reid"], "source": "tpdb"}, "MATCHED", null],
 [43, "-501", 3, "Riley Reid Pool Party 2.mp4", null, null, {"confidence": "filename search", "title": "Office Affair", "performers": ["Riley Reid"]}, "MATCHED", null],
 [44, "-501", 4, "clip4.mp4", null, null, {"confidence": "Filename Search", "title": "X"}, "MATCHED", null],
 [45, "-501", 5, "clip5.mp4", null, null, {"confidence": "filename search", "title": "X"}, "MATCHED", "SOURCE_DELETED"],
 [46, "-501", 6, "clip6.mp4", null, null, {"confidence": "filename search", "title": "X"}, "VERIFIED", null],
 [47, "-501", 7, "clip.mp4", null, null, {"confidence": "filename search", "title": "Something Else", "performers": [], "source": null}, "MATCHED", "ACTIVE"],
 [48, "-501", 8, "AvaStone MiaRivera 2023.mp4", "Beach Day", "Velvet", {"confidence": "filename search", "title": "Beach Day", "performer_details": [{"name": "Ava Stone"}, {"name": "Mia Rivera"}, {"name": "Li Na"}, "Zed Q"], "source": "stashdb"}, "MATCHED", null],
 [49, "-502", 9, "Riley Reid Pool Party.mp4", "Adult", null, {"confidence": "filename search", "title": "Office Affair", "performers": ["Riley Reid"], "source": "tpdb"}, "MATCHED", null]
]"#,
    )
    .unwrap();
    for r in rows.as_array().unwrap() {
        let text = |i: usize| r[i].as_str().map(str::to_string);
        c.execute(
            "INSERT INTO media(id,source_channel,source_message_id,filename,title,site_name,provider_payload,identification_state,status) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            (r[0].as_i64(), text(1), r[2].as_i64(), text(3), text(4), text(5), r[6].to_string(), text(7), text(8)),
        )
        .unwrap();
    }
    c.execute_batch(
        "INSERT INTO metadata_mapping_locks(video_id,locked) VALUES (43,1),(41,0);
         INSERT INTO performers(id,name,content_rating) VALUES (1,'Riley Reid','sfw'),(2,'Ana','sfw'),(3,'Adult Star','nsfw');
         INSERT INTO video_performers(video_id,performer_id) VALUES (41,1),(41,2),(41,3),(49,3);",
    )
    .unwrap();
    const SFW: &str = r#"{"count":3,"items":[{"video_id":48,"channel_id":"-501","message_id":8,"filename":"AvaStone MiaRivera 2023.mp4","applied_title":"Beach Day","applied_studio":"Velvet","applied_performers":[],"provider":"stashdb","current_rule":"MEDIUM","reason":"filename/provider agreement: performer name matched (Ava Stone, Mia Rivera); confirmation recommended"},{"video_id":47,"channel_id":"-501","message_id":7,"filename":"clip.mp4","applied_title":"","applied_studio":"","applied_performers":[],"provider":"","current_rule":"LOW","reason":"filename heuristic only — please confirm"},{"video_id":41,"channel_id":"-501","message_id":1,"filename":"Riley Reid Pool Party.mp4","applied_title":"Pool Party","applied_studio":"Brazzle","applied_performers":["Ana","Riley Reid"],"provider":"tpdb","current_rule":"MEDIUM","reason":"filename/provider agreement: performer name matched (Riley Reid); confirmation recommended"}]}"#;
    let path = "/api/metadata/auto-match-review";
    let body = |r: Reply| {
        assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"));
        String::from_utf8(r.body).unwrap()
    };
    assert_eq!(body(get(door.addr, path, AUTH).await), SFW, "Python's answer, with no adult video or performer in it");
    c.execute("UPDATE settings SET value='\"nsfw\"' WHERE key='content_mode'", []).unwrap();
    assert_eq!(
        body(get(door.addr, path, AUTH).await),
        r#"{"count":1,"items":[{"video_id":49,"channel_id":"-502","message_id":9,"filename":"Riley Reid Pool Party.mp4","applied_title":"Adult","applied_studio":"","applied_performers":["Adult Star"],"provider":"tpdb","current_rule":"MEDIUM","reason":"filename/provider agreement: performer name matched (Riley Reid); confirmation recommended"}]}"#
    );
    c.execute("UPDATE settings SET value='\"sfw\"' WHERE key='content_mode'", []).unwrap();
    // what Python reads its own way; each is put back before the next
    let addr = door.addr;
    let python = |why: &'static str| async move {
        assert_eq!(get(addr, path, AUTH).await.headers["x-served-by"], "python", "{why}");
    };
    for (set, undo, why) in [
        ("filename='Zoë Pool.mp4'", "filename='clip.mp4'", "an accent in a filename"),
        ("filename='clip\t.mp4'", "filename='clip.mp4'", "a tab in a filename"),
        (
            "provider_payload='{\"confidence\": \"filename search\", \"title\": NaN}'",
            "provider_payload='{\"confidence\": \"filename search\", \"title\": \"Something Else\", \"performers\": [], \"source\": null}'",
            "NaN, which Python's json reads",
        ),
        (
            "provider_payload=CAST('{\"confidence\": \"filename search\"}' AS BLOB)",
            "provider_payload='{\"confidence\": \"filename search\", \"title\": \"Something Else\", \"performers\": [], \"source\": null}'",
            "a blob payload",
        ),
        (
            "provider_payload='{\"confidence\": \"filename search\", \"title\": 5}'",
            "provider_payload='{\"confidence\": \"filename search\", \"title\": \"Something Else\", \"performers\": [], \"source\": null}'",
            "a number for a title",
        ),
        (
            "provider_payload='{\"confidence\": \"filename search\", \"performers\": \"Riley\"}'",
            "provider_payload='{\"confidence\": \"filename search\", \"title\": \"Something Else\", \"performers\": [], \"source\": null}'",
            "a string of performers",
        ),
        (
            "provider_payload='{\"confidence\": \"filename search\", \"source\": 7}'",
            "provider_payload='{\"confidence\": \"filename search\", \"title\": \"Something Else\", \"performers\": [], \"source\": null}'",
            "a number for a source",
        ),
        ("source_message_id='7a'", "source_message_id=7", "a message id Python's int() refuses"),
    ] {
        c.execute(&format!("UPDATE media SET {set} WHERE id=47"), []).unwrap();
        python(why).await;
        c.execute(&format!("UPDATE media SET {undo} WHERE id=47"), []).unwrap();
    }
    // an applied title or studio is only shown, not compared word by word: any text is answered here
    c.execute("UPDATE media SET title='Évènement — 完整版', site_name='Ünïon' WHERE id=47", []).unwrap();
    let got = body(get(door.addr, path, AUTH).await);
    assert!(got.contains(r#""applied_title":"Évènement — 完整版","applied_studio":"Ünïon""#), "{got}");
    c.execute("UPDATE media SET title=NULL, site_name=NULL WHERE id=47", []).unwrap();
    c.execute("UPDATE media SET provider_payload='{\"confidence\": [\"filename search\"], \"title\": \"X\"}' WHERE id=44", []).unwrap();
    python("a list for the confidence (Python's str() of it holds the mark)").await;
    c.execute("UPDATE media SET provider_payload='{\"confidence\": \"Filename Search\", \"title\": \"X\"}' WHERE id=44", []).unwrap();
    assert_eq!(body(get(door.addr, path, AUTH).await), SFW, "back to the same rows, the same answer");
    assert_eq!(get(door.addr, path, "").await.status, 401);
}

#[tokio::test]
async fn suggested_videos_are_pythons_and_keep_to_this_mode() {
    let (door, _) = start_door(&["performer_suggested", "studio_suggested"], false, Duration::from_secs(300)).await;
    add_both_modes(&door.db, "sfw");
    let c = Connection::open(&door.db).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    for t in [
        "metadata_suggestions",
        "metadata_suggestion_performers",
        "metadata_suggestion_studios",
        "metadata_entity_suggestion_decisions",
        "metadata_mapping_locks",
        "local_video_performers",
    ] {
        create_table(&c, &snapshot, t);
    }
    // video 4 is not in the library yet; 2 is NSFW, the rest SFW (create_table makes no primary key, so the ids are set here)
    c.execute_batch("CREATE VIEW archive_x_library_media AS SELECT * FROM media WHERE id<>4;").unwrap();
    c.execute("UPDATE media SET id=CASE source_channel WHEN '-501' THEN 1 ELSE 2 END", []).unwrap();
    for id in 3..=9 {
        c.execute("INSERT INTO media(id,source_channel,source_message_id) VALUES (?1,'-501',7)", [id]).unwrap();
    }
    c.execute("UPDATE media SET source_message_id=100+id, filename='f'||id||'.mp4', title=CASE id WHEN 3 THEN NULL ELSE 'T'||id END, duration=CASE id WHEN 1 THEN 95 ELSE 12.5 END, size=1000*id", []).unwrap();
    c.execute_batch(
        "INSERT INTO performers(id,name,content_rating) VALUES (21,'Ava','sfw'),(31,'Adult','nsfw');
         INSERT INTO studios(id,name,provider_ids,content_rating) VALUES (21,'Zoë Studios','{\"tpdb\": \"t-1\", \"stashdb\": \"s-9\", \"x\": null, \"n\": 5}','sfw'),(31,'Adult Co',NULL,'nsfw');",
    )
    .unwrap();
    // the rows of the Python run that gave the answers below (suggestions.list_for_performer, list_for_site, candidate_display_fields and
    // the route's own loop): the best of two for one video, a pending one of the other mode and one not in the library, a rejected
    // status, a rejected decision, mapping locks, a linked video, a local link, and studio matches by link, provider id, id value and name
    let data: serde_json::Value = serde_json::from_str(r#"{"sugg": [[1, 1, "PENDING", 21, "tpdb", "r1", "MEDIUM", 0.8, "name match", "{\"title\": \" Office \", \"performers\": [\"Ava\", \"ava \", {\"name\": \"Mia\"}, 5, \"\"], \"url\": \" HTTPS://x/1 \", \"studio\": \"Zoë  Studios\", \"date\": \"2020-01-01\", \"id\": \"p1\", \"_archive_website_variant_conflict\": 1}"], [2, 1, "PENDING", null, "tpdb", null, "MEDIUM", 0.9, null, "{\"performer_details\": [{\"name\": \"Ava\"}], \"links\": {\"scene\": \"http://s/2\"}, \"site\": \"Zoe Studios\", \"studio_id\": \"t-1\"}"], [3, 3, "PENDING", 21, " stashdb ", 7, "LOW", null, "weak", "{\"performers\": \"Solo Name\", \"url\": \"ftp://x\", \"site_url\": \" https://site \"}"], [4, 2, "PENDING", 21, "tpdb", "r4", "LOW", 0.5, null, "{\"studio\": \"zoe studios\"}"], [5, 4, "PENDING", 21, "tpdb", "r5", "LOW", 0.5, null, "{\"studio\": \"zoe studios\"}"], [6, 3, "REJECTED", 21, "tpdb", "r6", "LOW", 0.99, null, "{\"studio\": \"zoe studios\"}"], [7, 5, "PENDING", 21, "tpdb", "r7", "LOW", 0.4, null, "{\"site_id\": \"5\"}"], [10, 6, "PENDING", 21, "other", "r10", "LOW", 0.3, null, "{\"site_id\": \"s-9\"}"], [11, 7, "PENDING", 21, "tpdb", "r11", "LOW", 0.3, null, "{\"studio\": \"Zoë Studios\"}"], [15, 8, "PENDING", 21, "tpdb", "r15", "LOW", 0.2, null, "{}"], [17, 9, "PENDING", 21, "tpdb", null, "MEDIUM", 0.85, "name match", "{\"title\": \" Office \", \"performers\": [\"Ava\", \"ava \", {\"name\": \"Mia\"}, 5, \"\"], \"url\": \" HTTPS://x/1 \", \"studio\": \"Zoë  Studios\", \"site\": \"Zoe Site\", \"date\": \"2020-01-01\", \"id\": \"p1\", \"_archive_website_variant_conflict\": 1}"], [16, 2, "PENDING", 31, "tpdb", "r16", "HIGH", 0.7, null, "{\"title\": \"Adult\", \"studio\": \"Adult Co\"}"]], "msp": [[2, 21]], "mss": [[3, 21], [15, 21]], "dec": [[5, "performer", 21, "REJECTED"], [8, "studio", 21, "REJECTED"]], "locks": [[6, "performer", 1], [6, "site", 1], [7, "site", 0]], "vp": [[7, 21]], "lvp": [[8, 21]], "vs": [[7, 21]]}"#).unwrap();
    for s in data["sugg"].as_array().unwrap() {
        let v = |i: usize| match &s[i] {
            serde_json::Value::Null => ax_db::rusqlite::types::Value::Null,
            serde_json::Value::String(t) => ax_db::rusqlite::types::Value::Text(t.clone()),
            n if n.is_i64() => ax_db::rusqlite::types::Value::Integer(n.as_i64().unwrap()),
            n => ax_db::rusqlite::types::Value::Real(n.as_f64().unwrap()),
        };
        c.execute(
            "INSERT INTO metadata_suggestions(id,video_id,status,suggested_performer_id,provider,provider_record_id,confidence,score,reason,payload) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            ax_db::rusqlite::params_from_iter((0..10).map(v)),
        )
        .unwrap();
    }
    for (key, sql) in [
        ("msp", "INSERT INTO metadata_suggestion_performers(suggestion_id,performer_id) VALUES (?1,?2)"),
        ("mss", "INSERT INTO metadata_suggestion_studios(suggestion_id,studio_id) VALUES (?1,?2)"),
        ("vp", "INSERT INTO video_performers(video_id,performer_id) VALUES (?1,?2)"),
        ("lvp", "INSERT INTO local_video_performers(video_id,performer_id) VALUES (?1,?2)"),
        ("vs", "INSERT INTO video_studios(video_id,studio_id) VALUES (?1,?2)"),
    ] {
        for r in data[key].as_array().unwrap() {
            c.execute(sql, (r[0].as_i64(), r[1].as_i64())).unwrap();
        }
    }
    for r in data["dec"].as_array().unwrap() {
        c.execute(
            "INSERT INTO metadata_entity_suggestion_decisions(video_id,entity_type,entity_id,decision) VALUES (?1,?2,?3,?4)",
            (r[0].as_i64(), r[1].as_str(), r[2].as_i64(), r[3].as_str()),
        )
        .unwrap();
    }
    for r in data["locks"].as_array().unwrap() {
        c.execute("INSERT INTO metadata_mapping_locks(video_id,field,locked) VALUES (?1,?2,?3)", (r[0].as_i64(), r[1].as_str(), r[2].as_i64()))
            .unwrap();
    }
    const PERFORMER: &str = r#"[{"suggestion_id":2,"media_id":1,"channel_id":"-501","message_id":101,"filename":"f1.mp4","title":"T1","duration":95.0,"size":1000,"confidence":"MEDIUM","score":0.9,"provider":"tpdb","reason":null,"candidate_title":null,"candidate_performers":["Ava"],"candidate_studio":"Zoe Studios","provider_site":"Zoe Studios","provider_site_url":null,"website_variant_conflict":false,"release_date":null,"provider_record_id":null,"provider_url":"http://s/2"},{"suggestion_id":17,"media_id":9,"channel_id":"-501","message_id":109,"filename":"f9.mp4","title":"T9","duration":12.5,"size":9000,"confidence":"MEDIUM","score":0.85,"provider":"tpdb","reason":"name match","candidate_title":"Office","candidate_performers":["Ava","Mia","5"],"candidate_studio":"Zoë  Studios","provider_site":"Zoe Site","provider_site_url":null,"website_variant_conflict":true,"release_date":"2020-01-01","provider_record_id":"p1","provider_url":"HTTPS://x/1"},{"suggestion_id":3,"media_id":3,"channel_id":"-501","message_id":103,"filename":"f3.mp4","title":null,"duration":12.5,"size":3000,"confidence":"LOW","score":null,"provider":" stashdb ","reason":"weak","candidate_title":null,"candidate_performers":["Solo Name"],"candidate_studio":null,"provider_site":null,"provider_site_url":"https://site","website_variant_conflict":false,"release_date":null,"provider_record_id":"7","provider_url":null}]"#;
    const STUDIO: &str = r#"[{"suggestion_id":2,"media_id":1,"channel_id":"-501","message_id":101,"filename":"f1.mp4","title":"T1","duration":95.0,"size":1000,"confidence":"MEDIUM","score":0.9,"provider":"tpdb","reason":null,"candidate_title":null,"candidate_performers":["Ava"],"candidate_studio":"Zoe Studios","provider_site":"Zoe Studios","provider_site_url":null,"website_variant_conflict":false,"release_date":null,"provider_record_id":null,"provider_url":"http://s/2"},{"suggestion_id":17,"media_id":9,"channel_id":"-501","message_id":109,"filename":"f9.mp4","title":"T9","duration":12.5,"size":9000,"confidence":"MEDIUM","score":0.85,"provider":"tpdb","reason":"name match","candidate_title":"Office","candidate_performers":["Ava","Mia","5"],"candidate_studio":"Zoë  Studios","provider_site":"Zoe Site","provider_site_url":null,"website_variant_conflict":true,"release_date":"2020-01-01","provider_record_id":"p1","provider_url":"HTTPS://x/1"},{"suggestion_id":7,"media_id":5,"channel_id":"-501","message_id":105,"filename":"f5.mp4","title":"T5","duration":12.5,"size":5000,"confidence":"LOW","score":0.4,"provider":"tpdb","reason":null,"candidate_title":null,"candidate_performers":[],"candidate_studio":null,"provider_site":null,"provider_site_url":null,"website_variant_conflict":false,"release_date":null,"provider_record_id":"r7","provider_url":null},{"suggestion_id":3,"media_id":3,"channel_id":"-501","message_id":103,"filename":"f3.mp4","title":null,"duration":12.5,"size":3000,"confidence":"LOW","score":null,"provider":" stashdb ","reason":"weak","candidate_title":null,"candidate_performers":["Solo Name"],"candidate_studio":null,"provider_site":null,"provider_site_url":"https://site","website_variant_conflict":false,"release_date":null,"provider_record_id":"7","provider_url":null}]"#;
    const ADULT: &str = r#"[{"suggestion_id":16,"media_id":2,"channel_id":"-502","message_id":102,"filename":"f2.mp4","title":"T2","duration":12.5,"size":2000,"confidence":"HIGH","score":0.7,"provider":"tpdb","reason":null,"candidate_title":"Adult","candidate_performers":[],"candidate_studio":"Adult Co","provider_site":"Adult Co","provider_site_url":null,"website_variant_conflict":false,"release_date":null,"provider_record_id":"r16","provider_url":null}]"#;
    let body = |r: Reply| {
        assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"));
        String::from_utf8(r.body).unwrap()
    };
    assert_eq!(body(get(door.addr, "/api/performers/21/suggested", AUTH).await), PERFORMER, "Python's answer, with no adult video in it");
    assert_eq!(body(get(door.addr, "/api/studios/21/suggested", AUTH).await), STUDIO, "Python's answer, with no adult video in it");
    assert_eq!(body(get(door.addr, "/api/performers/9999/suggested", AUTH).await), "[]");
    assert_eq!(body(get(door.addr, "/api/studios/9999/suggested", AUTH).await), "[]");
    // another mode's performer or studio is not found at all: the content check answers before the route
    for path in ["/api/performers/31/suggested", "/api/studios/31/suggested"] {
        assert_eq!(get(door.addr, path, AUTH).await.status, 404, "{path}");
    }
    c.execute("UPDATE settings SET value='\"nsfw\"' WHERE key='content_mode'", []).unwrap();
    assert_eq!(body(get(door.addr, "/api/performers/31/suggested", AUTH).await), ADULT);
    assert_eq!(body(get(door.addr, "/api/studios/31/suggested", AUTH).await), ADULT, "the adult studio by its name");
    c.execute("UPDATE settings SET value='\"sfw\"' WHERE key='content_mode'", []).unwrap();
    // what Python reads its own way; each is put back before the next
    let addr = door.addr;
    let python = |path: &'static str, why: &'static str| async move {
        assert_eq!(get(addr, path, AUTH).await.headers["x-served-by"], "python", "{why}");
    };
    for (set, undo, why) in [
        (
            "payload='{\"title\": NaN}'",
            "payload='{\"performers\": \"Solo Name\", \"url\": \"ftp://x\", \"site_url\": \" https://site \"}'",
            "NaN, which Python's json reads",
        ),
        (
            "payload='{\"title\": 1.5}'",
            "payload='{\"performers\": \"Solo Name\", \"url\": \"ftp://x\", \"site_url\": \" https://site \"}'",
            "a float title",
        ),
        (
            "payload='{\"performers\": [[\"a\"]]}'",
            "payload='{\"performers\": \"Solo Name\", \"url\": \"ftp://x\", \"site_url\": \" https://site \"}'",
            "a list among the names",
        ),
        (
            "payload='{\"performers\": [\"Σίσυφος\"]}'",
            "payload='{\"performers\": \"Solo Name\", \"url\": \"ftp://x\", \"site_url\": \" https://site \"}'",
            "a name casefolded beyond the characters checked here",
        ),
        ("payload=x'7b7d'", "payload='{\"performers\": \"Solo Name\", \"url\": \"ftp://x\", \"site_url\": \" https://site \"}'", "a blob payload"),
        ("video_id='x3'", "video_id=3", "a video id that is not an integer"),
    ] {
        c.execute(&format!("UPDATE metadata_suggestions SET {set} WHERE id=3"), []).unwrap();
        python("/api/performers/21/suggested", why).await;
        c.execute(&format!("UPDATE metadata_suggestions SET {undo} WHERE id=3"), []).unwrap();
    }
    c.execute("UPDATE media SET duration='12.5' WHERE id=3", []).unwrap();
    assert_eq!(body(get(door.addr, "/api/performers/21/suggested", AUTH).await), PERFORMER, "a REAL column turns '12.5' into a number");
    c.execute("UPDATE media SET size='big' WHERE id=3", []).unwrap();
    python("/api/performers/21/suggested", "a size int() refuses").await;
    c.execute("UPDATE media SET size=3000 WHERE id=3", []).unwrap();
    // the studio's own reading
    c.execute("UPDATE metadata_suggestions SET payload='[1]' WHERE id=15", []).unwrap();
    python("/api/studios/21/suggested", "a payload that is a list (payload.get fails in Python)").await;
    c.execute("UPDATE metadata_suggestions SET payload='{\"site\": \"Ωmega\"}' WHERE id=15", []).unwrap();
    python("/api/studios/21/suggested", "a studio name beyond the characters checked here").await;
    c.execute("UPDATE metadata_suggestions SET payload='{}' WHERE id=15", []).unwrap();
    c.execute("UPDATE studios SET provider_ids='{\"tpdb\": [\"t-1\"]}' WHERE id=21", []).unwrap();
    python("/api/studios/21/suggested", "a list among the studio's provider ids").await;
    c.execute("UPDATE studios SET provider_ids='{\"tpdb\": \"t-1\", \"stashdb\": \"s-9\", \"x\": null, \"n\": 5}' WHERE id=21", []).unwrap();
    c.execute("INSERT INTO metadata_suggestion_studios(suggestion_id,studio_id) VALUES (NULL,21)", []).unwrap();
    python("/api/studios/21/suggested", "a linked suggestion with no id").await;
    c.execute("DELETE FROM metadata_suggestion_studios WHERE suggestion_id IS NULL", []).unwrap();
    assert_eq!(body(get(door.addr, "/api/studios/21/suggested", AUTH).await), STUDIO, "back to the same rows, the same answer");
    assert_eq!(body(get(door.addr, "/api/performers/21/suggested", AUTH).await), PERFORMER);
    assert_eq!(get(door.addr, "/api/performers/21/suggested", "").await.status, 401);
}

#[tokio::test]
async fn the_photo_filters_are_pythons_and_keep_to_this_mode() {
    let (door, _) = start_door(&["photos_list"], false, Duration::from_secs(300)).await;
    add_both_modes(&door.db, "sfw");
    let c = Connection::open(&door.db).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    for t in ["photo_face_groups", "photo_face_detections", "photo_face_analysis", "photo_content_tags"] {
        create_table(&c, &snapshot, t);
    }
    // photo 2 is NSFW, the rest SFW; newest first is the highest id. Group 1 is named (performer 21), group 2 is not. 1, 3, 4, 5 and the
    // NSFW 2 are analysed, 6 is not; 5 has no face. (Each filter's SQL is Python's; tools/parity checks the answers against Python.)
    c.execute("UPDATE photo_library_items SET id=CASE channel_id WHEN '-501' THEN 1 ELSE 2 END", []).unwrap();
    for id in [3, 4, 5, 6] {
        c.execute("INSERT INTO photo_library_items(id,channel_id,message_id) VALUES (?1,'-501',?1)", [id]).unwrap();
    }
    c.execute_batch(
        "UPDATE photo_library_items SET message_date='2025-01-0'||id, filename='p'||id||'.jpg', caption=CASE id WHEN 5 THEN 'beach day' END;
         INSERT INTO photo_face_groups(id,label,performer_id) VALUES (1,'g1',21),(2,'g2',NULL);
         INSERT INTO photo_face_detections(photo_id,face_index,group_id) VALUES (1,0,1),(3,0,2),(2,0,1),(4,0,2),(4,1,1);
         INSERT INTO photo_face_analysis(photo_id,status) VALUES (1,'COMPLETE'),(3,'COMPLETE'),(4,'COMPLETE'),(5,'COMPLETE'),(2,'COMPLETE'),(6,'PENDING');
         INSERT INTO photo_content_tags(photo_id,tag) VALUES (1,'feet'),(3,'feet'),(3,'hair_red'),(2,'feet');",
    )
    .unwrap();
    let addr = door.addr;
    let ids = |query: &'static str| async move {
        let r = get(addr, &format!("/api/photos?{query}"), AUTH).await;
        assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"), "{query}");
        let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        let got: Vec<i64> = v["items"].as_array().unwrap().iter().map(|x| x["id"].as_i64().unwrap()).collect();
        assert_eq!(v["total"].as_u64(), Some(got.len() as u64), "{query}");
        got
    };
    assert_eq!(ids("").await, [6, 5, 4, 3, 1], "no adult photo");
    for (query, want) in [
        ("face_scope=named", vec![4, 1]),
        ("face_scope=%20UNNAMED%20", vec![3]),
        ("face_scope=no_face", vec![5]),
        ("face_scope=pending", vec![6]),
        ("face_scope=other", vec![6, 5, 4, 3, 1]),
        ("face_group_id=2", vec![4, 3]),
        ("face_performer_id=21", vec![4, 1]),
        ("face_group_ids=2,1,-4,2", vec![4, 3, 1]),
        ("face_group_ids=-4,0", vec![6, 5, 4, 3, 1]), // no positive id: no group filter at all
        ("face_performer_id=21&face_group_ids=2", vec![4, 1]),
        ("face_group_ids=2&face_group_id=1", vec![4, 3]),
        ("favorites=1&favorite_ids=5,x,2,-1", vec![5]),
        ("favorites=%20Yes%20&favorite_ids=", vec![]),
        ("favorites=0&favorite_ids=5", vec![6, 5, 4, 3, 1]),
        ("content_tags=feet,hair_red", vec![3]),
        ("content_tags=feet,nope,feet", vec![3, 1]),
        ("content_tags=nope1,nope2,nope3,nope4,nope5,nope6,nope7,nope8,nope9,feet", vec![3, 1]),
        ("q=%20beach%20", vec![5]),
        ("q=P3", vec![3]),
        ("q=%25", vec![6, 5, 4, 3, 1]),
        ("channels=-502", vec![]),
    ] {
        assert_eq!(ids(query).await, want, "{query}");
    }
    // a tenth known tag is not used: Python keeps the first nine, which photo 6 has, so it is listed although it has no feet tag
    for tag in ["hair_blonde", "hair_black", "hair_gray", "hair_dyed", "hair_long", "hair_medium", "hair_short", "hair_bob", "hair_bald"] {
        c.execute("INSERT INTO photo_content_tags(photo_id,tag) VALUES (6,?1)", [tag]).unwrap();
    }
    assert_eq!(ids("content_tags=hair_blonde,hair_black,hair_gray,hair_dyed,hair_long,hair_medium,hair_short,hair_bob,hair_bald,feet").await, [6]);
    // a repeated tag counts once towards the nine: here the second tag is used, and no photo has both
    assert_eq!(
        ids("content_tags=hair_blonde,hair_blonde,hair_blonde,hair_blonde,hair_blonde,hair_blonde,hair_blonde,hair_blonde,hair_blonde,feet").await,
        Vec::<i64>::new()
    );
    for (query, detail) in [
        ("face_group_id=0", "face_group_id must be a positive integer"),
        ("face_group_id=abc", "face_group_id must be a positive integer"),
        ("face_performer_id=-2", "face_performer_id must be a positive integer"),
        ("face_group_ids=1,x", "face_group_ids must be comma-separated positive integers"),
        ("face_group_id=0&face_performer_id=x", "face_group_id must be a positive integer"),
    ] {
        let r = get(door.addr, &format!("/api/photos?{query}"), AUTH).await;
        assert_eq!((r.status, r.headers["x-served-by"].as_str()), (400, "rust"), "{query}");
        assert_eq!(String::from_utf8(r.body).unwrap(), format!("{{\"detail\":\"{detail}\"}}"));
    }
    for query in ["face_group_id=%2B1", "face_group_ids=1_0", "favorites=1&favorite_ids=%D9%A3", "face_scope=named&face_scope=pending"] {
        assert_eq!(get(door.addr, &format!("/api/photos?{query}"), AUTH).await.headers["x-served-by"], "python", "{query}");
    }
    // NSFW: the adult photo's face and tag, and none of SFW's
    c.execute("UPDATE settings SET value='\"nsfw\"' WHERE key='content_mode'", []).unwrap();
    assert_eq!(ids("face_scope=named").await, [2]);
    assert_eq!(ids("content_tags=feet").await, [2]);
    assert_eq!(ids("face_group_id=2").await, Vec::<i64>::new());
    assert_eq!(get(door.addr, "/api/photos?face_scope=named", "").await.status, 401);
}

#[tokio::test]
async fn the_scene_match_review_is_pythons_and_keeps_to_this_mode() {
    let (door, _) = start_door(&["scene_match_review"], false, Duration::from_secs(300)).await;
    let c = Connection::open(&door.db).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    for t in ["settings", "media", "performers", "studios", "video_performers", "local_video_performers", "video_studios", "metadata_suggestions"] {
        create_table(&c, &snapshot, t);
    }
    c.execute_batch(include_str!("scene_review.sql")).unwrap();
    // Python's own route over the same rows, in each mode (tools/tests/test_rust_scene_review.py keeps the file Python's)
    let expected: serde_json::Value = serde_json::from_str(include_str!("scene_review_expected.json")).unwrap();
    const PATH: &str = "/api/metadata/scene-match-review";
    for mode in ["sfw", "nsfw"] {
        c.execute("UPDATE settings SET value=?1 WHERE key='content_mode'", [format!("\"{mode}\"")]).unwrap();
        for (q, body) in expected[mode].as_object().unwrap() {
            let path = if q.is_empty() { PATH.to_string() } else { format!("{PATH}?{q}") };
            let r = get(door.addr, &path, AUTH).await;
            assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"), "{mode} {q}");
            assert_eq!(String::from_utf8(r.body).unwrap(), body.as_str().unwrap(), "{mode} {q}");
        }
    }
    c.execute("UPDATE settings SET value='\"sfw\"' WHERE key='content_mode'", []).unwrap();
    let addr = door.addr;
    let python = |path: String, why: &'static str| async move {
        assert_eq!(get(addr, &path, AUTH).await.headers["x-served-by"], "python", "{why}");
    };
    for (q, why) in [("limit=%2B3", "a plus"), ("limit=1_0", "an underscore"), ("offset=%203", "white space"), ("limit=1&limit=2", "a repeated parameter")] {
        python(format!("{PATH}?{q}"), why).await;
    }
    // what Python reads or fails on its own way; each is put back before the next
    for (table, set, undo, why) in [
        (
            "metadata_suggestions",
            "payload='{\"performers\": NaN}' WHERE id=3",
            "payload='{\"performers\": [\"Mia\"]}' WHERE id=3",
            "NaN, which Python's json reads",
        ),
        ("metadata_suggestions", "payload=x'7b7d' WHERE id=3", "payload='{\"performers\": [\"Mia\"]}' WHERE id=3", "a blob payload"),
        (
            "metadata_suggestions",
            "payload='{\"performers\": [\"Ωmega\"]}' WHERE id=3",
            "payload='{\"performers\": [\"Mia\"]}' WHERE id=3",
            "a name beyond the characters checked here",
        ),
        ("metadata_suggestions", "payload='{\"performers\": [1.5]}' WHERE id=3", "payload='{\"performers\": [\"Mia\"]}' WHERE id=3", "a float name"),
        (
            "metadata_suggestions",
            "payload='{\"performers\": 5}' WHERE id=1",
            "payload='{}' WHERE id=1",
            "a number for the performers, which Python fails on",
        ),
        (
            "metadata_suggestions",
            "payload='{\"_archive_match\": {\"evidence\": 5}}' WHERE id=1",
            "payload='{}' WHERE id=1",
            "evidence Python fails to join",
        ),
        (
            "metadata_suggestions",
            "payload='{\"_archive_match\": {\"evidence\": [\"a\", 1]}}' WHERE id=1",
            "payload='{}' WHERE id=1",
            "evidence that is not all text",
        ),
        ("metadata_suggestions", "payload='{\"title\": 1e-7}' WHERE id=1", "payload='{}' WHERE id=1", "a float Python spells with an exponent"),
        ("metadata_suggestions", "payload='{\"id\": 1.5}' WHERE id=18", "payload='{}' WHERE id=18", "a float record id"),
        ("metadata_suggestions", "score='high' WHERE id=1", "score=0.92 WHERE id=1", "a score float() refuses"),
        ("media", "source_message_id='x7' WHERE id=1", "source_message_id=101 WHERE id=1", "a message id int() refuses"),
        ("performers", "name='Σίσυφος' WHERE id=21", "name='Ava Stone' WHERE id=21", "a known name beyond the characters checked here"),
        ("performers", "aliases='[\"Ωmega\"]' WHERE id=21", "aliases=NULL WHERE id=21", "a known alias beyond the characters checked here"),
        ("performers", "provider_ids='{\"stashdb\": [1.5]}' WHERE id=23", "provider_ids=NULL WHERE id=23", "a float provider id"),
        ("studios", "provider_ids='{\"tpdb\": NaN}' WHERE id=21", "provider_ids=NULL WHERE id=21", "NaN among a studio's ids"),
    ] {
        c.execute(&format!("UPDATE {table} SET {set}"), []).unwrap();
        python(PATH.to_string(), why).await;
        c.execute(&format!("UPDATE {table} SET {undo}"), []).unwrap();
    }
    // a page never builds the other rows, so what Python would fail on there does not matter
    c.execute("UPDATE metadata_suggestions SET payload='{\"performers\": 5}' WHERE id=14", []).unwrap();
    let r = get(door.addr, &format!("{PATH}?limit=1"), AUTH).await;
    assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"));
    assert_eq!(get(door.addr, PATH, "").await.status, 401);
}

#[tokio::test]
async fn the_list_searches_are_pythons_with_and_without_the_index() {
    let (door, _) = start_door(&["library_list", "performers_list", "studios_list", "tags_list"], false, Duration::from_secs(300)).await;
    let c = Connection::open(&door.db).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    for t in [
        "settings",
        "media",
        "performers",
        "studios",
        "tags",
        "video_performers",
        "local_video_performers",
        "video_studios",
        "video_tags",
        "performer_image_cache",
        "studio_image_cache",
    ] {
        create_table(&c, &snapshot, t);
    }
    c.execute_batch("CREATE VIEW archive_x_library_media AS SELECT * FROM media;").unwrap();
    c.execute_batch(include_str!("list_search.sql")).unwrap();
    // Python's own routes over the same rows (tools/tests/test_rust_list_search.py keeps the file Python's); "like" is without studio_fts
    let expected: serde_json::Value = serde_json::from_str(include_str!("list_search_expected.json")).unwrap();
    for index in ["fts", "like"] {
        if index == "like" {
            c.execute_batch("DROP TABLE studio_fts;").unwrap();
        }
        for mode in ["sfw", "nsfw"] {
            c.execute("UPDATE settings SET value=?1 WHERE key='content_mode'", [format!("\"{mode}\"")]).unwrap();
            for (path, body) in expected[index][mode].as_object().unwrap() {
                let r = get(door.addr, path, AUTH).await;
                assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"), "{index} {mode} {path}");
                assert_eq!(String::from_utf8(r.body).unwrap(), body.as_str().unwrap(), "{index} {mode} {path}");
            }
        }
    }
    c.execute("UPDATE settings SET value='\"sfw\"' WHERE key='content_mode'", []).unwrap();
    for (path, why) in [
        ("/api/performers?q=%CE%A9mega", "a name folded by Unicode tables this side does not share"),
        ("/api/studios?q=%CE%A9mega", "the same for a studio"),
        ("/api/library?q=%E1%B2%89", "a letter newer than Python's Unicode"),
        ("/api/tags?q=%F0%9F%98%80", "a character beyond the settled scripts"),
        ("/api/library?q=a&q=b", "a repeated search"),
        ("/api/performers?q=ava&limit=%2B3", "a limit int() reads its own way"),
    ] {
        assert_eq!(get(door.addr, path, AUTH).await.headers["x-served-by"], "python", "{why}");
    }
    // the studio backfill still goes first: a video with a site and no studio link is Python's to repair
    c.execute("UPDATE media SET site_name='Velvet' WHERE id=7", []).unwrap();
    assert_eq!(get(door.addr, "/api/studios?q=sun", AUTH).await.headers["x-served-by"], "python");
    for path in ["/api/library?q=beach", "/api/performers?q=ava", "/api/studios?q=sun", "/api/tags?q=out"] {
        assert_eq!(get(door.addr, path, "").await.status, 401, "{path}");
    }
}

#[tokio::test]
async fn the_channel_marks_edit_data_worker_setting_and_snapshot_suggestions_are_pythons() {
    let (door, _) = start_door(&["channel_marks", "channel_edit", "local_folder_settings", "snapshot_suggestions"], false, Duration::from_secs(300)).await;
    let c = Connection::open(&door.db).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    for t in ["settings", "media", "performers", "studios", "video_snapshot_suggestions"] {
        create_table(&c, &snapshot, t);
    }
    c.execute_batch("CREATE VIEW archive_x_library_media AS SELECT * FROM media;").unwrap();
    c.execute_batch(include_str!("marks.sql")).unwrap();
    // Python's own routes behind its own content filter (tools/tests/test_rust_marks.py keeps the file Python's)
    let expected: serde_json::Value = serde_json::from_str(include_str!("marks_expected.json")).unwrap();
    for mode in ["sfw", "nsfw"] {
        c.execute("UPDATE settings SET value=?1 WHERE key='content_mode'", [format!("\"{mode}\"")]).unwrap();
        for (path, answer) in expected[mode].as_object().unwrap() {
            let r = get(door.addr, path, AUTH).await;
            assert_eq!((r.status, r.headers["x-served-by"].as_str()), (answer[0].as_u64().unwrap() as u16, "rust"), "{mode} {path}");
            assert_eq!(String::from_utf8(r.body).unwrap(), answer[1].as_str().unwrap(), "{mode} {path}");
        }
    }
    c.execute("UPDATE settings SET value='\"sfw\"' WHERE key='content_mode'", []).unwrap();
    for (literal, answer) in expected["workers"].as_object().unwrap() {
        c.execute("DELETE FROM settings WHERE key='local_prepare_workers'", []).unwrap();
        if literal != "None" {
            c.execute(&format!("INSERT INTO settings(key,value) VALUES ('local_prepare_workers',{literal})"), []).unwrap();
        }
        let r = get(door.addr, "/api/local-folders/settings", AUTH).await;
        assert_eq!((r.status, r.headers["x-served-by"].as_str()), (200, "rust"), "{literal}");
        assert_eq!(String::from_utf8(r.body).unwrap(), answer[1].as_str().unwrap(), "{literal}");
    }
    let addr = door.addr;
    let python = |path: &'static str, why: &'static str| async move {
        assert_eq!(get(addr, path, AUTH).await.headers["x-served-by"], "python", "{why}");
    };
    for (value, why) in [("'3.5'", "a float int() truncates"), ("'\" 3\"'", "a number with spaces"), ("'\"+3\"'", "a sign"), ("2.0", "a REAL value")] {
        c.execute("DELETE FROM settings WHERE key='local_prepare_workers'", []).unwrap();
        c.execute(&format!("INSERT INTO settings(key,value) VALUES ('local_prepare_workers',{value})"), []).unwrap();
        python("/api/local-folders/settings", why).await;
    }
    python("/api/channels/-0701/edit", "a channel id spelled its own way").await;
    python("/api/channels/abc/edit", "a channel id that is not a number").await;
    python("/api/media/snapshot-suggestions?message_id=abc", "a message id FastAPI refuses").await;
    python("/api/media/snapshot-suggestions?message_id=%2B201&channel_id=-702", "a message id with a sign").await;
    python("/api/media/snapshot-suggestions?message_id=0201&channel_id=-702", "leading zeros").await;
    python("/api/media/snapshot-suggestions?message_id=201&message_id=202", "a repeated parameter").await;
    c.execute("UPDATE channels SET title=x'ff' WHERE telegram_id='-701'", []).unwrap();
    python("/api/telegram/channel-marks", "a title that is not UTF-8").await;
    c.execute("UPDATE channels SET title='Safe Chan' WHERE telegram_id='-701'", []).unwrap();
    c.execute("UPDATE settings SET value='\"nsfw\"' WHERE key='content_mode'", []).unwrap();
    for (set, undo, why) in [
        ("evidence_json='[1]' WHERE id=1", "evidence_json='{}' WHERE id=1", "evidence that is a list, which Python fails on"),
        ("evidence_json='{\"a\": NaN}' WHERE id=1", "evidence_json='{}' WHERE id=1", "NaN, which Python's json reads"),
        ("evidence_json='{\"a\": 1e-7}' WHERE id=1", "evidence_json='{}' WHERE id=1", "a float Python spells with an exponent"),
        ("score=NULL WHERE id=1", "score=0.91 WHERE id=1", "no score, which float() fails on"),
        ("score='high' WHERE id=1", "score=0.91 WHERE id=1", "a score that is text"),
        ("entity_id='x1' WHERE id=1", "entity_id=1 WHERE id=1", "an id that is text"),
    ] {
        c.execute(&format!("UPDATE video_snapshot_suggestions SET {set}"), []).unwrap();
        python("/api/media/snapshot-suggestions?channel_id=-702&message_id=201", why).await;
        c.execute(&format!("UPDATE video_snapshot_suggestions SET {undo}"), []).unwrap();
    }
    for path in ["/api/telegram/channel-marks", "/api/channels/-702/edit", "/api/local-folders/settings", "/api/media/snapshot-suggestions"] {
        assert_eq!(get(door.addr, path, "").await.status, 401, "{path}");
    }
}

#[tokio::test]
async fn the_titles_of_videos_the_airing_calendar_and_the_review_list_are_pythons() {
    let (door, _) = start_door(&["screen_of_media", "screen_calendar", "screen_review"], false, Duration::from_secs(300)).await;
    let c = Connection::open(&door.db).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    for t in ["settings", "media", "screen_titles", "media_screen", "screen_episodes"] {
        create_table(&c, &snapshot, t);
    }
    c.execute_batch("CREATE VIEW archive_x_library_media AS SELECT * FROM media;").unwrap();
    c.execute_batch(include_str!("screen.sql")).unwrap();
    // the fixture's air days, as tools/tests/test_rust_screen.py writes them
    let days: Vec<(String, String)> = [-1, 0, 1, 2, 3, 4, 5, 6, 10, 20, 30, 60, 91, 200, 366]
        .iter()
        .map(|n: &i64| (c.query_row("SELECT strftime('%Y%m%d','now',?1)", [format!("{n:+} day")], |r| r.get(0)).unwrap(), format!("<D{n:+}>")))
        .collect();
    let expected: serde_json::Value = serde_json::from_str(include_str!("screen_expected.json")).unwrap();
    for mode in ["sfw", "nsfw"] {
        c.execute("UPDATE settings SET value=?1 WHERE key='content_mode'", [format!("\"{mode}\"")]).unwrap();
        for (path, answer) in expected[mode].as_object().unwrap() {
            let r = get(door.addr, path, AUTH).await;
            assert_eq!((r.status, r.headers["x-served-by"].as_str()), (answer[0].as_u64().unwrap() as u16, "rust"), "{mode} {path}");
            assert_eq!(r.headers["content-type"], answer[1].as_str().unwrap(), "{mode} {path}");
            assert_eq!(r.headers.get("content-disposition").map(String::as_str).unwrap_or(""), answer[2].as_str().unwrap(), "{mode} {path}");
            let mut text = String::from_utf8(r.body).unwrap();
            for (day, token) in &days {
                text = text.replace(day, token);
            }
            assert_eq!(text, answer[3].as_str().unwrap(), "{mode} {path}");
        }
    }
    // the calendar is tagged and revalidated like Python's answers
    let first = get(door.addr, "/api/screen/calendar.ics", AUTH).await;
    let again = get(door.addr, "/api/screen/calendar.ics", &format!("{AUTH}If-None-Match: {}\r\n", first.headers["etag"])).await;
    assert_eq!((again.status, again.headers["content-disposition"].as_str()), (304, "attachment; filename=\"archive-x-airing.ics\""));
    let addr = door.addr;
    let python = |path: &'static str, why: &'static str| async move {
        assert_eq!(get(addr, path, AUTH).await.headers["x-served-by"], "python", "{why}");
    };
    c.execute("UPDATE settings SET value='\"sfw\"' WHERE key='content_mode'", []).unwrap();
    python("/api/screen/of-media?ids=1,9", "a title whose lower case Python's tables decide (İ)").await;
    python("/api/screen/of-media?ids=10", "a poster that is not text").await;
    python("/api/screen/of-media?ids=1,%D9%A1", "digits of another script, which isdigit() accepts").await;
    python("/api/screen/of-media?ids=1&ids=2", "a repeated parameter").await;
    python("/api/screen/of-media?ids=99999999999999999999", "a number SQLite cannot take").await;
    python("/api/screen/calendar.ics?days=%2B3", "a sign FastAPI's int reads").await;
    python("/api/screen/calendar.ics?days=abc", "a number FastAPI refuses").await;
    python("/api/screen/calendar.ics?days=1&days=2", "a repeated parameter").await;
    c.execute("UPDATE screen_episodes SET season=1.5 WHERE name='Late'", []).unwrap();
    python("/api/screen/calendar.ics?days=100", "a season that is not a whole number").await;
    c.execute("UPDATE screen_episodes SET season=2 WHERE name='Late'", []).unwrap();
    c.execute("UPDATE screen_episodes SET air_date=substr(date('now'),1,9) || '９' WHERE name='Far'", []).unwrap();
    python("/api/screen/calendar.ics?days=365", "a full-width digit in the date, which isdigit() accepts").await;
    c.execute("UPDATE screen_episodes SET air_date=date('now','+200 day') WHERE name='Far'", []).unwrap();
    c.execute("UPDATE screen_titles SET title=x'ff' WHERE id=12", []).unwrap();
    python("/api/screen/of-media?ids=4", "a title that is not UTF-8 text").await;
    for (set, undo, why) in [
        ("candidates='not json' WHERE media_id=16", "candidates='[]' WHERE media_id=16", "candidates Python's json refuses (its 500)"),
        ("candidates='[NaN]' WHERE media_id=16", "candidates='[]' WHERE media_id=16", "NaN, which Python's json reads"),
        ("candidates='[1e-7]' WHERE media_id=16", "candidates='[]' WHERE media_id=16", "a float Python writes with an exponent"),
        ("candidates='[123456789012345678901234]' WHERE media_id=16", "candidates='[]' WHERE media_id=16", "an integer past 64 bits"),
        ("candidates=x'5b5d' WHERE media_id=16", "candidates='[]' WHERE media_id=16", "candidates stored as bytes"),
    ] {
        c.execute(&format!("UPDATE media_screen SET {set}"), []).unwrap();
        python("/api/screen/review", why).await;
        c.execute(&format!("UPDATE media_screen SET {undo}"), []).unwrap();
    }
    c.execute("UPDATE media SET filename='Line\nbreak.mkv' WHERE id=23", []).unwrap();
    python("/api/screen/review", "a file name with a line break, where Python's $ also matches").await;
    c.execute("UPDATE media SET filename=x'ff' WHERE id=23", []).unwrap();
    python("/api/screen/review", "a file name that is not UTF-8 text").await;
    c.execute("UPDATE media SET filename='a' WHERE id=23", []).unwrap();
    assert_eq!(get(addr, "/api/screen/review", AUTH).await.headers["x-served-by"], "rust");
    for path in ["/api/screen/of-media?ids=1", "/api/screen/calendar.ics", "/api/screen/review"] {
        assert_eq!(get(door.addr, path, "").await.status, 401, "{path}");
    }
}

#[tokio::test]
async fn the_thumbnail_indexer_status_is_pythons() {
    let (door, _) = start_door(&["thumbnail_index_status"], false, Duration::from_secs(300)).await;
    let c = Connection::open(&door.db).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    for t in ["settings", "jobs"] {
        create_table(&c, &snapshot, t);
    }
    c.execute("INSERT INTO settings(key,value) VALUES ('content_mode','\"sfw\"')", []).unwrap();
    // Python's own route over each set of jobs (tools/tests/test_rust_thumbnail_status.py keeps the file Python's)
    let expected: serde_json::Value = serde_json::from_str(include_str!("thumbnail_status_expected.json")).unwrap();
    for scenario in expected["scenarios"].as_array().unwrap() {
        let sql = scenario["sql"].as_str().unwrap();
        c.execute("DELETE FROM jobs", []).unwrap();
        c.execute_batch(sql).unwrap();
        for mode in ["sfw", "nsfw"] {
            c.execute("UPDATE settings SET value=?1 WHERE key='content_mode'", [format!("\"{mode}\"")]).unwrap();
            let r = get(door.addr, "/api/operations/thumbnails/status", AUTH).await;
            let answer = &scenario[mode];
            assert_eq!((r.status, r.headers["x-served-by"].as_str()), (answer[0].as_u64().unwrap() as u16, "rust"), "{mode} {sql}");
            assert_eq!(String::from_utf8(r.body).unwrap(), answer[1].as_str().unwrap(), "{mode} {sql}");
        }
    }
    let job = |set: &str| format!("DELETE FROM jobs; INSERT INTO jobs(id,job_type,status,created_at) VALUES ('j','THUMBNAIL_INDEXER','RUNNING','t'); UPDATE jobs SET {set};");
    for (set, why) in [
        ("completed='lots'", "a count int() fails on (Python's 500)"),
        ("total=1e300", "a float int() turns into a number past 64 bits"),
        ("error=x'ff'", "an error that is bytes"),
        ("current_item=x'ff'", "a current item that is bytes"),
        ("id=x'ff'", "an id that is bytes"),
        ("error=CAST(x'ff' AS TEXT)", "an error that is text but not UTF-8"),
    ] {
        c.execute_batch(&job(set)).unwrap();
        assert_eq!(get(door.addr, "/api/operations/thumbnails/status", AUTH).await.headers["x-served-by"], "python", "{why}");
    }
    assert_eq!(get(door.addr, "/api/operations/thumbnails/status", "").await.status, 401);
}

#[tokio::test]
async fn performer_and_studio_pictures_are_pythons() {
    let (door, seen) = start_door_over(&["performer_image", "studio_image"], false, Duration::from_secs(300), |c| {
        let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
        // every table, as the backend leaves the database
        for t in snapshot.as_object().unwrap().keys().filter(|t| !t.contains("_fts")) {
            if c.query_row("SELECT 1 FROM sqlite_master WHERE name=?1", [t], |_| Ok(())).is_err() {
                create_table(c, &snapshot, t);
            }
        }
        c.execute("INSERT INTO settings(key,value) VALUES ('content_mode','\"sfw\"')", []).unwrap();
        c.execute_batch(include_str!("entity_images.sql")).unwrap();
    })
    .await;
    let c = Connection::open(&door.db).unwrap();
    // Python's answers and the smaller copies it keeps (tools/tests/test_rust_entity_images.py keeps the file Python's)
    let expected: serde_json::Value = serde_json::from_str(include_str!("entity_images_expected.json")).unwrap();
    let hex = |s: &str| (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect::<Vec<u8>>();
    let cache = tempfile::tempdir().unwrap();
    for (rel, data) in expected["copies"].as_object().unwrap() {
        let path = cache.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, hex(data.as_str().unwrap())).unwrap();
    }
    *seen.cache_dir.lock().unwrap() = cache.path().display().to_string();
    let (mut answered, mut guarded) = (0, 0);
    for mode in ["sfw", "nsfw"] {
        c.execute("UPDATE settings SET value=?1 WHERE key='content_mode'", [format!("\"{mode}\"")]).unwrap();
        for case in expected["requests"].as_array().unwrap() {
            let (path, want) = (case["request"].as_str().unwrap(), &case[mode]);
            let r = get(door.addr, path, AUTH).await;
            // the route's own answers, and the front door's content guard ("Not found" for the other mode's entity, as Python's guard)
            if r.headers["x-served-by"] == "python" {
                assert!(!want["rust"].as_bool().unwrap(), "{mode} {path} went to Python");
                continue;
            }
            if want["rust"].as_bool().unwrap() {
                answered += 1;
            } else {
                guarded += 1;
                assert_eq!((r.status, String::from_utf8_lossy(&r.body).as_ref()), (404, r#"{"detail":"Not found"}"#), "{mode} {path}");
            }
            assert_eq!(r.status as u64, want["status"].as_u64().unwrap(), "{mode} {path}");
            assert_eq!(r.headers.get("content-type").map(String::as_str), want["type"].as_str(), "{mode} {path}");
            assert_eq!(r.headers.get("cache-control").map(String::as_str), want["cache"].as_str(), "{mode} {path}");
            assert_eq!(r.body, hex(want["body"].as_str().unwrap()), "{mode} {path}");
        }
    }
    assert_eq!((answered, guarded), (18, 28));
    c.execute("UPDATE settings SET value='\"sfw\"' WHERE key='content_mode'", []).unwrap();
    // a copy Python has not made yet, after the copies are gone: Python makes it
    std::fs::remove_dir_all(cache.path().join("image_derivatives")).unwrap();
    assert_eq!(get(door.addr, "/api/performers/10/image?w=240", AUTH).await.headers["x-served-by"], "python");
    assert_eq!(get(door.addr, "/api/performers/10/image", AUTH).await.headers["x-served-by"], "rust");
    // odd spellings of the id are FastAPI's
    for path in ["/api/performers/+1/image", "/api/performers/1/image/x", "/api/performers/1.0/image"] {
        assert_eq!(get(door.addr, path, AUTH).await.headers["x-served-by"], "python", "{path}");
    }
    assert_eq!(get(door.addr, "/api/performers/1/image", "").await.status, 401);
    assert_eq!(get(door.addr, "/api/studios/1/image", "").await.status, 401);
}

#[tokio::test]
async fn the_workflow_registry_and_caption_sync_state_are_pythons() {
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    let (door, _) = start_door_over(&["operations_workflows", "caption_sync_state"], false, Duration::from_secs(300), |c| {
        for t in ["settings", "media"] {
            create_table(c, &snapshot, t);
        }
        c.execute_batch("CREATE VIEW archive_x_library_media AS SELECT * FROM media;").unwrap();
        c.execute_batch(include_str!("telegram_ops.sql")).unwrap();
    })
    .await;
    let c = Connection::open(&door.db).unwrap();
    // Python's own routes behind its own content filter (tools/tests/test_rust_telegram_ops.py keeps the file Python's)
    let expected: serde_json::Value = serde_json::from_str(include_str!("telegram_ops_expected.json")).unwrap();
    for mode in ["sfw", "nsfw"] {
        c.execute("UPDATE settings SET value=?1 WHERE key='content_mode'", [format!("\"{mode}\"")]).unwrap();
        for (path, answer) in expected[mode].as_object().unwrap() {
            let r = get(door.addr, path, AUTH).await;
            assert_eq!((r.status, r.headers["x-served-by"].as_str()), (answer[0].as_u64().unwrap() as u16, "rust"), "{mode} {path}");
            assert_eq!(String::from_utf8(r.body).unwrap(), answer[1].as_str().unwrap(), "{mode} {path}");
        }
    }
    c.execute("UPDATE settings SET value='\"sfw\"' WHERE key='content_mode'", []).unwrap();
    let addr = door.addr;
    let python = |path: &'static str, why: &'static str| async move {
        assert_eq!(get(addr, path, AUTH).await.headers["x-served-by"], "python", "{why}");
    };
    python("/api/media/caption-sync?media_id=abc", "an id int() refuses, which Python reads as 0").await;
    python("/api/media/caption-sync?media_id=%2B1", "a sign int() reads").await;
    python("/api/media/caption-sync?media_id=%201", "spaces int() strips").await;
    python("/api/media/caption-sync?media_id=1&media_id=2", "a repeated parameter").await;
    c.execute("UPDATE telegram_caption_sync SET attempts=1e-7 WHERE media_id=1", []).unwrap();
    python("/api/media/caption-sync?media_id=1", "a float Python prints with an exponent").await;
    c.execute("UPDATE telegram_caption_sync SET attempts=x'00' WHERE media_id=1", []).unwrap();
    python("/api/media/caption-sync?media_id=1", "bytes").await;
    c.execute_batch("DROP TABLE telegram_caption_sync").unwrap();
    python("/api/media/caption-sync?media_id=1", "no table yet, which Python makes on its first read").await;
    for path in ["/api/operations/workflows", "/api/media/caption-sync?media_id=1"] {
        assert_eq!(get(door.addr, path, "").await.status, 401, "{path}");
    }
}

#[tokio::test]
async fn the_media_suggestions_are_pythons_and_keep_to_this_mode() {
    let snapshot: serde_json::Value = serde_json::from_str(include_str!("../../ax-db/schema/schema.json")).unwrap();
    let (door, _) = start_door_over(&["media_suggestions"], false, Duration::from_secs(300), |c| {
        for t in ["settings", "media", "performers", "studios", "video_performers", "local_video_performers", "video_studios", "metadata_suggestions"] {
            create_table(c, &snapshot, t);
        }
        c.execute_batch("CREATE VIEW archive_x_library_media AS SELECT * FROM media;").unwrap();
        c.execute_batch(include_str!("scene_review.sql")).unwrap();
    })
    .await;
    let c = Connection::open(&door.db).unwrap();
    // Python's own route behind its own content filter (tools/tests/test_rust_media_suggestions.py keeps the file Python's)
    let expected: serde_json::Value = serde_json::from_str(include_str!("media_suggestions_expected.json")).unwrap();
    let mut rust = 0;
    for mode in ["sfw", "nsfw"] {
        c.execute("UPDATE settings SET value=?1 WHERE key='content_mode'", [format!("\"{mode}\"")]).unwrap();
        for (path, answer) in expected[mode].as_object().unwrap() {
            let r = get(door.addr, path, AUTH).await;
            // 500: a payload that is not an object, which Python fails on. Video 102 in SFW: a studio that is a list or an object, which
            // Python writes with str() (the suggested-videos route leaves the same to Python).
            if answer[0] == 500 || (mode == "sfw" && path.ends_with("message_id=102")) {
                assert_eq!(r.headers["x-served-by"], "python", "{mode} {path}");
                continue;
            }
            assert_eq!((r.status, r.headers["x-served-by"].as_str()), (answer[0].as_u64().unwrap() as u16, "rust"), "{mode} {path}");
            assert_eq!(String::from_utf8(r.body).unwrap(), answer[1].as_str().unwrap(), "{mode} {path}");
            rust += 1;
        }
    }
    assert!(rust >= 50);
    c.execute("UPDATE settings SET value='\"sfw\"' WHERE key='content_mode'", []).unwrap();
    let addr = door.addr;
    let python = |path: &'static str, why: &'static str| async move {
        assert_eq!(get(addr, path, AUTH).await.headers["x-served-by"], "python", "{why}");
    };
    const ONE: &str = "/api/media/suggestions?channel_id=-501&message_id=101";
    python("/api/media/suggestions?channel_id=-501&message_id=%2B101", "a sign int() reads").await;
    python("/api/media/suggestions?channel_id=-501&message_id=%20101", "spaces int() strips").await;
    python("/api/media/suggestions?channel_id=-501&message_id=101&message_id=102", "a repeated parameter").await;
    // what Python reads or writes its own way; each is put back before the next
    for (set, undo, why) in [
        (
            "payload='{\"title\": NaN}' WHERE id=1",
            "payload=(SELECT payload FROM metadata_suggestions WHERE id=1) WHERE id=1",
            "NaN, which Python's json reads",
        ),
        ("payload='{\"title\": 1e20}' WHERE id=2", "payload='{}' WHERE id=2", "a float Python writes with an exponent"),
        ("payload='{\"thumbnail\": 1e-7}' WHERE id=2", "payload='{}' WHERE id=2", "a small float in the image"),
        ("payload='{\"site\": -0.0}' WHERE id=2", "payload='{}' WHERE id=2", "minus zero as the studio"),
        ("payload=x'7b7d' WHERE id=2", "payload='{}' WHERE id=2", "bytes"),
        ("payload=5 WHERE id=2", "payload='{}' WHERE id=2", "a number, which json.loads refuses"),
        ("score=1e-7 WHERE id=2", "score=0.5 WHERE id=2", "a score Python writes with an exponent"),
    ] {
        let before: String = c.query_row("SELECT COALESCE(CAST(payload AS TEXT),'') FROM metadata_suggestions WHERE id=1", [], |r| r.get(0)).unwrap();
        c.execute_batch(&format!("UPDATE metadata_suggestions SET {set};")).unwrap();
        python(ONE, why).await;
        if undo.starts_with("payload=(") {
            c.execute("UPDATE metadata_suggestions SET payload=?1 WHERE id=1", [before]).unwrap();
        } else {
            c.execute_batch(&format!("UPDATE metadata_suggestions SET {undo};")).unwrap();
        }
    }
    // a video numbered 0 has no suggestions for Python (`if not media_id: return []`), even with one stored under 0
    c.execute_batch("UPDATE media SET id=0 WHERE id=1; UPDATE metadata_suggestions SET video_id=0 WHERE video_id=1;").unwrap();
    let r = get(door.addr, ONE, AUTH).await;
    assert_eq!((r.headers["x-served-by"].as_str(), String::from_utf8(r.body).unwrap().as_str()), ("rust", "[]"));
    c.execute_batch("UPDATE media SET id=1 WHERE id=0; UPDATE metadata_suggestions SET video_id=1 WHERE video_id=0;").unwrap();
    c.execute_batch("UPDATE media SET id=CAST(id AS TEXT)||'x' WHERE id=1;").unwrap();
    python(ONE, "an id that is not a number").await;
    assert_eq!(get(door.addr, ONE, "").await.status, 401);
}
