//! The SFW / NSFW mode, and the guard for direct links to one item of the other mode (telegram_archive/core/content_mode.py `get_mode`,
//! core/content_guard.py `hidden`). Read only.
//!
//! The lists are filtered by the temporary views every read connection has (`visibility.sql`). This covers an address typed or kept from
//! the other mode, such as `/stream/<channel>/<video>` or `/api/performers/12`: an item that exists but is not shown now is answered
//! with 404, the same as if it were not there. An item that does not exist at all is left for its route to answer.

use rusqlite::{Connection, OptionalExtension};

/// `get_mode(db) == "nsfw"`: `normalise_mode(db.setting("content_mode", "sfw"))`. The stored value is JSON, or plain text Python reads
/// as it is; anything but `nsfw` (trimmed, any case) is SFW.
pub fn nsfw(c: &Connection) -> rusqlite::Result<bool> {
    let raw: Option<String> = c.query_row("SELECT CAST(value AS TEXT) FROM main.settings WHERE key='content_mode'", [], |r| r.get(0)).optional()?.flatten();
    let Some(raw) = raw else { return Ok(false) };
    let value = match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(serde_json::Value::String(s)) => s,
        Ok(_) => return Ok(false), // str() of a number, a list, true...: never "nsfw"
        Err(_) => raw,             // not JSON: Python keeps the text
    };
    // str.strip() also takes 0x1c-0x1f as white space
    Ok(value.trim_matches(|ch: char| ch.is_whitespace() || ('\x1c'..='\x1f').contains(&ch)).eq_ignore_ascii_case("nsfw"))
}

/// One item an address names, as `content_guard.target` finds it.
#[derive(Debug, PartialEq)]
pub enum Item {
    /// A video by its channel (as the address writes it) and message.
    Video(String, i64),
    /// A photo by its channel and message.
    Photo(String, i64),
    Channel(String),
    Performer(i64),
    Studio(i64),
    /// A video by its catalogue id (a route that names it in its query; no address pattern gives it).
    Media(i64),
}

/// `-?\d+` at the start of `s`: (the digits as written, the rest).
fn signed(s: &str) -> Option<(&str, &str)> {
    let body = s.strip_prefix('-').unwrap_or(s);
    let n = body.bytes().take_while(u8::is_ascii_digit).count();
    (n > 0).then(|| s.split_at(s.len() - body.len() + n))
}

fn unsigned(s: &str) -> Option<(&str, &str)> {
    let n = s.bytes().take_while(u8::is_ascii_digit).count();
    (n > 0).then(|| s.split_at(n))
}

/// Python's `(?:/|$)` (or `(?:[/.]|$)` with `dot`): the item's address ends here or goes on; `$` also matches before a final newline.
fn ends(rest: &str, dot: bool) -> bool {
    rest.is_empty() || rest == "\n" || rest.starts_with('/') || (dot && rest.starts_with('.'))
}

/// `target` cannot read the path the way Python's patterns would; Python's own guard decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PythonDecides;

/// The item a (percent-decoded) path names. `Err(PythonDecides)`: Python's patterns could read this path differently (they take any Unicode digit,
/// and numbers of any size), so only Python's own guard can decide it.
pub fn target(path: &str) -> Result<Option<Item>, PythonDecides> {
    if !path.is_ascii() {
        return Err(PythonDecides);
    }
    let big = |s: &str| s.parse::<i64>().map_err(|_| PythonDecides);
    // ^/(?:stream|stream-cached|stream-compat|hls|api/thumb|api/play/[a-z-]+)/(-?\d+)/(\d+)(?:[/.]|$)
    let video_rest = ["/stream/", "/stream-cached/", "/stream-compat/", "/hls/", "/api/thumb/"].iter().find_map(|p| path.strip_prefix(p)).or_else(|| {
        let rest = path.strip_prefix("/api/play/")?;
        let n = rest.bytes().take_while(|b| b.is_ascii_lowercase() || *b == b'-').count();
        (n > 0).then(|| &rest[n..]).and_then(|r| r.strip_prefix('/'))
    });
    if let Some(rest) = video_rest {
        if let Some((channel, rest)) = signed(rest) {
            if let Some((message, rest)) = rest.strip_prefix('/').and_then(unsigned) {
                if ends(rest, true) {
                    return Ok(Some(Item::Video(channel.to_string(), big(message)?)));
                }
            }
        }
    }
    // ^/api/photos/(-?\d+)/(\d+)(?:/|$)
    if let Some(rest) = path.strip_prefix("/api/photos/") {
        if let Some((channel, rest)) = signed(rest) {
            if let Some((message, rest)) = rest.strip_prefix('/').and_then(unsigned) {
                if ends(rest, false) {
                    return Ok(Some(Item::Photo(channel.to_string(), big(message)?)));
                }
            }
        }
    }
    // ^/api/channels/(-?\d+)(?:/|$)
    if let Some((channel, rest)) = path.strip_prefix("/api/channels/").and_then(signed) {
        if ends(rest, false) {
            return Ok(Some(Item::Channel(channel.to_string())));
        }
    }
    // ^/api/(performers|studios)/(\d+)(?:/|$)
    for (prefix, make) in [("/api/performers/", Item::Performer as fn(i64) -> Item), ("/api/studios/", Item::Studio)] {
        if let Some((id, rest)) = path.strip_prefix(prefix).and_then(unsigned) {
            if ends(rest, false) {
                return Ok(Some(make(big(id)?)));
            }
        }
    }
    Ok(None)
}

