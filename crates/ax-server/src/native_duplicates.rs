//! `GET /api/channel-maintenance/duplicates/all` (routes_entities `channel_maintenance_duplicate_audit_all`): the local, read-only review
//! of saved videos that share a Telegram document id or an OSHASH, with `engines/channel_duplicate_audit.py` ported (the row query, the
//! union of rows by identity, the proof lines, the candidate shape and the group order). `media` and `channels` are the filtered views,
//! so each mode sees only its own videos, as in Python. Whatever Python's `str()`, `int()` or `float()` could read its own way goes to
//! Python.

use std::collections::{BTreeSet, HashMap, HashSet};

use ax_config::pyfmt::py_strip;
use ax_db::rusqlite::types::ValueRef;
use hyper::{HeaderMap, Response};
use serde_json::{json, Value};

use crate::native::Native;
use crate::optimize::json_response;
use crate::proxy::Body;

/// `str(v or "")`; `None` where `str()` would write something this does not (a float, a blob, text that is not UTF-8).
fn text_or_empty(v: ValueRef<'_>) -> Option<String> {
    Some(match v {
        ValueRef::Null | ValueRef::Integer(0) => String::new(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(0.0) => String::new(),
        ValueRef::Text(t) => std::str::from_utf8(t).ok()?.to_string(),
        ValueRef::Blob([]) => String::new(),
        ValueRef::Real(_) | ValueRef::Blob(_) => return None,
    })
}

/// Python's truth value of a column.
fn truthy(v: ValueRef<'_>) -> bool {
    match v {
        ValueRef::Null => false,
        ValueRef::Integer(i) => i != 0,
        ValueRef::Real(f) => f != 0.0,
        ValueRef::Text(t) | ValueRef::Blob(t) => !t.is_empty(),
    }
}

/// `int(v or 0)`; `None` for what `int()` refuses or reads its own way.
pub(crate) fn int_or_zero(v: ValueRef<'_>) -> Option<i64> {
    match v {
        ValueRef::Null => Some(0),
        ValueRef::Integer(i) => Some(i),
        ValueRef::Real(f) if f.is_finite() && f.abs() < 9e15 => Some(f.trunc() as i64),
        ValueRef::Text([]) => Some(0),
        ValueRef::Text(t) => {
            let s = py_strip(std::str::from_utf8(t).ok()?);
            let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            s.parse().ok()
        }
        _ => None,
    }
}

/// `float(v or 0)` as Python's `json` writes it; `None` for text, or a value it spells with an exponent.
pub(crate) fn float_or_zero(v: ValueRef<'_>) -> Option<f64> {
    let f = match v {
        ValueRef::Null => 0.0,
        ValueRef::Integer(i) if i.unsigned_abs() < (1 << 53) => i as f64,
        ValueRef::Real(f) => f,
        ValueRef::Text([]) => 0.0,
        _ => return None,
    };
    if f == 0.0 {
        return Some(0.0); // -0.0 is false, so `or 0` gives 0
    }
    (f.is_finite() && f.abs() >= 1e-4 && f.abs() < 1e16).then_some(f)
}

/// `valid_oshash`: stripped, lower case, 16 hex digits, else "". Lower-casing text that is not ASCII never gives ASCII hex digits.
fn valid_oshash(v: ValueRef<'_>) -> Option<String> {
    let s = text_or_empty(v)?;
    let t = py_strip(&s).to_ascii_lowercase();
    Some(if t.len() == 16 && t.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) { t } else { String::new() })
}

/// One saved video, read the way the audit reads it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Row {
    pub media_id: i64,
    /// `str(source_channel or "")`
    pub channel: String,
    pub message_id: i64,
    /// `int(size or 0)`
    pub size: i64,
    pub title: String,
    pub filename: String,
    pub duration: f64,
    pub width: i64,
    pub height: i64,
    pub bitrate: i64,
    pub fps: f64,
    pub codec: String,
    pub upload_date: String,
    pub thumbnail: i64,
    pub channel_title: String,
    /// `row_document_id` and `row_oshash`
    pub document_id: String,
    pub oshash: String,
}

