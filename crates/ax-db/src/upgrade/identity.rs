//! Performer and studio identity, the title-only repairs and the search indexes (`Database._migrate_entity_identity`,
//! `_repair_unsafe_title_references`, `_repair_ambiguous_title_mappings`, `_rebuild_search_indexes`, `_install_search_triggers`).

use std::collections::{BTreeMap, HashMap};

use ax_config::pyfmt::py_strip;
use ax_core::pyjson::dumps;
use ax_core::tag_taxonomy::is_word_char;
use ax_core::text::casefold;
use rusqlite::types::Value;
use rusqlite::{params_from_iter, Connection, OptionalExtension};
use serde_json::Value as Json;
use unicode_normalization::char::canonical_combining_class;
use unicode_normalization::UnicodeNormalization;

use super::py::{self, json_text_or_empty, rows, split_join, truthy};
use super::{exec, log_event, now, R};
use crate::settings::{self, Stores};

/// `entity_identity.display_name`.
fn display_name(value: &str) -> String {
    split_join(py_strip(value))
}

/// `entity_identity.normalized_name`: NFKD without combining marks, case folded, single spaces.
pub fn normalized_name(value: &str) -> String {
    let text: String = display_name(value).nfkd().filter(|c| canonical_combining_class(*c) == 0).collect();
    split_join(&casefold(&text))
}

/// `entity_identity.canonical_key`: as `normalized_name`, without any separator, punctuation or space.
pub fn canonical_key(value: &str) -> String {
    let folded = casefold(&display_name(value).nfkd().collect::<String>());
    folded.chars().filter(|c| canonical_combining_class(*c) == 0).filter(|c| is_word_char(*c) && *c != '_').collect()
}

/// `_json_map`: the stored JSON object, or an empty one.
fn json_map(v: &Value) -> serde_json::Map<String, Json> {
    let text = match v {
        Value::Text(s) if !s.is_empty() => s.as_str(),
        Value::Null => "{}",
        Value::Text(_) => "{}",
        // json.loads of a number or bytes: not an object
        _ => return serde_json::Map::new(),
    };
    match serde_json::from_str::<Json>(text) {
        Ok(Json::Object(m)) => m,
        _ => serde_json::Map::new(),
    }
}

/// `_merge_provider_maps`: the keys of both, each with its distinct non-empty texts (one text alone, several as a list), sorted.
fn merge_provider_maps(left: &Value, right: &Value) -> String {
    let out = json_map(left);
    let other = json_map(right);
    let mut keys: Vec<&String> = out.keys().collect();
    for k in other.keys() {
        if !keys.contains(&k) {
            keys.push(k);
        }
    }
    let mut merged = BTreeMap::new();
    for key in keys {
        let mut raw_values: Vec<String> = Vec::new();
        for value in [out.get(key), other.get(key)] {
            let value = value.cloned().unwrap_or(Json::Null);
            let items = match value {
                Json::Array(a) => a,
                v => vec![v],
            };
            for item in items {
                let text = json_text_or_empty(&item);
                let text = py_strip(&text).to_string();
                if !text.is_empty() && !raw_values.contains(&text) {
                    raw_values.push(text);
                }
            }
        }
        match raw_values.len() {
            0 => {}
            1 => {
                merged.insert(key.clone(), Json::String(raw_values.remove(0)));
            }
            _ => {
                merged.insert(key.clone(), Json::Array(raw_values.into_iter().map(Json::String).collect()));
            }
        }
    }
    dumps(&Json::Object(merged.into_iter().collect()), false)
}

