//! `GET /api/library`: the Videos page's list, answered by the front door (a port of `library()` in telegram_archive/web/routes_settings.py).
//!
//! Handled here: the search text (`q`: its words as full-text prefixes, or LIKE when there is no index or no word), the structured filters
//! (channels, resolution, studio, performer, tag, dates, favourites, one message id), the eight sort orders and paging. Declined (the request
//! goes on to Python): any parameter written in a way Python's `int()` or `str` handling would read differently from the plain forms handled here.

use std::collections::HashMap;

use ax_config::pyfmt::py_strip;
use ax_db::rusqlite::types::Value as Sql;
use ax_db::rusqlite::Connection;
use hyper::{HeaderMap, Response, StatusCode};
use serde_json::{Map, Value};

use crate::auth::json_error;
use crate::native::{csv_list, fts_prefix, fts_ready, merged_performers, name_lists, query_params, rows_with, settled_words, strings, truthy, Native};
use crate::optimize::json_response;
use crate::proxy::Body;

struct Request {
    search: String,
    page: i64,
    per: i64,
    channels: Vec<String>,
    sort: &'static str,
    resolution: String,
    studio: String,
    performer: String,
    tag: String,
    date_from: String,
    date_to: String,
    favorites: bool,
    message_id: Option<i64>,
}

/// A plain integer as Python's `int()` reads it (optional minus, ASCII digits); anything else is Python's to judge.
fn plain_int(v: &str) -> Option<i64> {
    let digits = v.strip_prefix('-').unwrap_or(v);
    if digits.is_empty() || digits.len() > 9 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    v.parse().ok()
}

const SORTS: &[(&str, &str)] = &[
    ("date_desc", "COALESCE(NULLIF(m.upload_date,''),m.created_at) DESC, m.id DESC"),
    ("date_asc", "COALESCE(NULLIF(m.upload_date,''),m.created_at) ASC, m.id ASC"),
    ("size_desc", "m.size DESC, m.id DESC"),
    ("dur_desc", "m.duration DESC, m.id DESC"),
    ("name_asc", "m.filename COLLATE NOCASE ASC, m.id ASC"),
    (
        "studio_asc",
        "(SELECT MIN(s.name) FROM video_studios vs JOIN studios s ON s.id=vs.studio_id WHERE vs.video_id=m.id) COLLATE NOCASE ASC, m.upload_date DESC, m.id DESC",
    ),
    (
        "performer_asc",
        "(SELECT MIN(p.name) FROM video_performers vp JOIN performers p ON p.id=vp.performer_id WHERE vp.video_id=m.id) COLLATE NOCASE ASC, m.upload_date DESC, m.id DESC",
    ),
    (
        "tag_asc",
        "(SELECT MIN(t.name) FROM video_tags vt JOIN tags t ON t.id=vt.tag_id WHERE vt.video_id=m.id) COLLATE NOCASE ASC, m.upload_date DESC, m.id DESC",
    ),
];

fn parse(params: &HashMap<String, String>) -> Option<Request> {
    let search = py_strip(params.get("q").map(String::as_str).unwrap_or("")).to_string();
    if !settled_words(&search) {
        return None;
    }
    let page = match params.get("page") {
        None => 0,
        Some(v) => plain_int(v)?.max(0),
    };
    let per = match params.get("per") {
        None => 48,
        Some(v) => plain_int(v)?.clamp(1, 48),
    };
    // Python splits on "," and strips each piece with str.strip(); non-ASCII text is left to Python.
    let raw_channels = params.get("channels").map(String::as_str).unwrap_or("");
    if !raw_channels.is_ascii() {
        return None;
    }
    let channels: Vec<String> = raw_channels.split(',').map(|x| x.trim()).filter(|x| !x.is_empty()).map(str::to_string).collect();
    let sort_name = params.get("sort").map(String::as_str).unwrap_or("date_desc");
    let sort = SORTS.iter().find(|(n, _)| *n == sort_name).map(|(n, _)| *n).unwrap_or("date_desc");
    let text = |k: &str| params.get(k).map(|v| v.trim().to_string()).unwrap_or_default();
    for k in ["studio", "performer", "tag"] {
        if !text(k).is_ascii() {
            return None; // str.strip() and LIKE both fold non-ASCII differently from this side
        }
    }
    let message = text("message_id");
    let message_id = {
        let digits = message.trim_start_matches('-');
        if !message.is_ascii() || message.starts_with("--") {
            return None;
        }
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            Some(plain_int(&message)?)
        } else {
            None
        }
    };
    Some(Request {
        search,
        page,
        per,
        channels,
        sort,
        resolution: params.get("resolution").cloned().unwrap_or_default(),
        studio: text("studio"),
        performer: text("performer"),
        tag: text("tag"),
        date_from: params.get("date_from").cloned().unwrap_or_default(),
        date_to: params.get("date_to").cloned().unwrap_or_default(),
        favorites: params.get("favorites").map(String::as_str) == Some("1"),
        message_id,
    })
}