const QUERY: &str = "SELECT m.id,m.source_channel,m.source_message_id,m.title,m.filename,m.size,m.duration,\
m.width,m.height,m.bitrate,m.fps,m.codec,m.upload_date,m.thumbnail_message_id,m.oshash,m.uploaded_oshash, c.title AS joined_channel_title, l.registry_key, \
l.thumbnail_message_id AS registry_thumbnail_message_id, \
r.document_id, r.oshash AS registry_oshash \
FROM media m \
LEFT JOIN channels c ON CAST(c.telegram_id AS TEXT)=CAST(m.source_channel AS TEXT) \
LEFT JOIN telegram_document_locations l ON l.channel_id=CAST(m.source_channel AS TEXT) \
AND l.message_id=CAST(m.source_message_id AS INTEGER) \
LEFT JOIN telegram_document_registry r ON r.registry_key=l.registry_key \
WHERE CAST(m.source_message_id AS INTEGER)>0 \
AND ((CAST(m.source_channel AS TEXT)<>'' AND CAST(m.source_channel AS TEXT) NOT GLOB '*[^0-9]*') \
OR (substr(CAST(m.source_channel AS TEXT),1,1)='-' \
AND substr(CAST(m.source_channel AS TEXT),2)<>'' \
AND substr(CAST(m.source_channel AS TEXT),2) NOT GLOB '*[^0-9]*')) \
AND UPPER(COALESCE(m.status,'')) NOT IN ('SOURCE_DELETED','DELETED_BY_ARCHIVE_X') \
ORDER BY CAST(m.source_channel AS TEXT),CAST(m.source_message_id AS INTEGER)";

/// A row of `QUERY`, or `None` for Python.
fn read_row(r: &ax_db::rusqlite::Row<'_>) -> ax_db::rusqlite::Result<Option<Row>> {
    let g = |i: usize| r.get_ref(i);
    let message = g(2)?;
    let message_id = int_or_zero(message);
    // the title's fallback writes the raw value: f"Video {source_message_id}"
    let message_text = match message {
        ValueRef::Integer(i) => Some(i.to_string()),
        ValueRef::Text(t) => std::str::from_utf8(t).ok().map(str::to_string),
        _ => None,
    };
    let title = match (truthy(g(3)?), truthy(g(4)?)) {
        (true, _) => text_or_empty(g(3)?),
        (false, true) => text_or_empty(g(4)?),
        _ => message_text.map(|m| format!("Video {m}")),
    };
    let thumbnail = if truthy(g(13)?) { int_or_zero(g(13)?) } else { int_or_zero(g(18)?) };
    let channel_title = if truthy(g(16)?) { text_or_empty(g(16)?) } else { Some("Unknown channel".into()) };
    // row_document_id: the registry's id, else the part after "doc:" of the key; "0" is none
    let document_id = (|| {
        let own = text_or_empty(g(19).ok()?)?;
        let mut value = py_strip(&own).to_string();
        if value.is_empty() {
            let key = text_or_empty(g(17).ok()?)?;
            if let Some(rest) = key.strip_prefix("doc:") {
                value = rest.to_string();
            }
        }
        Some(if value == "0" { String::new() } else { value })
    })();
    // row_oshash: the registry's, else the uploaded one, else the video's own
    let oshash = (|| {
        for i in [20, 15, 14] {
            let h = valid_oshash(g(i).ok()?)?;
            if !h.is_empty() {
                return Some(h);
            }
        }
        Some(String::new())
    })();
    let row = (|| {
        Some(Row {
            media_id: int_or_zero(g(0).ok()?)?,
            channel: text_or_empty(g(1).ok()?)?,
            message_id: message_id?,
            size: int_or_zero(g(5).ok()?)?,
            title: title?,
            filename: text_or_empty(g(4).ok()?)?,
            duration: float_or_zero(g(6).ok()?)?,
            width: int_or_zero(g(7).ok()?)?,
            height: int_or_zero(g(8).ok()?)?,
            bitrate: int_or_zero(g(9).ok()?)?,
            fps: float_or_zero(g(10).ok()?)?,
            codec: text_or_empty(g(11).ok()?)?,
            upload_date: text_or_empty(g(12).ok()?)?,
            thumbnail: thumbnail?,
            channel_title: channel_title?,
            document_id: document_id?,
            oshash: oshash?,
        })
    })();
    Ok(row)
}