/// `_merge_alias_list`: the stored aliases with the merged name added when it is not one of them already (ignoring case).
fn merge_alias_list(existing: &Value, new_name: &Value) -> R<String> {
    let text = match existing {
        Value::Text(s) if !s.is_empty() => s.clone(),
        v if !truthy(v) => "[]".to_string(),
        Value::Integer(i) => i.to_string(),
        Value::Real(f) => ax_core::pyjson::float_repr(*f),
        _ => "[]".to_string(),
    };
    let mut values = match serde_json::from_str::<Json>(&text) {
        Ok(Json::Array(a)) => a,
        _ => Vec::new(),
    };
    let name = split_join(py_strip(&py::text_or_empty(new_name)?));
    if !name.is_empty() && !values.iter().any(|v| casefold(&settings::py_str(v)) == casefold(&name)) {
        values.push(Json::String(name));
    }
    Ok(dumps(&Json::Array(values), false))
}

/// `Database._migrate_entity_identity`: the key and search name of every performer and studio, then one record per key (the others merged
/// into it, each merge kept in `entity_merge_audit`), then a unique index on the key.
pub fn migrate_entity_identity(conn: &Connection) -> R<()> {
    let f = "database._migrate_entity_identity";
    exec(conn, &format!("{f}:create entity_merge_audit"))?;
    for table in ["performers", "studios"] {
        for row in rows(conn, &format!("SELECT id,name FROM {table}"), [])? {
            let name = py::text_or_empty(row.get("name"))?;
            conn.execute(
                &format!("UPDATE {table} SET canonical_key=COALESCE(NULLIF(canonical_key,''),?), normalized_name=COALESCE(NULLIF(normalized_name,''),?), aliases=COALESCE(aliases,?) WHERE id=?"),
                rusqlite::params![canonical_key(&name), normalized_name(&name), "[]", row.get("id")],
            )?;
        }
        let groups = rows(conn, &format!("SELECT canonical_key, COUNT(*) c FROM {table} WHERE canonical_key<>'' GROUP BY canonical_key HAVING COUNT(*)>1"), [])?;
        let (rel_table, rel_col) = if table == "performers" { ("video_performers", "performer_id") } else { ("video_studios", "studio_id") };
        for group in groups {
            let key = group.get("canonical_key").clone();
            let duplicates = rows(conn, &format!("SELECT * FROM {table} WHERE canonical_key=? ORDER BY id"), [&key])?;
            if duplicates.len() < 2 {
                continue;
            }
            // the record with provider ids, then the one with more videos, then the earliest
            let mut best: Option<((usize, i64, i64), usize)> = None;
            for (i, row) in duplicates.iter().enumerate() {
                let rels: i64 = conn.query_row(&format!("SELECT COUNT(*) c FROM {rel_table} WHERE {rel_col}=?"), [row.get("id")], |r| r.get(0))?;
                let score = (json_map(row.get("provider_ids")).len(), rels, -py::int(row.get("id"))?);
                if best.as_ref().is_none_or(|(s, _)| score > *s) {
                    best = Some((score, i));
                }
            }
            let survivor = &duplicates[best.expect("two rows").1];
            let sid = py::int(survivor.get("id"))?;
            for row in &duplicates {
                let mid = py::int(row.get("id"))?;
                if mid == sid {
                    continue;
                }
                if table == "performers" {
                    conn.execute(
                        "INSERT OR IGNORE INTO video_performers(video_id,performer_id,confidence) SELECT video_id,?,confidence FROM video_performers WHERE performer_id=?",
                        [sid, mid],
                    )?;
                    conn.execute(
                        "INSERT OR IGNORE INTO local_video_performers(video_id,performer_id,created_at) SELECT video_id,?,created_at FROM local_video_performers WHERE performer_id=?",
                        [sid, mid],
                    )?;
                    conn.execute("UPDATE metadata_suggestions SET suggested_performer_id=? WHERE suggested_performer_id=?", [sid, mid])?;
                } else {
                    conn.execute(
                        "INSERT OR IGNORE INTO video_studios(video_id,studio_id,confidence) SELECT video_id,?,confidence FROM video_studios WHERE studio_id=?",
                        [sid, mid],
                    )?;
                }
                let mut fields = vec!["provider_ids=?", "aliases=?"];
                let mut vals: Vec<Value> = vec![
                    Value::Text(merge_provider_maps(survivor.get("provider_ids"), row.get("provider_ids"))),
                    Value::Text(merge_alias_list(survivor.get("aliases"), row.get("name"))?),
                ];
                if !truthy(survivor.get("image_locked")) {
                    fields.push("image=COALESCE(NULLIF(image,''),?)");
                    vals.push(row.get("image").clone());
                }
                if table == "performers" && !truthy(survivor.get("profile_locked")) {
                    fields.push("profile=COALESCE(NULLIF(profile,''),?)");
                    vals.push(row.get("profile").clone());
                }
                vals.push(Value::Integer(sid));
                conn.execute(&format!("UPDATE {table} SET {} WHERE id=?", fields.join(", ")), params_from_iter(vals))?;
                conn.execute(
                    "INSERT INTO entity_merge_audit(entity_type,canonical_key,survivor_id,merged_id,survivor_name,merged_name,reason,created_at) VALUES(?,?,?,?,?,?,?,?)",
                    rusqlite::params![table, key, sid, mid, survivor.get("name"), row.get("name"), "same canonical key after formatting normalization", now()],
                )?;
                conn.execute(&format!("DELETE FROM {table} WHERE id=?"), [mid])?;
            }
        }
    }
    exec(conn, &format!("{f}:create uq_performers_canonical_key"))?;
    exec(conn, &format!("{f}:create uq_studios_canonical_key"))?;
    Ok(())
}