fn like(v: &str) -> Sql {
    Sql::Text(format!("%{v}%"))
}

/// The search text's videos: their own text, or the text of a performer, studio or tag of theirs. `s` is the alias of the studio table:
/// Python wrote `ss` in one of its two LIKE clauses and `s` in the other.
fn search_like(s: &str) -> String {
    format!(
        "(m.title LIKE ? OR m.filename LIKE ? OR m.caption LIKE ? OR EXISTS (SELECT 1 FROM video_performers vp JOIN performers p ON p.id=vp.performer_id WHERE vp.video_id=m.id AND p.name LIKE ?) \
         OR EXISTS (SELECT 1 FROM local_video_performers lvp JOIN performers p ON p.id=lvp.performer_id WHERE lvp.video_id=m.id AND p.name LIKE ?) \
         OR EXISTS (SELECT 1 FROM video_studios vs JOIN studios {s} ON {s}.id=vs.studio_id WHERE vs.video_id=m.id AND {s}.name LIKE ?) \
         OR EXISTS (SELECT 1 FROM video_tags vt JOIN tags t ON t.id=vt.tag_id WHERE vt.video_id=m.id AND t.name LIKE ?))"
    )
}

const SEARCH_FTS: &str = "(m.id IN (SELECT rowid FROM media_fts WHERE media_fts MATCH ?) \
    OR m.id IN (SELECT vp.video_id FROM video_performers vp WHERE vp.performer_id IN (SELECT rowid FROM performer_fts WHERE performer_fts MATCH ?)) \
    OR m.id IN (SELECT lvp.video_id FROM local_video_performers lvp WHERE lvp.performer_id IN (SELECT rowid FROM performer_fts WHERE performer_fts MATCH ?)) \
    OR m.id IN (SELECT vs.video_id FROM video_studios vs WHERE vs.studio_id IN (SELECT rowid FROM studio_fts WHERE studio_fts MATCH ?)) \
    OR m.id IN (SELECT vt.video_id FROM video_tags vt WHERE vt.tag_id IN (SELECT rowid FROM tag_fts WHERE tag_fts MATCH ?)))";