/// `build_duplicate_groups`; `None` where Python's answer depends on the order of a set (a group with two OSHASHes).
pub(crate) fn duplicate_groups(rows: &[Row]) -> Option<Vec<Value>> {
    if rows.len() < 2 {
        return Some(Vec::new());
    }
    let mut parents: Vec<usize> = (0..rows.len()).collect();
    fn find(parents: &mut [usize], mut x: usize) -> usize {
        while parents[x] != x {
            parents[x] = parents[parents[x]];
            x = parents[x];
        }
        x
    }
    let union = |parents: &mut Vec<usize>, a: usize, b: usize| {
        let (ra, rb) = (find(parents, a), find(parents, b));
        if ra != rb {
            parents[rb] = ra;
        }
    };
    let mut by_doc: HashMap<&str, usize> = HashMap::new();
    let mut by_hash: HashMap<(i64, &str), usize> = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        if !row.document_id.is_empty() {
            match by_doc.get(row.document_id.as_str()) {
                Some(&first) => union(&mut parents, index, first),
                None => {
                    by_doc.insert(&row.document_id, index);
                }
            }
        }
        if !row.oshash.is_empty() {
            match by_hash.get(&(row.size, row.oshash.as_str())) {
                Some(&first) => union(&mut parents, index, first),
                None => {
                    by_hash.insert((row.size, &row.oshash), index);
                }
            }
        }
    }
    // members in the order each root is first met, as the dict does
    let mut order: Vec<(usize, Vec<&Row>)> = Vec::new();
    let mut place: HashMap<usize, usize> = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        let root = find(&mut parents, index);
        let at = *place.entry(root).or_insert_with(|| {
            order.push((root, Vec::new()));
            order.len() - 1
        });
        order[at].1.push(row);
    }
    let mut groups = Vec::new();
    for (_, mut items) in order {
        if items.len() < 2 {
            continue;
        }
        let ids: HashSet<&str> = items.iter().filter(|r| !r.document_id.is_empty()).map(|r| r.document_id.as_str()).collect();
        let hashes: BTreeSet<&str> = items.iter().filter(|r| !r.oshash.is_empty()).map(|r| r.oshash.as_str()).collect();
        if hashes.len() > 1 {
            return None; // next(iter(set)) picks by the string hash, which Python seeds at random
        }
        let mut proof = Vec::new();
        if ids.iter().any(|id| items.iter().filter(|r| r.document_id == *id).count() > 1) {
            proof.push("Same Telegram document ID");
        }
        if items
            .iter()
            .filter(|item| !item.oshash.is_empty())
            .any(|item| items.iter().filter(|r| r.oshash == item.oshash && r.size == item.size).count() > 1)
        {
            proof.push("Matching OSHASH content fingerprint");
        }
        if proof.is_empty() {
            proof.push("Connected by exact document/hash identity");
        }
        items.sort_by(|a, b| a.channel.cmp(&b.channel).then(a.message_id.cmp(&b.message_id)));
        let candidates: Vec<Value> = items
            .iter()
            .map(|r| {
                json!({
                    "media_id": r.media_id,
                    "channel_id": r.channel,
                    "channel_title": r.channel_title,
                    "message_id": r.message_id,
                    "title": r.title,
                    "filename": r.filename,
                    "size": r.size,
                    "duration": r.duration,
                    "width": r.width,
                    "height": r.height,
                    "bitrate": r.bitrate,
                    "fps": r.fps,
                    "codec": r.codec,
                    "upload_date": r.upload_date,
                    "thumbnail_message_id": if r.thumbnail == 0 { Value::Null } else { json!(r.thumbnail) },
                    "document_id": if r.document_id.is_empty() { Value::Null } else { json!(r.document_id) },
                    "oshash": if r.oshash.is_empty() { Value::Null } else { json!(r.oshash) },
                })
            })
            .collect();
        let group_id = items.iter().map(|r| format!("{}:{}", r.channel, r.message_id)).collect::<Vec<_>>().join("|");
        let first = items.iter().map(|r| (r.channel.clone(), r.message_id)).min()?;
        groups.push((
            items.len(),
            first,
            json!({
                "group_id": group_id,
                "duplicate_count": items.len(),
                "proof": proof,
                "fingerprint": hashes.iter().next().copied().unwrap_or(""),
                "candidates": candidates,
            }),
        ));
    }
    // (-count, the smallest (channel, message)); stable, as Python's sort is
    groups.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    Some(groups.into_iter().map(|g| g.2).collect())
}