/// The ids in groups of 500, as Python runs its `IN (...)` statements.
fn chunks(ids: &[i64]) -> impl Iterator<Item = &[i64]> {
    ids.chunks(500)
}

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(",")
}

const REPAIR_MEDIA: &str = "identification_state='REPAIR', metadata_source='needs_review', metadata_synced_at=NULL, provider_scene_id=NULL, provider_updated_at=NULL, \
                            site_name=NULL, site_url=NULL, provider_url=NULL, provider_payload=NULL, updated_at=?";

/// `Database._repair_unsafe_title_references`: a scene reference keyed on a title alone (`title:...`) is not an identity. Its videos lose
/// their performers and studios and go back to identification, and the references are removed.
pub fn repair_unsafe_title_references(conn: &Connection) -> R<()> {
    let affected = rows(
        conn,
        "SELECT DISTINCT ra.source_channel, ra.source_message_id FROM reference_aliases ra JOIN reference_keys rk ON rk.canonical_key=ra.canonical_key \
         WHERE rk.canonical_key LIKE 'title:%' AND ra.source_channel IS NOT NULL AND ra.source_message_id IS NOT NULL",
        [],
    )?;
    let mut mids = Vec::new();
    for row in &affected {
        let channel = py::text(row.get("source_channel"))?;
        let message = py::int(row.get("source_message_id"))?;
        let id: Option<i64> = conn
            .query_row("SELECT id FROM media WHERE source_channel=? AND source_message_id=? ORDER BY id DESC LIMIT 1", rusqlite::params![channel, message], |r| {
                r.get(0)
            })
            .optional()?;
        if let Some(id) = id {
            mids.push(id);
        }
    }
    for chunk in chunks(&mids) {
        let ph = placeholders(chunk.len());
        conn.execute(&format!("DELETE FROM video_performers WHERE video_id IN ({ph})"), params_from_iter(chunk))?;
        conn.execute(&format!("DELETE FROM video_studios WHERE video_id IN ({ph})"), params_from_iter(chunk))?;
    }
    let at = now();
    for chunk in chunks(&mids) {
        let mut values: Vec<Value> = vec![Value::Text(at.clone())];
        values.extend(chunk.iter().map(|i| Value::Integer(*i)));
        conn.execute(&format!("UPDATE media SET {REPAIR_MEDIA} WHERE id IN ({})", placeholders(chunk.len())), params_from_iter(values))?;
    }
    conn.execute("DELETE FROM reference_aliases WHERE canonical_key IN (SELECT canonical_key FROM reference_keys WHERE canonical_key LIKE 'title:%')", [])?;
    conn.execute("DELETE FROM reference_keys WHERE canonical_key LIKE 'title:%'", [])?;
    if !mids.is_empty() {
        log_event(conn, "WARN", &format!("Reference safety repair reset {} media records previously linked by title-only scene keys", mids.len()))?;
    }
    Ok(())
}