/// The WHERE clause and its values, in the order the Python handler builds them. `fts` is whether the full-text tables exist.
fn where_clause(r: &Request, fts: bool) -> (String, Vec<Sql>) {
    let mut w: Vec<String> = vec!["1=1".into()];
    let mut p: Vec<Sql> = Vec::new();
    if !r.channels.is_empty() {
        w.push(format!("m.source_channel IN ({})", vec!["?"; r.channels.len()].join(",")));
        p.extend(r.channels.iter().map(|c| Sql::Text(c.clone())));
    }
    if !r.search.is_empty() {
        let matcher = fts_prefix(&r.search);
        if fts && !matcher.is_empty() {
            w.push(SEARCH_FTS.into());
            p.extend(std::iter::repeat_n(Sql::Text(matcher), 5));
        } else {
            w.push(search_like(if fts { "ss" } else { "s" }));
            p.extend(std::iter::repeat_n(like(&r.search), 7));
        }
    }
    let res = match r.resolution.as_str() {
        "2160" => Some("m.height>=2160"),
        "1440" => Some("m.height>=1440 AND m.height<2160"),
        "1080" => Some("m.height>=1080 AND m.height<1440"),
        "720" => Some("m.height>=720 AND m.height<1080"),
        "480" => Some("m.height>0 AND m.height<720"),
        _ => None,
    };
    if let Some(cond) = res {
        w.push(cond.into());
    }
    if !r.studio.is_empty() {
        w.push("m.id IN (SELECT vs.video_id FROM video_studios vs JOIN studios s ON s.id=vs.studio_id WHERE s.name LIKE ?)".into());
        p.push(like(&r.studio));
    }
    if !r.performer.is_empty() {
        w.push(
            "(m.id IN (SELECT vp.video_id FROM video_performers vp JOIN performers p ON p.id=vp.performer_id WHERE p.name LIKE ?) \
             OR m.id IN (SELECT lvp.video_id FROM local_video_performers lvp JOIN performers p ON p.id=lvp.performer_id WHERE p.name LIKE ?))"
                .into(),
        );
        p.push(like(&r.performer));
        p.push(like(&r.performer));
    }
    if !r.tag.is_empty() {
        w.push("m.id IN (SELECT vt.video_id FROM video_tags vt JOIN tags t ON t.id=vt.tag_id WHERE t.name LIKE ?)".into());
        p.push(like(&r.tag));
    }
    let eff = "COALESCE(NULLIF(m.upload_date,''),m.created_at)";
    if !r.date_from.is_empty() {
        w.push(format!("({eff} IS NULL OR {eff} >= ?)"));
        p.push(Sql::Text(r.date_from.clone()));
    }
    if !r.date_to.is_empty() {
        w.push(format!("({eff} IS NULL OR {eff} <= ?)"));
        p.push(Sql::Text(format!("{}T99", r.date_to)));
    }
    if r.favorites {
        w.push("m.favorite = 1".into());
    }
    if let Some(id) = r.message_id {
        w.push("m.source_message_id = ?".into());
        p.push(Sql::Integer(id));
    }
    (w.join(" AND "), p)
}

fn library_payload(c: &Connection, r: &Request) -> ax_db::rusqlite::Result<Value> {
    let fts = !r.search.is_empty() && fts_ready(c)?;
    let (w, params) = where_clause(r, fts);
    let order = SORTS.iter().find(|(n, _)| *n == r.sort).map(|(_, o)| *o).unwrap_or(SORTS[0].1);
    let total: i64 = c.query_row(&format!("SELECT COUNT(*) n FROM archive_x_library_media m WHERE {w}"), ax_db::rusqlite::params_from_iter(params.iter()), |row| row.get(0))?;
    // Page the media ids first, then add the name lists for just those (as the Python handler does).
    let mut page_params = params.clone();
    page_params.push(Sql::Integer(r.per));
    page_params.push(Sql::Integer(r.page * r.per));
    let ids: Vec<i64> = {
        let mut stmt = c.prepare(&format!("SELECT m.id FROM archive_x_library_media m WHERE {w} ORDER BY {order} LIMIT ? OFFSET ?"))?;
        let rows = stmt.query_map(ax_db::rusqlite::params_from_iter(page_params.iter()), |row| row.get::<_, i64>(0))?;
        rows.collect::<Result<_, _>>()?
    };
    let rows = if ids.is_empty() {
        Vec::new()
    } else {
        let sql = format!(
            "SELECT m.*, c.title AS channel_title, {} FROM archive_x_library_media m LEFT JOIN channels c ON c.telegram_id=m.source_channel WHERE m.id IN ({}) GROUP BY m.id ORDER BY {order}",
            name_lists("performers", "studios", "tags"),
            vec!["?"; ids.len()].join(",")
        );
        rows_with(c, &sql, ax_db::rusqlite::params_from_iter(ids.iter()))?
    };
    let items: Vec<Value> = rows.into_iter().map(format_row).collect();
    let ready = items.iter().filter(|i| truthy(i.get("library_ready"))).count();
    Ok(serde_json::json!({
        "total": total, "ready_count": ready, "page": r.page, "per": r.per, "items": items,
        "catalogued_only": true, "published_only": false, "snapshot_ready_only": false
    }))
}

