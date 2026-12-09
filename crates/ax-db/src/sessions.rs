//! Login sessions, read the way the Python backend stores them (telegram_archive/core/auth.py): the `web_sessions` table
//! holds the SHA-256 hash of each token, never the token. Python creates and ends sessions. Rust looks them up, and creates the one the
//! desktop app opens at start and the ones of the sign-in page (`Writer::create_session`, `Writer::end_session`).
//!
//! One difference to keep in mind: Python slides a session's expiry forward on every use but writes the new value to the
//! database at most every 10 minutes, so the stored expiry can be up to 10 minutes behind. A session is therefore never
//! accepted here that Python would refuse, but one in its last minutes may be refused here a little early.

use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};

use crate::{Db, DbError, Writer};

/// The cookie name (config.SESSION_COOKIE).
pub const SESSION_COOKIE: &str = "session";

#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub username: String,
    /// Seconds since the Unix epoch, as stored.
    pub expires: f64,
}

/// Lower-case hex SHA-256 of the token, as `SessionStore._hash` computes it.
pub fn token_hash(token: &str) -> String {
    Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// The value of cookie `name` in a `Cookie` header. As in Starlette, the last one wins when a name is repeated.
pub fn cookie_value<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    let mut found = None;
    for pair in header.split(';') {
        if let Some((k, v)) = pair.split_once('=') {
            if k.trim() == name {
                found = Some(v.trim().trim_matches('"'));
            }
        }
    }
    found.filter(|v| !v.is_empty())
}

/// A new token, as `secrets.token_urlsafe(32)` makes one: 32 random bytes in URL-safe base64 without padding (43 characters).
pub fn new_token() -> Result<String, DbError> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|e| DbError::Open(format!("no system random source: {e}")))?;
    Ok(base64_url(&bytes))
}

fn base64_url(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

impl Writer {
    /// Start a session for `username` that lasts `ttl` seconds from `now`, stored the way `SessionStore.create` stores it. Returns the
    /// token, which goes in the cookie; only its hash is written. Python finds the new row on the session's first request (it reads
    /// the table on every lookup).
    pub async fn create_session(&self, username: &str, ttl: f64, now: f64) -> Result<String, DbError> {
        let token = new_token()?;
        let (hash, username, expires) = (token_hash(&token), username.to_string(), now + ttl);
        self.write(move |c| {
            c.execute("INSERT OR REPLACE INTO web_sessions(token_hash,username,expires) VALUES(?1,?2,?3)", rusqlite::params![hash, username, expires])
                .map(|_| ())
        })
        .await?;
        Ok(token)
    }

    /// End the session behind `token` (`SessionStore.destroy`): its row goes. Python drops its memory copy on the next lookup.
    pub async fn end_session(&self, token: &str) -> Result<(), DbError> {
        let hash = token_hash(token);
        self.write(move |c| c.execute("DELETE FROM web_sessions WHERE token_hash=?1", [hash]).map(|_| ())).await
    }
}

impl Db {
    /// The live session behind a `Cookie` header, if there is one.
    pub async fn session_for_cookie(&self, cookie_header: &str, now: f64) -> Result<Option<Session>, DbError> {
        let Some(token) = cookie_value(cookie_header, SESSION_COOKIE) else { return Ok(None) };
        let hash = token_hash(token);
        let row = self
            .read(move |c| {
                c.query_row("SELECT username, expires FROM web_sessions WHERE token_hash = ?1", [&hash], |r| Ok(Session { username: r.get(0)?, expires: r.get(1)? }))
                    .optional()
            })
            .await?;
        Ok(row.filter(|s| s.expires >= now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hash_matches_python_hashlib_sha256() {
        // python3 -c "import hashlib;print(hashlib.sha256(b'abc').hexdigest())"
        assert_eq!(token_hash("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(token_hash(""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    #[test]
    fn tokens_look_like_python_token_urlsafe() {
        // python3 -c "import base64;print(base64.urlsafe_b64encode(bytes(range(32))).rstrip(b'=').decode())"
        assert_eq!(base64_url(&(0u8..32).collect::<Vec<_>>()), "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8");
        assert_eq!(base64_url(&[0xfb, 0xff]), "-_8");
        let (a, b) = (new_token().unwrap(), new_token().unwrap());
        assert_eq!(a.len(), 43);
        assert_ne!(a, b);
        assert!(a.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'));
    }

    #[test]
    fn cookies_are_found_like_starlette_finds_them() {
        assert_eq!(cookie_value("session=abc", "session"), Some("abc"));
        assert_eq!(cookie_value("a=1; session=abc; b=2", "session"), Some("abc"));
        assert_eq!(cookie_value("a=1;session=abc", "session"), Some("abc"));
        assert_eq!(cookie_value("session=old; session=new", "session"), Some("new"), "the last one wins");
        assert_eq!(cookie_value("session=\"quoted\"", "session"), Some("quoted"));
        assert_eq!(cookie_value("xsession=abc; session2=abc", "session"), None, "names match whole");
        assert_eq!(cookie_value("session=", "session"), None);
        assert_eq!(cookie_value("", "session"), None);
        assert_eq!(cookie_value("garbage", "session"), None);
    }
}