/// The title as `_repair_ambiguous_title_mappings` compares it: case folded, every run of non-word characters one space.
fn norm_title(value: &Value) -> R<String> {
    let text = casefold(py_strip(&py::text_or_empty(value)?));
    let mut out = String::new();
    let mut gap = false;
    for c in text.chars() {
        if is_word_char(c) {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.push(c);
        } else {
            gap = true;
        }
    }
    Ok(out)
}

const AMBIGUOUS_MARKER: &str = "v18.25_ambiguous_title_repair_done";

/// `Database._repair_ambiguous_title_mappings` (once, remembered in settings): videos that share a title but not their performers lose the
/// links a provider or the catalogue made and go back to identification; verified videos and explicit local links are left alone.
pub fn repair_ambiguous_title_mappings(conn: &Connection) -> R<()> {
    let marker: Option<Value> = conn.query_row("SELECT value FROM settings WHERE key=?", [AMBIGUOUS_MARKER], |r| r.get(0)).optional()?;
    if let Some(v) = marker {
        if py::text_or_empty(&v)? == "1" {
            return Ok(());
        }
    }
    let media = rows(
        conn,
        "SELECT id,source_channel,source_message_id,title,provider_scene_id,identification_state FROM media WHERE TRIM(COALESCE(title,''))<>'' ORDER BY id",
        [],
    )?;
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, row) in media.iter().enumerate() {
        let key = norm_title(row.get("title"))?;
        if !key.is_empty() {
            if !groups.contains_key(&key) {
                order.push(key.clone());
            }
            groups.entry(key).or_default().push(i);
        }
    }
    let mut cast: HashMap<i64, Vec<i64>> = HashMap::new();
    let ids = media.iter().map(|r| py::int(r.get("id"))).collect::<R<Vec<_>>>()?;
    for chunk in chunks(&ids) {
        for link in rows(
            conn,
            &format!("SELECT video_id, performer_id FROM video_performers WHERE video_id IN ({})", placeholders(chunk.len())),
            params_from_iter(chunk),
        )? {
            cast.entry(py::int(link.get("video_id"))?).or_default().push(py::int(link.get("performer_id"))?);
        }
    }
    let mut affected = Vec::new();
    for key in &order {
        let group = &groups[key];
        if group.len() < 2 {
            continue;
        }
        let sets: Vec<Vec<i64>> = group
            .iter()
            .map(|i| {
                let mut s = cast.get(&ids[*i]).cloned().unwrap_or_default();
                s.sort_unstable();
                s
            })
            .collect();
        let mut distinct = sets.clone();
        distinct.sort();
        distinct.dedup();
        if distinct.len() < 2 {
            continue;
        }
        for (i, set) in group.iter().zip(&sets) {
            let row = &media[*i];
            if py::text_or_empty(row.get("identification_state"))? == "VERIFIED" {
                continue;
            }
            if set.is_empty() && !truthy(row.get("provider_scene_id")) {
                continue;
            }
            affected.push(ids[*i]);
        }
    }
    for &mid in &affected {
        conn.execute("DELETE FROM video_performers WHERE video_id=?", [mid])?;
        conn.execute("DELETE FROM video_studios WHERE video_id=?", [mid])?;
        conn.execute(&format!("UPDATE media SET {REPAIR_MEDIA} WHERE id=?"), rusqlite::params![now(), mid])?;
    }
    if !affected.is_empty() {
        log_event(
            conn,
            "WARN",
            &format!("Ambiguous-title metadata repair quarantined {} video mappings for independent fingerprint identification", affected.len()),
        )?;
    }
    conn.execute("INSERT OR REPLACE INTO settings(key,value) VALUES(?,?)", [AMBIGUOUS_MARKER, "1"])?;
    Ok(())
}