/// `fmt_row` of the Python handler, key for key and in the same order.
fn format_row(mut d: Map<String, Value>) -> Value {
    let performers = merged_performers(&d);
    let local = csv_list(d.get("local_performers"));
    let studios = csv_list(d.get("studios"));
    let tags = csv_list(d.get("tags"));
    d.insert("performers".into(), strings(performers));
    d.insert("local_performers".into(), strings(local));
    d.insert("studios".into(), strings(studios.clone()));
    d.insert("tags".into(), strings(tags));
    d.insert("studio".into(), Value::String(studios.first().cloned().unwrap_or_default()));
    let text = |d: &Map<String, Value>, k: &str| d.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let filename = text(&d, "filename");
    d.insert("telegram_filename".into(), Value::String(filename.clone()));
    d.insert("api_title".into(), Value::String(text(&d, "title").trim().to_string()));
    let source = d.get("metadata_source").cloned();
    let cached = truthy(source.as_ref()) && !matches!(source.as_ref().and_then(Value::as_str), Some("none") | Some(""));
    d.insert("metadata_cached".into(), Value::Bool(cached));
    let int_of = |v: Option<&Value>| v.and_then(Value::as_i64).unwrap_or(0);
    let media_id = int_of(d.get("id"));
    d.insert("media_id".into(), Value::from(media_id));
    let channel = match d.get("source_channel") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    d.insert("_cid".into(), Value::String(channel));
    let date = ["upload_date", "created_at"].iter().map(|k| text(&d, k)).find(|v| !v.is_empty()).unwrap_or_default();
    d.insert("date".into(), Value::String(date));
    let message = int_of(d.get("source_message_id"));
    let id = if message != 0 { message } else { media_id };
    d.insert("id".into(), Value::from(id));
    let title = text(&d, "title");
    let name = if !title.is_empty() {
        title
    } else if !filename.is_empty() {
        filename
    } else {
        format!("video {id}")
    };
    d.insert("name".into(), Value::String(name));
    let thumb = if truthy(d.get("thumbnail_message_id")) {
        d["thumbnail_message_id"].clone()
    } else if message != 0 {
        Value::from(message)
    } else {
        Value::from(id)
    };
    d.insert("thumbnail_id".into(), thumb);
    Value::Object(d)
}

impl Native {
    pub(crate) async fn library_list(&self, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let req = parse(&query_params(query)?)?;
        match self.db.read(move |c| library_payload(c, &req)).await {
            Ok(payload) => Some(json_response(request, serde_json::to_vec(&payload).unwrap_or_default())),
            Err(e) => {
                tracing::error!("library: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The library could not be read"))
            }
        }
    }
}

impl Native {
    /// `GET /api/tags`: every tag that has a video in the library, most used first, or those matching a search text (its words as
    /// full-text prefixes, or LIKE when there is no index or no word). `brief=1` keeps three fields.
    pub(crate) async fn tags_list(&self, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        const COLUMNS: &str = "SELECT t.*, COUNT(DISTINCT CASE WHEN vt.video_id IN (SELECT id FROM archive_x_library_media) THEN vt.video_id END) video_count \
             FROM tags t LEFT JOIN video_tags vt ON vt.tag_id=t.id ";
        let params = query_params(query)?;
        let q = py_strip(params.get("q").map(String::as_str).unwrap_or("")).to_string();
        if !settled_words(&q) {
            return None;
        }
        let brief = params.get("brief").map(String::as_str) == Some("1");
        let read = self.db.read(move |c| {
            let matcher = fts_prefix(&q);
            if q.is_empty() {
                rows_with(c, &format!("{COLUMNS}GROUP BY t.id HAVING video_count > 0 ORDER BY video_count DESC,t.name"), [])
            } else if !matcher.is_empty() && fts_ready(c)? {
                let sql = format!("{COLUMNS}WHERE t.id IN (SELECT rowid FROM tag_fts WHERE tag_fts MATCH ?) GROUP BY t.id HAVING video_count > 0 ORDER BY video_count DESC,t.name");
                rows_with(c, &sql, [matcher])
            } else {
                rows_with(c, &format!("{COLUMNS}WHERE t.name LIKE ? GROUP BY t.id HAVING video_count > 0 ORDER BY video_count DESC,t.name"), [format!("%{q}%")])
            }
        });
        match read.await {
            Ok(rows) => {
                let items: Vec<Value> = rows
                    .into_iter()
                    .map(|d| {
                        if brief {
                            let mut m = Map::new();
                            for k in ["id", "name", "video_count"] {
                                m.insert(k.into(), d.get(k).cloned().unwrap_or(Value::Null));
                            }
                            Value::Object(m)
                        } else {
                            Value::Object(d)
                        }
                    })
                    .collect();
                Some(json_response(request, serde_json::to_vec(&items).unwrap_or_default()))
            }
            Err(e) => {
                tracing::error!("tags: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The tags could not be read"))
            }
        }
    }
}