/// Does the item exist, in the real tables (`main.`) or as the current mode shows it (the temporary views)?
fn exists(c: &Connection, item: &Item, shown: bool) -> rusqlite::Result<bool> {
    let schema = if shown { "" } else { "main." };
    let found = match item {
        Item::Video(ch, msg) => {
            c.query_row(&format!("SELECT 1 FROM {schema}media WHERE source_channel=?1 AND source_message_id=?2 LIMIT 1"), rusqlite::params![ch, msg], |_| Ok(()))
        }
        Item::Photo(ch, msg) => {
            c.query_row(&format!("SELECT 1 FROM {schema}photo_library_items WHERE channel_id=?1 AND message_id=?2 LIMIT 1"), rusqlite::params![ch, msg], |_| Ok(()))
        }
        Item::Channel(ch) => c.query_row(&format!("SELECT 1 FROM {schema}channels WHERE telegram_id=?1 LIMIT 1"), [ch], |_| Ok(())),
        Item::Performer(id) => c.query_row(&format!("SELECT 1 FROM {schema}performers WHERE id=?1 LIMIT 1"), [id], |_| Ok(())),
        Item::Studio(id) => c.query_row(&format!("SELECT 1 FROM {schema}studios WHERE id=?1 LIMIT 1"), [id], |_| Ok(())),
        Item::Media(id) => c.query_row(&format!("SELECT 1 FROM {schema}media WHERE id=?1 LIMIT 1"), [id], |_| Ok(())),
    };
    Ok(found.optional()?.is_some())
}

/// `content_guard.media_hidden` and the like: does the item exist, but not in the current mode? Needs a connection with the visibility views.
pub fn item_hidden(c: &Connection, item: &Item) -> rusqlite::Result<bool> {
    Ok(exists(c, item, false)? && !exists(c, item, true)?)
}

/// `content_guard.hidden`: does the path name an item that exists but is not shown in the current mode? `None` when only Python can
/// tell (see `target`). Needs a connection with the visibility views.
pub fn hidden(c: &Connection, path: &str) -> rusqlite::Result<Option<bool>> {
    match target(path) {
        Err(PythonDecides) => Ok(None),
        Ok(None) => Ok(Some(false)),
        Ok(Some(item)) => Ok(Some(exists(c, &item, false)? && !exists(c, &item, true)?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_read_like_the_python_patterns() {
        let v = |c: &str, m| Ok(Some(Item::Video(c.into(), m)));
        assert_eq!(target("/stream/-1001/5"), v("-1001", 5));
        assert_eq!(target("/stream-cached/7/5/x"), v("7", 5));
        assert_eq!(target("/hls/7/5.m3u8"), v("7", 5));
        assert_eq!(target("/api/thumb/-007/5"), v("-007", 5), "the channel as written");
        assert_eq!(target("/api/play/progress-x/7/5"), v("7", 5));
        assert_eq!(target("/stream/7/5\n"), v("7", 5), "$ before a final newline");
        assert_eq!(target("/api/photos/7/5.jpg"), Ok(None), "no dot for photos");
        assert_eq!(target("/api/photos/-7/5/preview"), Ok(Some(Item::Photo("-7".into(), 5))));
        assert_eq!(target("/api/channels/-1001"), Ok(Some(Item::Channel("-1001".into()))));
        assert_eq!(target("/api/channels/-1001/videos"), Ok(Some(Item::Channel("-1001".into()))));
        assert_eq!(target("/api/performers/12/videos"), Ok(Some(Item::Performer(12))));
        assert_eq!(target("/api/studios/3"), Ok(Some(Item::Studio(3))));
        for none in
            ["/api/performers/-12", "/api/performers/x", "/api/performers/12x", "/api/play/7/5", "/api/play/A/7/5", "/streams/7/5", "/stream/7/-5", "/stream/7", "/api/performers"]
        {
            assert_eq!(target(none), Ok(None), "{none}");
        }
        assert_eq!(target("/api/performers/١٢"), Err(PythonDecides), "Python's \\d takes other digits");
        assert_eq!(target("/stream/7/99999999999999999999"), Err(PythonDecides), "Python's int has no limit");
    }

    fn db(mode: Option<&str>) -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT)").unwrap();
        if let Some(m) = mode {
            c.execute("INSERT INTO settings VALUES ('content_mode', ?1)", [m]).unwrap();
        }
        c
    }

    #[test]
    fn the_mode_reads_like_get_mode() {
        assert!(!nsfw(&db(None)).unwrap());
        assert!(nsfw(&db(Some("\"nsfw\""))).unwrap());
        assert!(nsfw(&db(Some("\" NSFW \""))).unwrap());
        assert!(nsfw(&db(Some("nsfw"))).unwrap(), "plain text Python reads as it is");
        assert!(!nsfw(&db(Some("\"sfw\""))).unwrap());
        assert!(!nsfw(&db(Some("1"))).unwrap());
        assert!(!nsfw(&db(Some("[\"nsfw\"]"))).unwrap());
        assert!(!nsfw(&db(Some("null"))).unwrap());
        assert!(nsfw(&db(Some("\"\\u001cnsfw\\n\""))).unwrap(), "Python strips 0x1c too");
    }
}
