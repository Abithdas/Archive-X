//! `/ws`, the live updates, while this front door runs the jobs: the status `/api/status` answers (`jobs_status.rs`), sent when it
//! changed, as Python's `websocket` route in `web/routes_settings.py` sends it. Python's is built from its own job manager, which does
//! not run then, so its pause, queue and runs would never move.
//!
//! Only a connection Python would accept is answered here: a valid session, no other site's `Origin`, the desktop guard passed, and a
//! well-formed handshake. Any other goes on to the backend, which refuses it and writes why to its log, as before.
//!
//! The loop, as Python's: every `OPERATIONS_WEBSOCKET_INTERVAL_SECONDS` (0.25 s) the session is looked at again (gone: closed with
//! 4401), the status is made (shared with `/api/status` for `OPERATIONS_STATUS_CACHE_SECONDS`, 0.25 s), and it is sent when it differs
//! from the last one sent in more than the watchdog's heartbeat ages, or 10 s after the last send, as a heartbeat. A status that cannot
//! be made closes the connection as an error (1011), as an exception in Python's loop does. When the manager stops being this front
//! door's (the app is stopping) the connection is closed as a restart (1012), and the page connects again.

use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use hyper::header::{HeaderMap, HeaderValue, CONNECTION, HOST, ORIGIN, UPGRADE};
use hyper::{Method, Request, Response, StatusCode};
use serde_json::Value;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use crate::auth::Auth;
use crate::jobs::JobsSlot;
use crate::proxy::Body;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};

/// `OPERATIONS_WEBSOCKET_INTERVAL_SECONDS`.
pub const INTERVAL: Duration = Duration::from_millis(250);
/// `OPERATIONS_STATUS_CACHE_SECONDS`.
pub const STATUS_MAX_AGE: f64 = 0.25;
/// An unchanged status is sent again after this long, so an idle library is told apart from a half-open connection.
pub const HEARTBEAT: Duration = Duration::from_secs(10);

/// The session is gone (Python's `ws.close(code=4401)`).
const SIGNED_OUT: u16 = 4401;

/// Whether the request is a well-formed WebSocket handshake for `/ws`; its `Sec-WebSocket-Key` when it is.
pub fn handshake_key(method: &Method, path: &str, headers: &HeaderMap) -> Option<String> {
    if method != Method::GET || path != "/ws" {
        return None;
    }
    let has = |name, token: &str| headers.get_all(name).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).any(|t| t.trim().eq_ignore_ascii_case(token));
    if !has(UPGRADE, "websocket") || !has(CONNECTION, "upgrade") {
        return None;
    }
    if headers.get("sec-websocket-version").and_then(|v| v.to_str().ok()).map(str::trim) != Some("13") {
        return None;
    }
    headers.get("sec-websocket-key").and_then(|v| v.to_str().ok()).map(str::trim).filter(|k| !k.is_empty()).map(str::to_string)
}

/// Python's origin check: an `Origin` that is sent must name the host the request was sent to (`urlsplit(origin).netloc`).
pub fn same_origin(headers: &HeaderMap) -> bool {
    let origin = headers.get(ORIGIN).and_then(|v| v.to_str().ok()).unwrap_or("");
    if origin.is_empty() {
        return true;
    }
    let host = headers.get(HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    let netloc = origin.split_once("//").map(|(_, rest)| rest).unwrap_or("");
    let netloc = netloc.split(['/', '?', '#']).next().unwrap_or("");
    netloc.eq_ignore_ascii_case(host)
}

/// The status without the watchdog's heartbeat ages (keys ending in `_age`), as `steady_status_json` compares it.
pub fn steady(text: &str) -> Option<Value> {
    fn without_ages(v: &Value) -> Value {
        match v {
            Value::Object(m) => Value::Object(m.iter().filter(|(k, _)| !k.ends_with("_age")).map(|(k, v)| (k.clone(), without_ages(v))).collect()),
            Value::Array(a) => Value::Array(a.iter().map(without_ages).collect()),
            other => other.clone(),
        }
    }
    let mut v: Value = serde_json::from_str(text).ok()?;
    if let Some(w) = v.get_mut("watchdogs") {
        *w = without_ages(w);
    }
    Some(v)
}

/// Accept the connection (101) and serve it on its own task.
pub fn accept(req: Request<hyper::body::Incoming>, key: &str, auth: Auth, jobs: JobsSlot) -> Response<Body> {
    let headers = req.headers().clone();
    let upgrade = hyper::upgrade::on(req);
    tokio::spawn(async move {
        match upgrade.await {
            Ok(upgraded) => {
                let ws = WebSocketStream::from_raw_socket(hyper_util::rt::TokioIo::new(upgraded), Role::Server, None).await;
                serve(ws, &headers, auth, jobs).await;
            }
            Err(e) => tracing::warn!("the live updates connection could not be taken over: {e}"),
        }
    });
    let mut resp = Response::new(Full::new(Bytes::new()).map_err(|n| match n {}).boxed());
    *resp.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let h = resp.headers_mut();
    h.insert(UPGRADE, HeaderValue::from_static("websocket"));
    h.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
    if let Ok(v) = HeaderValue::from_str(&derive_accept_key(key.as_bytes())) {
        h.insert("sec-websocket-accept", v);
    }
    resp
}

async fn serve<S>(mut ws: WebSocketStream<S>, headers: &HeaderMap, auth: Auth, jobs: JobsSlot)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut last: Option<Value> = None;
    let mut last_sent: Option<Instant> = None;
    let close = |code: u16, why: &'static str| Message::Close(Some(CloseFrame { code: CloseCode::from(code), reason: why.into() }));
    loop {
        let Some(running) = crate::jobs::running(&jobs).filter(|j| !j.manager.stopped()) else {
            let _ = ws.send(close(1012, "the job manager stopped")).await;
            return;
        };
        if auth.require(headers).await.is_err() {
            let _ = ws.send(close(SIGNED_OUT, "")).await;
            return;
        }
        let Some(text) = crate::jobs_status::status_text(running, STATUS_MAX_AGE).await else {
            let _ = ws.send(close(1011, "")).await;
            return;
        };
        let now = steady(&text);
        if now != last || last_sent.is_none_or(|at| at.elapsed() >= HEARTBEAT) {
            if ws.send(Message::text(text)).await.is_err() {
                return;
            }
            last = now;
            last_sent = Some(Instant::now());
        }
        // what the page sends is not read by Python's route; here it is read only to see the connection end (and to answer pings)
        tokio::select! {
            _ = tokio::time::sleep(INTERVAL) => {}
            msg = ws.next() => match msg {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                Some(Ok(_)) => {}
            },
        }
    }
}