const SEARCH_INDEX_VERSION: &str = "search-index-v2";
const SEARCH_TABLES: [(&str, &str); 4] = [("media", "media_fts"), ("performers", "performer_fts"), ("tags", "tag_fts"), ("studios", "studio_fts")];

/// `Database._norm_search`: NFKD, only its ASCII characters, lower case, single spaces.
fn norm_search(value: &Value) -> R<String> {
    let text: String = py::text_or_empty(value)?.nfkd().filter(char::is_ascii).collect();
    Ok(split_join(&text.to_ascii_lowercase()))
}

/// `Database._refresh_normalized_names`.
fn refresh_normalized_names(conn: &Connection) -> R<()> {
    for table in ["performers", "tags", "studios"] {
        for row in rows(conn, &format!("SELECT id,name,normalized_name FROM {table}"), [])? {
            let norm = norm_search(row.get("name"))?;
            // `norm != (r["normalized_name"] or "")`: a text is compared, an empty value is "", any other value always differs
            let same = match row.get("normalized_name") {
                Value::Text(s) if !s.is_empty() => *s == norm,
                v if !truthy(v) => norm.is_empty(),
                _ => false,
            };
            if !same {
                conn.execute(&format!("UPDATE {table} SET normalized_name=? WHERE id=?"), rusqlite::params![norm, row.get("id")])?;
            }
        }
    }
    Ok(())
}