/// One channel's last scan, as the audit reads it.
pub(crate) struct ScanState {
    pub last_scan_at: String,
    pub complete: bool,
}

/// `audit_all_indexed_duplicates` from the read rows; `None` for Python.
pub(crate) fn audit(rows: &[Row], scans: &HashMap<String, ScanState>) -> Option<Value> {
    let groups = duplicate_groups(rows)?;
    let channel_ids: BTreeSet<&str> = rows.iter().map(|r| py_strip(&r.channel)).filter(|c| !c.is_empty()).collect();
    let complete = channel_ids.iter().filter(|c| scans.get(**c).is_some_and(|s| s.complete)).count();
    let incomplete = channel_ids.len() - complete;
    let last_scan_at = channel_ids.iter().map(|c| scans.get(*c).map_or("", |s| s.last_scan_at.as_str())).max().unwrap_or("");
    let warning = if rows.is_empty() {
        "No active indexed video records are available. Scan a channel first.".to_string()
    } else if incomplete > 0 {
        format!(
            "Only saved indexed videos are included. {incomplete} of {} indexed channel(s) do not have a recorded complete scan; newer or unindexed posts may be missing.",
            channel_ids.len()
        )
    } else {
        "This local review uses saved identities only; no Telegram messages were changed.".to_string()
    };
    let duplicate_videos: usize = groups.iter().map(|g| g["duplicate_count"].as_u64().unwrap_or(0) as usize).sum();
    Some(json!({
        "ok": true,
        "scope": "all_indexed",
        "channel_title": "All indexed videos",
        "indexed_video_count": rows.len(),
        "indexed_channel_count": channel_ids.len(),
        "complete_channel_count": complete,
        "inventory_complete": !channel_ids.is_empty() && incomplete == 0,
        "last_scan_at": last_scan_at,
        "hashes_computed": 0,
        "duplicate_group_count": groups.len(),
        "duplicate_video_count": duplicate_videos,
        "groups": groups,
        "warning": warning,
        "fingerprint_warnings": [],
        "fingerprint_warnings_truncated": false,
    }))
}