/// Whether the page's connection is answered here.
pub fn served_here(state_jobs: &JobsSlot) -> bool {
    crate::jobs::running(state_jobs).is_some_and(|j| !j.manager.stopped())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in pairs {
            m.append(*k, HeaderValue::from_static(v));
        }
        m
    }

    #[test]
    fn only_a_well_formed_handshake_for_ws_is_taken() {
        let good = [("upgrade", "websocket"), ("connection", "keep-alive, Upgrade"), ("sec-websocket-version", "13"), ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")]; // gitleaks:allow (RFC 6455's example nonce)
        assert_eq!(handshake_key(&Method::GET, "/ws", &h(&good)).as_deref(), Some("dGhlIHNhbXBsZSBub25jZQ=="));
        assert_eq!(handshake_key(&Method::POST, "/ws", &h(&good)), None);
        assert_eq!(handshake_key(&Method::GET, "/wss", &h(&good)), None);
        assert_eq!(handshake_key(&Method::GET, "/ws", &h(&good[1..])), None, "no Upgrade");
        assert_eq!(handshake_key(&Method::GET, "/ws", &h(&[good[0], good[2], good[3]])), None, "no Connection: upgrade");
        assert_eq!(handshake_key(&Method::GET, "/ws", &h(&[good[0], good[1], ("sec-websocket-version", "8"), good[3]])), None);
        assert_eq!(handshake_key(&Method::GET, "/ws", &h(&good[..3])), None, "no key");
        assert_eq!(derive_accept_key(b"dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=", "RFC 6455's example");
    }

    #[test]
    fn the_origin_must_name_the_host() {
        assert!(same_origin(&h(&[("host", "127.0.0.1:5000")])), "no Origin");
        assert!(same_origin(&h(&[("host", "127.0.0.1:5000"), ("origin", "http://127.0.0.1:5000")])));
        assert!(same_origin(&h(&[("host", "Archive.Test"), ("origin", "https://archive.test/")])));
        assert!(!same_origin(&h(&[("host", "127.0.0.1:5000"), ("origin", "http://127.0.0.1:5001")])));
        assert!(!same_origin(&h(&[("host", "127.0.0.1:5000"), ("origin", "http://evil.test")])));
        assert!(!same_origin(&h(&[("host", "127.0.0.1:5000"), ("origin", "null")])));
    }

    #[test]
    fn the_heartbeat_ages_do_not_count_as_a_change() {
        let a = r#"{"paused":false,"watchdogs":{"jobs":[{"name":"j","last_heartbeat_age":1.5,"state":"HEALTHY"}],"loop_age":0.1},"x_age":1}"#;
        let b = r#"{"paused":false,"watchdogs":{"jobs":[{"name":"j","last_heartbeat_age":9.0,"state":"HEALTHY"}],"loop_age":2.0},"x_age":1}"#;
        assert_eq!(steady(a), steady(b));
        let c = r#"{"paused":false,"watchdogs":{"jobs":[{"name":"j","last_heartbeat_age":1.5,"state":"STALLED"}]},"x_age":1}"#;
        assert_ne!(steady(a), steady(c));
        let d = r#"{"paused":false,"watchdogs":{"jobs":[{"name":"j","last_heartbeat_age":1.5,"state":"HEALTHY"}],"loop_age":0.1},"x_age":2}"#;
        assert_ne!(steady(a), steady(d), "only the watchdog's ages are left out");
    }
}
