//! `GET /api/performers/{id}/image` and `GET /api/studios/{id}/image` (routes_entity_pages.py `performer_image`, `studio_image`): the
//! picture stored with a performer or studio, or a smaller copy of it for `?w=`.
//!
//! Answered here: the stored picture (`*_image_cache`, when its URL is still the entity's), a smaller copy Python already made
//! (`image_derivatives.derive`'s file, named by the SHA-1 of the stored bytes), and a performer with neither a picture nor a URL (Python's
//! 404). Python answers the rest: a copy not made yet (Pillow makes it and keeps it, so the next request is served here), a picture
//! whose cache is gone or stale (Python repairs it from disk, or a studio fetches it again), an entity the mode hides (the content
//! guard), and any value read in a way only Python's types decide.

use std::path::{Path, PathBuf};

use ax_db::rusqlite::types::ValueRef;
use ax_db::rusqlite::OptionalExtension;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::header::{CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE};
use hyper::{Response, StatusCode};
use sha1::{Digest, Sha1};

use crate::auth::json_error;
use crate::native::{query_params, Native};
use crate::proxy::Body;

/// `image_derivatives.ALLOWED_WIDTHS`
const ALLOWED_WIDTHS: [u32; 6] = [160, 240, 320, 480, 640, 960];

/// `requested_width(request.query_params.get("w"))`: `Some(0)` serves the stored picture, `None` leaves the request to Python (a
/// spelling `int()` might read: signs, spaces, underscores, other scripts' digits).
fn requested_width(value: Option<&str>) -> Option<u32> {
    let Some(v) = value else { return Some(0) };
    if v.is_empty() {
        return Some(0); // int("") fails: the stored picture
    }
    if !v.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // a number too long for u32 is not an allowed width either
    let width = v.parse::<u32>().unwrap_or(0);
    Some(if ALLOWED_WIDTHS.contains(&width) { width } else { 0 })
}

/// What the stored rows say.
enum Stored {
    /// Not in this mode's table: Python (its content guard or its "not found").
    Missing,
    /// The stored bytes and their type.
    Picture(Vec<u8>, String),
    /// Nothing stored, or stored for another URL; the entity's URL (stripped).
    Empty(String),
}

/// `str(value or "")` for a text column; `None` for bytes, numbers and text that is not UTF-8.
fn text_or_empty(v: ValueRef<'_>) -> Option<String> {
    match v {
        ValueRef::Null => Some(String::new()),
        ValueRef::Text(t) => Some(std::str::from_utf8(t).ok()?.to_string()),
        _ => None,
    }
}

/// Python's `_cached_image`, on the mode's view of `performers` or `studios`.
fn stored(c: &ax_db::rusqlite::Connection, studio: bool, id: i64) -> ax_db::rusqlite::Result<Option<Stored>> {
    let (entity_sql, cache_sql) = if studio {
        ("SELECT id,image,image_locked,name FROM studios WHERE id=?", "SELECT url,mime,data FROM studio_image_cache WHERE studio_id=?")
    } else {
        ("SELECT id,image FROM performers WHERE id=?", "SELECT url,mime,data FROM performer_image_cache WHERE performer_id=?")
    };
    let image = c.query_row(entity_sql, [id], |r| Ok(text_or_empty(r.get_ref(1)?))).optional()?;
    let Some(image) = image else { return Ok(Some(Stored::Missing)) };
    let Some(image) = image else { return Ok(None) };
    let url = ax_core::scene_parser::py_strip(&image).to_string();
    let cached = c
        .query_row(cache_sql, [id], |r| {
            let data = match r.get_ref(2)? {
                // `cached["data"]` is falsy: nothing stored
                ValueRef::Null => Some(None),
                ValueRef::Blob([]) => Some(None),
                ValueRef::Blob(b) => Some(Some(b.to_vec())),
                // text (bytes() of it fails), numbers (bytes(5) is five zero bytes): Python's
                _ => None,
            };
            Ok((text_or_empty(r.get_ref(0)?), text_or_empty(r.get_ref(1)?), data))
        })
        .optional()?;
    let Some((cached_url, mime, data)) = cached else { return Ok(Some(Stored::Empty(url))) };
    let (Some(cached_url), Some(mime), Some(data)) = (cached_url, mime, data) else { return Ok(None) };
    match data {
        Some(bytes) if url.is_empty() || cached_url == url => {
            let mime = if mime.is_empty() { "image/jpeg".to_string() } else { mime };
            Ok(Some(Stored::Picture(bytes, mime)))
        }
        _ => Ok(Some(Stored::Empty(url))),
    }
}