impl Native {
    pub(crate) async fn duplicates_all(&self, request: &HeaderMap) -> Option<Response<Body>> {
        let read = self
            .db
            .read(|c| {
                let mut stmt = c.prepare(QUERY)?;
                let mut rows = Vec::new();
                let mut q = stmt.query([])?;
                while let Some(r) = q.next()? {
                    let Some(row) = read_row(r)? else { return Ok(None) };
                    rows.push(row);
                }
                let mut scans = HashMap::new();
                let mut stmt = c.prepare("SELECT channel_id,last_scan_at,last_scan_status FROM telegram_channel_registry_state")?;
                let mut q = stmt.query([])?;
                while let Some(r) = q.next()? {
                    let (Some(channel), Some(at), Some(status)) = (text_or_empty(r.get_ref(0)?), text_or_empty(r.get_ref(1)?), text_or_empty(r.get_ref(2)?)) else {
                        return Ok(None);
                    };
                    let status = py_strip(&status);
                    if !status.is_ascii() {
                        return Ok(None); // upper() beyond ASCII
                    }
                    let state = ScanState { last_scan_at: at, complete: status.eq_ignore_ascii_case("COMPLETE") };
                    // two rows for one channel: the dict keeps the last, in an order the query does not set
                    if scans.insert(py_strip(&channel).to_string(), state).is_some() {
                        return Ok(None);
                    }
                }
                Ok(Some((rows, scans)))
            })
            .await;
        let (rows, scans) = match read {
            Ok(found) => found?,
            Err(e) => return self.reply(Err(e), request, "duplicate review"),
        };
        Some(json_response(request, serde_json::to_vec(&audit(&rows, &scans)?).unwrap_or_default()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(channel: &str, message: i64, size: i64, doc: &str, hash: &str) -> Row {
        Row {
            media_id: message,
            channel: channel.into(),
            message_id: message,
            size,
            title: format!("Video {message}"),
            filename: String::new(),
            duration: 0.0,
            width: 0,
            height: 0,
            bitrate: 0,
            fps: 0.0,
            codec: String::new(),
            upload_date: String::new(),
            thumbnail: 0,
            channel_title: "Unknown channel".into(),
            document_id: doc.into(),
            oshash: hash.into(),
        }
    }

    #[test]
    fn groups_like_python() {
        // build_duplicate_groups on the same rows gives these two groups, the larger first; -1:4 has the OSHASH but another size
        let h = "aaaaaaaaaaaaaaaa";
        let rows = [row("-1", 1, 10, "", h), row("-1", 3, 10, "d1", ""), row("-2", 2, 10, "d1", h), row("-1", 9, 5, "d2", ""), row("-2", 5, 7, "d2", ""), row("-1", 4, 11, "", h)];
        let groups = duplicate_groups(&rows).unwrap();
        let brief: Vec<_> = groups.iter().map(|g| (g["group_id"].clone(), g["duplicate_count"].clone(), g["proof"].clone(), g["fingerprint"].clone())).collect();
        assert_eq!(
            brief,
            vec![
                (json!("-1:1|-1:3|-2:2"), json!(3), json!(["Same Telegram document ID", "Matching OSHASH content fingerprint"]), json!(h)),
                (json!("-1:9|-2:5"), json!(2), json!(["Same Telegram document ID"]), json!("")),
            ]
        );
        // groups of one size: the one whose first video comes first, though it was met later
        let rows = [row("-2", 1, 1, "x", ""), row("-2", 2, 1, "x", ""), row("-1", 5, 1, "y", ""), row("-1", 6, 1, "y", "")];
        let ids: Vec<_> = duplicate_groups(&rows).unwrap().iter().map(|g| g["group_id"].clone()).collect();
        assert_eq!(ids, vec![json!("-1:5|-1:6"), json!("-2:1|-2:2")]);
        // two OSHASHes in one group: Python's pick depends on its hash seed
        let rows = [row("-1", 1, 10, "d", h), row("-1", 2, 10, "d", "bbbbbbbbbbbbbbbb")];
        assert!(duplicate_groups(&rows).is_none());
    }

    #[test]
    fn values_read_like_python() {
        assert_eq!(int_or_zero(ValueRef::Text(b" 12 ")), Some(12));
        assert_eq!(int_or_zero(ValueRef::Text(b"1_2")), None);
        assert_eq!(int_or_zero(ValueRef::Real(3.7)), Some(3));
        assert_eq!(float_or_zero(ValueRef::Real(-0.0)), Some(0.0));
        assert_eq!(float_or_zero(ValueRef::Real(1e16)), None);
        assert_eq!(text_or_empty(ValueRef::Integer(0)), Some(String::new()));
        assert_eq!(valid_oshash(ValueRef::Text(b" ABCDEF0123456789\n")), Some("abcdef0123456789".into()));
        assert_eq!(valid_oshash(ValueRef::Text(b"abcdef012345678")), Some(String::new()));
    }
}