impl Native {
    /// `GET /api/studios/{id}/metadata`: the studio row and what each provider told us about it.
    pub(crate) async fn studio_metadata(&self, id: i64, request: &HeaderMap) -> Option<Response<Body>> {
        let read = self.db.read(move |c| {
            let Some(entity) = rows_with(c, "SELECT * FROM studios WHERE id=?", [id])?.into_iter().next() else { return Ok(Err(crate::native::entity_hidden(c, "studios", id))) };
            let providers = rows_with(
                c,
                "SELECT provider,provider_id,normalized,fetched_at,updated_at FROM entity_metadata WHERE entity_type='studio' AND entity_id=? ORDER BY provider",
                [id],
            )?;
            Ok(Ok(serde_json::json!({ "entity": entity, "providers": providers })))
        });
        match read.await {
            Ok(Ok(v)) => Some(json_response(request, serde_json::to_vec(&v).unwrap_or_default())),
            // content_guard: a studio that exists but belongs to the other mode is "Not found" before the route can say "Studio not found"
            Ok(Err(true)) => Some(json_error(StatusCode::NOT_FOUND, "Not found")),
            Ok(Err(false)) => Some(json_error(StatusCode::NOT_FOUND, "Studio not found")),
            Err(e) => {
                tracing::error!("studio metadata: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The studio could not be read"))
            }
        }
    }
}

/// `photo_content_tags.TAG_LABELS` and `photo_look_tags.LOOK_LABELS`: the tags a photo can be filtered by (`test_rust_photo_tags.py`
/// keeps this list equal to Python's).
const PHOTO_TAGS: [&str; 20] = [
    "breasts",
    "buttocks",
    "genitals_female",
    "genitals_male",
    "anus",
    "chest_male",
    "belly",
    "armpits",
    "feet",
    "hair_blonde",
    "hair_brunette",
    "hair_black",
    "hair_red",
    "hair_gray",
    "hair_dyed",
    "hair_long",
    "hair_medium",
    "hair_short",
    "hair_bob",
    "hair_bald",
];

const NAMED_FACE: &str = "EXISTS (SELECT 1 FROM photo_face_detections fd JOIN photo_face_groups fg ON fg.id=fd.group_id WHERE fd.photo_id=p.id AND fg.performer_id IS NOT NULL)";
const ANY_FACE: &str = "EXISTS (SELECT 1 FROM photo_face_detections fd WHERE fd.photo_id=p.id)";
const ANALYSED: &str = "EXISTS (SELECT 1 FROM photo_face_analysis a WHERE a.photo_id=p.id AND a.status='COMPLETE')";

/// A photo page request as `photo_library_list` reads it: page, per, sort, and `_photo_filters`' WHERE parts with their parameters.
struct PhotosRequest {
    page: i64,
    per: i64,
    sort: &'static str,
    clauses: Vec<String>,
    params: Vec<Sql>,
}

/// The comma-separated values of a parameter, stripped, the empty ones dropped (`[v.strip() for v in s.split(",") if v.strip()]`).
fn comma_values(params: &HashMap<String, String>, key: &str) -> Vec<String> {
    params.get(key).map(String::as_str).unwrap_or("").split(',').map(py_strip).filter(|v| !v.is_empty()).map(str::to_string).collect()
}

/// `int(v)` where `v` is plain ASCII digits with an optional minus; `None` for the other forms `int()` reads (a plus, an underscore, other
/// digits), which go to Python, and `Some(Err(()))` for text `int()` refuses outright.
pub(crate) fn py_int(v: &str) -> Option<Result<i64, ()>> {
    if let Some(n) = plain_int(v) {
        return Some(Ok(n));
    }
    let refused = v.bytes().all(|b| b.is_ascii_alphabetic() || matches!(b, b'.' | b'-' | b'/' | b':' | b',' | b'#' | b'%' | b'*'));
    refused.then_some(Err(()))
}