fn search_indexes_in_sync(conn: &Connection, stores: &Stores) -> R<bool> {
    let version = settings::get(conn, stores, "search_index_version", Json::Null)?;
    let version = json_text_or_empty(&version);
    if version != SEARCH_INDEX_VERSION {
        return Ok(false);
    }
    for (table, fts) in SEARCH_TABLES {
        let a: (i64, i64) = conn.query_row(&format!("SELECT COUNT(*), COALESCE(MAX(id),0) FROM {table}"), [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let b: (i64, i64) = conn.query_row(&format!("SELECT COUNT(*), COALESCE(MAX(rowid),0) FROM {fts}"), [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if a != b {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `Database._rebuild_search_indexes`: the search indexes are made again when their version or row counts are not what they should be;
/// the search names of performers, tags and studios are brought up to date either way.
pub fn rebuild_search_indexes(conn: &Connection, stores: &Stores) -> R<()> {
    if search_indexes_in_sync(conn, stores)? {
        return refresh_normalized_names(conn);
    }
    for sql in [
        "DELETE FROM media_fts",
        "INSERT INTO media_fts(rowid,title,filename,caption) SELECT id,COALESCE(title,''),COALESCE(filename,''),COALESCE(caption,'') FROM media",
        "DELETE FROM performer_fts",
        "INSERT INTO performer_fts(rowid,name,aliases) SELECT id,COALESCE(name,''),COALESCE(aliases,'') FROM performers",
        "DELETE FROM tag_fts",
        "INSERT INTO tag_fts(rowid,name) SELECT id,COALESCE(name,'') FROM tags",
        "DELETE FROM studio_fts",
        "INSERT INTO studio_fts(rowid,name) SELECT id,COALESCE(name,'') FROM studios",
    ] {
        conn.execute(sql, [])?;
    }
    refresh_normalized_names(conn)?;
    conn.execute(
        "INSERT INTO settings(key,value) VALUES('search_index_version',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [dumps(&Json::String(SEARCH_INDEX_VERSION.into()), true)],
    )?;
    Ok(())
}

/// `Database._install_search_triggers`: the triggers that keep the search indexes current; an old one that used `INSERT OR REPLACE`
/// (which full-text tables refuse) is replaced.
pub fn install_search_triggers(conn: &Connection) -> R<()> {
    let specs: [(&str, &str, &str, &[&str], &str); 4] = [
        ("media", "media_fts", "title,filename,caption", &["title", "filename", "caption"], "media"),
        ("performers", "performer_fts", "name,aliases", &["name", "aliases"], "performer"),
        ("tags", "tag_fts", "name", &["name"], "tag"),
        ("studios", "studio_fts", "name", &["name"], "studio"),
    ];
    for (table, fts, watched, cols, p) in specs {
        let values = cols.iter().map(|c| format!("COALESCE(new.{c},'')")).collect::<Vec<_>>().join(",");
        let insert = format!("INSERT INTO {fts}(rowid,{}) VALUES(new.id,{values});", cols.join(","));
        let triggers = [
            (format!("{p}_fts_ai"), format!("CREATE TRIGGER {p}_fts_ai AFTER INSERT ON {table} BEGIN DELETE FROM {fts} WHERE rowid=new.id; {insert} END")),
            (
                format!("{p}_fts_au"),
                format!("CREATE TRIGGER {p}_fts_au AFTER UPDATE OF {watched} ON {table} BEGIN DELETE FROM {fts} WHERE rowid=old.id; {insert} END"),
            ),
            (format!("{p}_fts_ad"), format!("CREATE TRIGGER {p}_fts_ad AFTER DELETE ON {table} BEGIN DELETE FROM {fts} WHERE rowid=old.id; END")),
        ];
        for (name, sql) in triggers {
            let existing: Option<Option<String>> = conn.query_row("SELECT sql FROM sqlite_master WHERE type='trigger' AND name=?", [&name], |r| r.get(0)).optional()?;
            let mut existing = existing.flatten().unwrap_or_default();
            if !existing.is_empty() && existing.to_uppercase().contains("INSERT OR REPLACE INTO") {
                conn.execute_batch(&format!("DROP TRIGGER IF EXISTS {name}"))?;
                existing.clear();
            }
            if existing.is_empty() {
                conn.execute_batch(&sql)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_keys_follow_python() {
        // python3 -c "from telegram_archive.engines.entity_identity import *; print(canonical_key(x), normalized_name(x))"
        assert_eq!(canonical_key("Sarah Vandella"), "sarahvandella");
        assert_eq!(canonical_key("SARAH-VANDELLA"), "sarahvandella");
        assert_eq!(canonical_key("  Zoë_O'Neil  "), "zoeoneil");
        assert_eq!(normalized_name("  Zoë   O'Neil "), "zoe o'neil");
        assert_eq!(normalized_name("Straße"), "strasse");
    }

    #[test]
    fn provider_maps_and_aliases_merge_like_python() {
        let a = Value::Text(r#"{"tpdb": "1", "stash": ["x", "y"]}"#.into());
        let b = Value::Text(r#"{"tpdb": "2", "imdb": 0, "stash": "x"}"#.into());
        assert_eq!(merge_provider_maps(&a, &b), r#"{"stash": ["x", "y"], "tpdb": ["1", "2"]}"#);
        assert_eq!(merge_alias_list(&Value::Text(r#"["Sarah V"]"#.into()), &Value::Text(" sarah  v ".into())).unwrap(), r#"["Sarah V"]"#);
        assert_eq!(merge_alias_list(&Value::Null, &Value::Text("Zoë".into())).unwrap(), r#"["Zoë"]"#);
    }

    #[test]
    fn titles_and_search_names_follow_python() {
        assert_eq!(norm_title(&Value::Text("  The Pizza -- Can Wait! ".into())).unwrap(), "the pizza can wait");
        assert_eq!(norm_search(&Value::Text("Zoë  Straße".into())).unwrap(), "zoe strae");
        assert_eq!(norm_search(&Value::Integer(12)).unwrap(), "12");
    }
}
