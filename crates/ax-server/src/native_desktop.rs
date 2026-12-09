//! `/desktop/session`, the desktop app's start-up hand-off (`desktop_session` in telegram_archive/core/desktop_mode.py).
//!
//! The app's window opens `/desktop/session?token=<launch secret>` once. The answer starts a normal web session (no login screen in
//! the desktop app), sets the guard cookie, and is a small page that moves the window on to the landing page. A 302 would not do:
//! the window opens this URL from its own origin, so the browser would treat the redirect as cross-site and leave out the
//! `SameSite=Strict` cookies; a page that navigates itself starts a fresh same-site navigation.
//!
//! Python answers instead when the front door has no launch secret, when the landing page or the user name cannot be read, or when
//! the session cannot be written.

use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::header::{CACHE_CONTROL, CONTENT_TYPE, SET_COOKIE};
use hyper::{Response, StatusCode};
use serde_json::Value;

use crate::auth::json_error;
use crate::native::{query_params, Native};
use crate::proxy::Body;

/// config.SESSION_TTL_SECONDS.
pub const SESSION_TTL_SECONDS: u64 = 30 * 24 * 3600;
/// auth.DEFAULT_WEB_USERNAME.
const DEFAULT_WEB_USERNAME: &str = "admin";

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `html.escape(s, quote=True)`.
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#x27;")
}

/// `_handoff_page()` for this landing path.
pub fn handoff_page(target: &str) -> String {
    format!(
        "<!doctype html><meta charset=\"utf-8\"><title>Archive X</title><meta http-equiv=\"refresh\" content=\"0;url={}\"><style>html{{background:#232833}}</style><script>location.replace({})</script>",
        html_escape(target),
        python_json_string(target)
    )
}

/// `json.dumps(s)` for a string: non-ASCII as `\uXXXX`, as Python writes it by default.
fn python_json_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Python's `str(db.setting("web_username") or "admin")`, or `None` for a stored value that is not plain text (Python answers then).
pub fn username(value: &Value) -> Option<String> {
    match value {
        Value::Null => Some(DEFAULT_WEB_USERNAME.into()),
        Value::String(s) if s.is_empty() => Some(DEFAULT_WEB_USERNAME.into()),
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// The `Set-Cookie` value Starlette writes for these options.
pub fn cookie(name: &str, value: &str, secure: bool) -> String {
    format!("{name}={value}; HttpOnly; Max-Age={SESSION_TTL_SECONDS}; Path=/; SameSite=strict{}", if secure { "; Secure" } else { "" })
}

impl Native {
    /// The landing path Python's `landing()` gives, asked of the backend once. `None` when the backend is not in desktop mode.
    async fn desktop_landing(&self) -> Option<String> {
        if let Some(l) = self.desktop_landing.lock().unwrap().clone() {
            return Some(l);
        }
        let v = self.proxy.internal_json("/internal/provider-keys").await.ok()?;
        let landing = v.get("desktop_landing")?.as_str()?.to_string();
        *self.desktop_landing.lock().unwrap() = Some(landing.clone());
        Some(landing)
    }

    /// `None`: Python answers this request.
    pub(crate) async fn desktop_session(&self, query: Option<&str>, secret: Option<&str>, tls: bool) -> Option<Response<Body>> {
        let secret = secret.filter(|s| !s.is_empty())?;
        let params = query_params(query)?;
        let token = params.get("token").map(String::as_str).unwrap_or("");
        if token.is_empty() || !same(token, secret) {
            return Some(json_error(StatusCode::FORBIDDEN, "Invalid desktop token"));
        }
        let landing = self.desktop_landing().await?;
        let stores = self.settings_stores().await?;
        let stored = self
            .db
            .read(move |c| {
                Ok(ax_db::settings::get_read_only(c, &stores, "web_username", Value::Null)
                    .map_err(|e| tracing::warn!("setting web_username: {e}"))
                    .ok()
                    .flatten())
            })
            .await
            .map_err(|e| tracing::error!("desktop session: {e}"))
            .ok()??;
        let user = username(&stored)?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        let session = match self.writer.create_session(&user, SESSION_TTL_SECONDS as f64, now).await {
            Ok(t) => t,
            Err(e) => {
                tracing::error!("desktop session could not be stored: {e}");
                return None;
            }
        };
        let guard = crate::desktop_guard::cookie_value(secret);
        Some(
            Response::builder()
                .status(StatusCode::OK)
                .header(CACHE_CONTROL, "no-store")
                .header(CONTENT_TYPE, "text/html; charset=utf-8")
                // As in Python, the session cookie is Secure only over https; the guard cookie never is.
                .header(SET_COOKIE, cookie(ax_db::sessions::SESSION_COOKIE, &session, tls))
                .header(SET_COOKIE, cookie("ax_desktop", &guard, false))
                .body(Full::new(Bytes::from(handoff_page(&landing))).map_err(|n| match n {}).boxed())
                .unwrap(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_matches_python() {
        // python3 -c "import os;os.environ['ARCHIVE_X_DESKTOP_LANDING']='/a?b=\"1\"&c=é';from telegram_archive.core import desktop_mode as d;print(d._handoff_page())"
        assert_eq!(
            handoff_page("/"),
            "<!doctype html><meta charset=\"utf-8\"><title>Archive X</title><meta http-equiv=\"refresh\" content=\"0;url=/\"><style>html{background:#232833}</style><script>location.replace(\"/\")</script>"
        );
        assert_eq!(
            handoff_page("/a?b=\"1\"&c=é'<"),
            "<!doctype html><meta charset=\"utf-8\"><title>Archive X</title><meta http-equiv=\"refresh\" content=\"0;url=/a?b=&quot;1&quot;&amp;c=é&#x27;&lt;\"><style>html{background:#232833}</style><script>location.replace(\"/a?b=\\\"1\\\"&c=\\u00e9'<\")</script>"
        );
    }

    #[test]
    fn the_user_name_falls_back_like_python() {
        assert_eq!(username(&Value::Null).as_deref(), Some("admin"));
        assert_eq!(username(&Value::String(String::new())).as_deref(), Some("admin"));
        assert_eq!(username(&Value::String("me".into())).as_deref(), Some("me"));
        assert_eq!(username(&serde_json::json!(5)), None);
    }

    #[test]
    fn cookies_read_like_starlette_writes_them() {
        assert_eq!(cookie("session", "TOK", false), "session=TOK; HttpOnly; Max-Age=2592000; Path=/; SameSite=strict");
        assert_eq!(cookie("s", "T", true), "s=T; HttpOnly; Max-Age=2592000; Path=/; SameSite=strict; Secure");
    }
}