/// `GET /api/photos`: what Python reads its own way goes on to Python (`None`); a request Python refuses is its 400 (`Some(Err(..))`).
fn photos_request(params: &HashMap<String, String>) -> Option<Result<PhotosRequest, &'static str>> {
    const KNOWN: [&str; 12] =
        ["page", "per", "channels", "sort", "q", "favorites", "favorite_ids", "face_group_id", "face_performer_id", "face_group_ids", "content_tags", "face_scope"];
    if params.keys().any(|k| !KNOWN.contains(&k.as_str())) {
        return None;
    }
    let number = |k: &str, default: i64| -> Option<i64> {
        match params.get(k).map(String::as_str) {
            None | Some("") => Some(default),
            Some(v) => plain_int(v),
        }
    };
    let page = number("page", 0)?.max(0);
    let per = number("per", 48)?.clamp(1, 1000);
    let sort = match params.get("sort").map(String::as_str).unwrap_or("date_desc") {
        "date_asc" => "date_asc",
        "name_asc" => "name_asc",
        "size_desc" => "size_desc",
        _ => "date_desc",
    };
    let text = |k: &str| py_strip(params.get(k).map(String::as_str).unwrap_or("")).to_string();
    // _photo_filters, in its order (its 400s come in this order too)
    let mut channels: Vec<String> = Vec::new();
    for c in comma_values(params, "channels") {
        if !channels.contains(&c) {
            channels.push(c);
        }
    }
    channels.truncate(250);
    let search: String = text("q").chars().take(200).collect();
    let positive = |k: &str, refusal: &'static str| -> Option<Result<Option<i64>, &'static str>> {
        let raw = text(k);
        if raw.is_empty() {
            return Some(Ok(None));
        }
        Some(match py_int(&raw)? {
            Ok(n) if n > 0 => Ok(Some(n)),
            _ => Err(refusal),
        })
    };
    let group = match positive("face_group_id", "face_group_id must be a positive integer")? {
        Ok(g) => g,
        Err(e) => return Some(Err(e)),
    };
    let performer = match positive("face_performer_id", "face_performer_id must be a positive integer")? {
        Ok(p) => p,
        Err(e) => return Some(Err(e)),
    };
    let mut groups: Vec<i64> = Vec::new();
    for v in comma_values(params, "face_group_ids").iter().take(300) {
        match py_int(v)? {
            Ok(n) if n > 0 && !groups.contains(&n) => groups.push(n),
            Ok(_) => {}
            Err(()) => return Some(Err("face_group_ids must be comma-separated positive integers")),
        }
    }
    let mut clauses = vec!["1=1".to_string()];
    let mut values: Vec<Sql> = Vec::new();
    let marks = |n: usize| vec!["?"; n].join(",");
    if !channels.is_empty() {
        clauses.push(format!("p.channel_id IN ({})", marks(channels.len())));
        values.extend(channels.into_iter().map(Sql::Text));
    }
    if !search.is_empty() {
        clauses.push("(p.filename LIKE ? OR p.caption LIKE ? OR c.title LIKE ?)".into());
        values.extend(std::iter::repeat_n(Sql::Text(format!("%{search}%")), 3));
    }
    if matches!(text("favorites").to_lowercase().as_str(), "1" | "true" | "yes") {
        let mut favorites: Vec<i64> = Vec::new();
        for v in comma_values(params, "favorite_ids").iter().take(900) {
            match py_int(v)? {
                Ok(n) if n > 0 && !favorites.contains(&n) => favorites.push(n),
                _ => {} // not a number: skipped, as in Python
            }
        }
        if favorites.is_empty() {
            clauses.push("0=1".into());
        } else {
            clauses.push(format!("p.id IN ({})", marks(favorites.len())));
            values.extend(favorites.into_iter().map(Sql::Integer));
        }
    }
    if let Some(p) = performer {
        clauses.push("EXISTS (SELECT 1 FROM photo_face_detections fd JOIN photo_face_groups fg ON fg.id=fd.group_id WHERE fd.photo_id=p.id AND fg.performer_id=?)".into());
        values.push(Sql::Integer(p));
    } else if !groups.is_empty() {
        clauses.push(format!("EXISTS (SELECT 1 FROM photo_face_detections fd WHERE fd.photo_id=p.id AND fd.group_id IN ({}))", marks(groups.len())));
        values.extend(groups.into_iter().map(Sql::Integer));
    } else if let Some(g) = group {
        clauses.push("EXISTS (SELECT 1 FROM photo_face_detections fd WHERE fd.photo_id=p.id AND fd.group_id=?)".into());
        values.push(Sql::Integer(g));
    }
    match text("face_scope").to_lowercase().as_str() {
        "named" => clauses.push(NAMED_FACE.into()),
        "unnamed" => clauses.push(format!("({ANY_FACE} AND NOT {NAMED_FACE})")),
        "no_face" => clauses.push(format!("({ANALYSED} AND NOT {ANY_FACE})")),
        "pending" => clauses.push(format!("(NOT {ANALYSED})")),
        _ => {}
    }
    let mut ticked: Vec<String> = Vec::new();
    for t in comma_values(params, "content_tags") {
        if !ticked.contains(&t) {
            ticked.push(t);
        }
    }
    for t in ticked.into_iter().filter(|t| PHOTO_TAGS.contains(&t.as_str())).take(9) {
        clauses.push("EXISTS (SELECT 1 FROM photo_content_tags ct WHERE ct.photo_id=p.id AND ct.tag=?)".into());
        values.push(Sql::Text(t));
    }
    Some(Ok(PhotosRequest { page, per, sort, clauses, params: values }))
}