/// `image_derivatives._cache_path` for each extension `derive` looks for, in its order.
fn copies(cache_root: &Path, master: &[u8], width: u32) -> [(PathBuf, &'static str); 2] {
    let digest: String = Sha1::digest(master).iter().map(|b| format!("{b:02x}")).collect();
    let dir = cache_root.join("image_derivatives").join(&digest[..2]);
    [(dir.join(format!("{digest}.w{width}.jpg")), "image/jpeg"), (dir.join(format!("{digest}.w{width}.png")), "image/png")]
}

/// The copy `derive` would send, when it is already made (`is_file()` and more than 64 bytes); `None` when Python has to make it.
fn made_copy(cache_root: &Path, master: &[u8], width: u32) -> Option<(Vec<u8>, &'static str)> {
    for (path, mime) in copies(cache_root, master, width) {
        if path.metadata().map(|m| m.is_file() && m.len() > 64).unwrap_or(false) {
            return Some((std::fs::read(&path).ok()?, mime));
        }
    }
    None
}

/// Starlette's `Response(data, media_type=mime)`: a `text/` type gains `; charset=utf-8`, and a type that is not plain ASCII would
/// fail to encode. Both go to Python.
fn plain_media_type(mime: &str) -> bool {
    !mime.starts_with("text/") && mime.bytes().all(|b| (0x20..0x7f).contains(&b))
}

impl Native {
    /// GET /api/performers/{id}/image, GET /api/studios/{id}/image
    pub(crate) async fn entity_image(&self, studio: bool, id: i64, query: Option<&str>) -> Option<Response<Body>> {
        let params = query_params(query)?;
        let width = requested_width(params.get("w").map(String::as_str))?;
        let found = self.db.read(move |c| stored(c, studio, id)).await.map_err(|e| tracing::warn!("entity image lookup: {e}")).ok()??;
        let (master, mime) = match found {
            Stored::Missing => return None,
            Stored::Picture(bytes, mime) => (bytes, mime),
            // no URL to repair from: the performer's 404 (a studio first tries its providers, in Python)
            Stored::Empty(url) if url.is_empty() && !studio => return Some(json_error(StatusCode::NOT_FOUND, "Performer image is not cached locally")),
            Stored::Empty(_) => return None,
        };
        let (data, mime) = if width == 0 {
            (master, mime)
        } else {
            let (_, cache_root) = self.photo_roots().await?;
            let (data, mime) = tokio::task::spawn_blocking(move || made_copy(&cache_root, &master, width)).await.ok()??;
            (data, mime.to_string())
        };
        if !plain_media_type(&mime) {
            return None;
        }
        // studio artwork can change behind the same URL, so the browser asks again (Python's own comment)
        let cache = if studio { "private,no-cache,must-revalidate" } else { "public,max-age=86400" };
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_LENGTH, data.len())
            .header(CONTENT_TYPE, mime)
            .header(CACHE_CONTROL, cache)
            .body(Full::new(Bytes::from(data)).map_err(|n| match n {}).boxed())
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths_are_read_like_requested_width() {
        assert_eq!(requested_width(None), Some(0));
        assert_eq!(requested_width(Some("")), Some(0));
        assert_eq!(requested_width(Some("240")), Some(240));
        assert_eq!(requested_width(Some("0240")), Some(240), "int() takes leading zeros");
        assert_eq!(requested_width(Some("96")), Some(0), "not an allowed width: the stored picture");
        assert_eq!(requested_width(Some("99999999999999999999")), Some(0));
        assert_eq!(requested_width(Some("0")), Some(0));
        assert_eq!(requested_width(Some(" 240")), None, "int() strips spaces: Python");
        assert_eq!(requested_width(Some("+240")), None);
        assert_eq!(requested_width(Some("abc")), None);
    }

    #[test]
    fn the_copy_is_named_by_the_sha1_of_the_stored_bytes() {
        // python3 -c "import hashlib;print(hashlib.sha1(b'abc').hexdigest())"
        let [(jpg, a), (png, b)] = copies(Path::new("/c"), b"abc", 240);
        assert_eq!(jpg, Path::new("/c/image_derivatives/a9/a9993e364706816aba3e25717850c26c9cd0d89d.w240.jpg"));
        assert_eq!(png, Path::new("/c/image_derivatives/a9/a9993e364706816aba3e25717850c26c9cd0d89d.w240.png"));
        assert_eq!((a, b), ("image/jpeg", "image/png"));
    }
}