fn photos_payload(c: &Connection, r: PhotosRequest) -> ax_db::rusqlite::Result<Value> {
    let PhotosRequest { page, per, sort, clauses, mut params } = r;
    let w = clauses.join(" AND ");
    let order = match sort {
        "date_asc" => "COALESCE(NULLIF(p.message_date,''),p.created_at) ASC,p.message_id ASC",
        "name_asc" => "p.filename COLLATE NOCASE ASC,p.message_id DESC",
        "size_desc" => "p.size DESC,p.message_id DESC",
        _ => "COALESCE(NULLIF(p.message_date,''),p.created_at) DESC,p.message_id DESC",
    };
    let total: i64 = c.query_row(
        &format!("SELECT COUNT(*) AS n FROM photo_library_items p LEFT JOIN channels c ON c.telegram_id=p.channel_id WHERE {w}"),
        ax_db::rusqlite::params_from_iter(params.iter()),
        |row| row.get(0),
    )?;
    params.push(Sql::Integer(per));
    params.push(Sql::Integer(page * per));
    let rows = rows_with(
        c,
        &format!(
            "SELECT p.id,p.channel_id,p.message_id,p.filename,p.caption,p.mime_type,p.size,p.width,p.height,\
             p.message_date,p.source_kind,p.updated_at,COALESCE(c.title,'Unknown channel') AS channel_title \
             FROM photo_library_items p LEFT JOIN channels c ON c.telegram_id=p.channel_id WHERE {w} ORDER BY {order} LIMIT ? OFFSET ?"
        ),
        ax_db::rusqlite::params_from_iter(params.iter()),
    )?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|mut d| {
            let cid = match d.get("channel_id") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Null) | None => String::new(),
                Some(other) => other.to_string(),
            };
            let mid = d.get("message_id").and_then(Value::as_i64).unwrap_or(0);
            let stamp = d.get("updated_at").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("0").replace(':', "");
            for (key, kind) in [("thumbnail_url", "thumbnail"), ("preview_url", "preview"), ("image_url", "image")] {
                d.insert(key.into(), Value::String(format!("/api/photos/{cid}/{mid}/{kind}?v={stamp}")));
            }
            Value::Object(d)
        })
        .collect();
    Ok(serde_json::json!({ "ok": true, "items": items, "total": total, "page": page, "per": per, "sort": sort }))
}

impl Native {
    pub(crate) async fn photos_list(&self, query: Option<&str>, request: &HeaderMap) -> Option<Response<Body>> {
        let r = match photos_request(&query_params(query)?)? {
            Ok(r) => r,
            Err(refusal) => return Some(json_error(StatusCode::BAD_REQUEST, refusal)),
        };
        match self.db.read(move |c| photos_payload(c, r)).await {
            Ok(v) => Some(json_response(request, serde_json::to_vec(&v).unwrap_or_default())),
            Err(e) => {
                tracing::error!("photos: {e}");
                Some(json_error(StatusCode::SERVICE_UNAVAILABLE, "The photos could not be read"))
            }
        }
    }
}
