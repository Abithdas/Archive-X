//! Every query the Rust code runs on the big tables (`media`, `jobs`, `telegram_document_*`) must find its rows through an index (lesson 7b of
//! docs/rust-migration-plan.md: a full scan of these tables at every request is what made 30.12.3x slow on large libraries).
//!
//! The SQL is read from the string literals in `crates/*/src`, as the ownership test does, so a new query is checked without being listed.
//! A `format!` template is filled in first (`{marks}` becomes `?`, `{ACTIVE_STATUSES}` its value, `{NAME}` the value of a `const NAME: &str`
//! of the same file, `{}` after `SET` a column, other `{}` a `NULL`). Each query is planned on a database made from `schema.sql`, Python's own schema with its indexes. A step that reads a whole hot
//! table (`SCAN media`, also under an alias, or a walk over a whole index; see `full_scans`) fails unless it is listed in `ALLOWED` with the
//! reason it is fine.
//! A literal that names a hot table but cannot be planned fails too, so nothing slips through as "not SQL".
//!
//! Queries through the library views (`archive_x_library_media` and the like) are not covered: those views read the library as a whole by
//! design, and their cost is measured by the view benchmarks instead.

mod common;

use ax_db::rusqlite::Connection;
use common::{rust_files, string_literals, workspace};
use std::collections::BTreeSet;
use std::fs;

/// SQL (a distinctive part of it) whose whole-table step is fine, and why.
const ALLOWED: [(&str, &str); 18] = [
    (
        "SELECT * FROM media WHERE (oshash=? OR identity_key=?) AND COALESCE(status,'')<>'SOURCE_DELETED' ORDER BY CASE WHEN source_channel='content_automation'",
        "the source of a delivery found by its hash (Python's own, delivery_ledger._find_source_media): only for a delivery whose source \
         is not found by id or message, and only in the two reconciles of the repairs of older data, each behind its done marker \
         (archive_x_delivery_reconcile_v168, archive_x_peer_identity_snapshots_v197), so once per library",
    ),
    (
        "AND NOT EXISTS (SELECT 1 FROM main.video_studios vs WHERE vs.video_id=m.id) LIMIT 1",
        "the missing-studio-links probe before each studio list (Python's own, routes_entity_pages): it stops at the first video with work; \
         on a settled library it reads every row once, measured at 12 ms for 40,000 videos. A done marker would need Python's backfill to \
         keep one; until then it stays",
    ),
    (
        "FROM telegram_document_locations l JOIN telegram_document_registry r ON r.registry_key=l.registry_key LEFT JOIN telegram_channel_registry_state s",
        "the per-channel counts of the source-channels page: a count of every location is what it shows; it walks the channel index in \
         order, with no sort",
    ),
    (
        "SELECT COUNT(*) FROM main.media m WHERE COALESCE(m.status,'') <> 'SOURCE_DELETED'",
        "the library health report's count of active videos (Python's own, library_health.diagnose): a whole-library number by design, \
         read only when the Operations page's health check is opened or refreshed by hand, over a covering index",
    ),
    (
        "AND t.source='playback-snapshot' WHERE COALESCE(m.status,'') <> 'SOURCE_DELETED' AND (t.video_message_id IS NULL",
        "the library health report's count of videos without a snapshot (Python's own, library_health.diagnose): it has to look at every \
         video once; read only when the health check is opened or refreshed by hand, over the channel/message index, one lookup per row",
    ),
    (
        "AND UPPER(COALESCE(m.status,'')) NOT IN ('SOURCE_DELETED','DELETED_BY_ARCHIVE_X') ORDER BY CAST(m.source_channel AS TEXT)",
        "the cross-channel duplicate review (Python's own, channel_duplicate_audit.load_indexed_video_rows): it compares every saved video, so \
         it reads each once, with one index lookup per row for the registry; read only when the Operations page's duplicate review is opened \
         or refreshed by hand, measured at 270 ms for 40,000 videos with their rows fetched",
    ),
    (
        "SELECT COUNT(*) FROM media m JOIN media_field_status fs ON fs.id=m.id WHERE",
        "the count of the scene match review's unresolved videos (Python's own, routes._scene_match_review_unresolved_catalog): no performer, \
         no studio or an unresolved state is worked out for each video, which no index holds; read only when the review page is opened or \
         paged by hand. The count, the page and the channel list (the next two) measured at 225 ms together for 40,000 videos",
    ),
    (
        "fs.missing_performer,fs.missing_studio,fs.unresolved_state FROM media m JOIN media_field_status fs ON fs.id=m.id",
        "the page of the scene match review's unresolved videos (Python's own, as above): the same per-video test, then sorted by state",
    ),
    (
        "SELECT DISTINCT CAST(m.source_channel AS TEXT) AS channel_id, COALESCE(NULLIF(TRIM(c.title),''),'Unknown channel') AS title FROM media m",
        "the channels of the scene match review's unresolved videos (Python's own, as above), for its channel filter",
    ),
    // The upgrade of an old database (ax_db::upgrade) runs Python's opening steps as they are, so it reads what they read.
    (
        "OR lower(filename) LIKE '%.png.mp4' OR lower(filename) LIKE '%.webp.mp4'",
        "the removal of pictures early scans took for videos (Python's own, _repair_legacy_catalogue_ids, at every opening): a match on the \
         end of the name, which no index holds; Python reads it at every start too",
    ),
    (
        "FROM media WHERE TRIM(COALESCE(title,''))<>'' ORDER BY id",
        "the ambiguous-title repair (Python's own, _repair_ambiguous_title_mappings): it groups every titled video, once; a marker in settings \
         keeps it from running again",
    ),
    (
        "INSERT INTO media_fts(rowid,title,filename,caption) SELECT",
        "the search index rebuild (Python's own, _rebuild_search_indexes): it indexes every video, and runs only when the index is out of step",
    ),
    (
        "INSERT OR IGNORE INTO resource_state(media_id,updated_at) SELECT id,? FROM media",
        "the resource state row of every video (Python's own, _ensure_resource_schema, at every opening): over a covering index, each row an \
         index lookup that finds its row already there",
    ),
    (
        "FROM telegram_document_locations WHERE channel_id GLOB '*[^0-9-]*'",
        "the removal of staging rows an old version listed as channels (Python's own, ensure_telegram_registry): once, remembered in settings",
    ),
    (
        "AND CAST(m.source_channel AS TEXT) NOT GLOB '*[^0-9-]*' AND NOT EXISTS(SELECT 1 FROM telegram_document_locations l",
        "the registry rows of videos that have none (Python's own, ensure_telegram_registry, at every opening): every video once, each an \
         index lookup in the locations",
    ),
    (
        "SELECT * FROM telegram_document_locations WHERE CAST(channel_id AS TEXT)=?",
        "the channel-id rekey's document locations under a raw id (Python's own, telegram_identity_migration): the CAST matches ids stored \
         as numbers too. It runs per -100 channel only when the channel set changed since the last clean pass or a video is still under a \
         raw id, behind the legacy_channel_rekey_clean_v1 marker",
    ),
    (
        "SELECT * FROM telegram_document_registry WHERE registry_key LIKE ?",
        "the same rekey's registry rows keyed legacy:<raw id>: (Python's own): LIKE cannot use the primary key's index; behind the same marker",
    ),
    (
        "DELETE FROM telegram_document_registry WHERE registry_key LIKE ? AND NOT EXISTS",
        "the same rekey's sweep of unreferenced legacy:<raw id>: rows (Python's own); behind the same marker",
    ),
];

/// Literals that mention a hot table but are not a query on their own (a fragment joined to others at run time), and what they are.
const NOT_QUERIES: [(&str, &str); 3] = [
    (
        "WITH media_field_status AS (",
        "Python's SCENE_MATCH_FIELD_STATUS_CTE, put in front of the scene match review's queries (native_scene_review.rs); planned as part of each",
    ),
    (
        "LEFT JOIN media sm ON sm.id=",
        "the join the repairs of older data add to their read of the Content Automation ledger when its items have a media id \
         (delivery_ledger.reconcile_verified_deliveries, upgrade/delivery.rs): one primary-key lookup per post",
    ),
    (
        "INSERT OR IGNORE INTO media({}) VALUES({})",
        "the insert of a delivered video with the columns its source row has (record_verified_delivery, upgrade/delivery.rs): one row",
    ),
];

/// The `const NAME: &str = "...";` of a source file, by name.
fn str_consts(source: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let mut rest = source;
    while let Some(at) = rest.find("const ") {
        rest = &rest[at + 6..];
        let Some((name, after)) = rest.split_once(": &str = ") else { continue };
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_') {
            continue;
        }
        if let Some(value) = string_literals(after).into_iter().next() {
            out.insert(name.to_string(), value);
        }
    }
    out
}

fn is_hot(name: &str) -> bool {
    name == "media" || name == "jobs" || name.starts_with("telegram_document_")
}

fn words(sql: &str) -> Vec<String> {
    sql.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
        .filter(|w| !w.is_empty())
        .map(|w| w.to_ascii_lowercase())
        .collect()
}

/// The hot tables a literal reads or writes, with the names they go by in it (the table and any alias).
fn hot_names(sql: &str) -> BTreeSet<String> {
    const NOT_ALIAS: [&str; 22] = [
        "where",
        "join",
        "left",
        "inner",
        "cross",
        "on",
        "set",
        "order",
        "group",
        "limit",
        "using",
        "values",
        "select",
        "union",
        "having",
        "natural",
        "outer",
        "default",
        "returning",
        "indexed",
        "not",
        "and",
    ];
    let w = words(sql);
    let mut names = BTreeSet::new();
    for (i, word) in w.iter().enumerate() {
        if !matches!(word.as_str(), "from" | "join" | "update" | "into") {
            continue;
        }
        let Some(next) = w.get(i + 1) else { continue };
        let table = next.strip_prefix("main.").unwrap_or(next);
        if !is_hot(table) {
            continue;
        }
        names.insert(table.to_string());
        let mut k = i + 2;
        if w.get(k).map(String::as_str) == Some("as") {
            k += 1;
        }
        if let Some(alias) = w.get(k) {
            if !NOT_ALIAS.contains(&alias.as_str()) && !alias.contains('.') {
                names.insert(alias.clone());
            }
        }
    }
    names
}

/// The SQL a `format!` template stands for, as far as planning goes.
fn fill(sql: &str, consts: &std::collections::HashMap<String, String>) -> String {
    let mut out = String::new();
    let mut rest = sql;
    while let Some(open) = rest.find('{') {
        let Some(close) = rest[open..].find('}') else { break };
        let name = &rest[open + 1..open + close];
        out.push_str(&rest[..open]);
        let before = out.trim_end().to_ascii_uppercase();
        out.push_str(match name {
            "marks" => "?",
            "ACTIVE_STATUSES" => ax_db::job_reads::ACTIVE_STATUSES,
            "" if before.ends_with(" SET") => "updated_at=?",
            name if consts.contains_key(name) => consts[name].as_str(),
            _ => "NULL",
        });
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    out
}

/// The whole-table steps of the plan of `sql` on a hot table, or the error that kept it from being planned.
///
/// `SCAN t` reads every row. `SCAN t USING [COVERING] INDEX i` walks an index, which is fine in two cases: `i` is a partial index (it holds
/// only the rows the query wants), or the query has a `LIMIT` and no sort step (the walk is in the wanted order and stops at the limit).
fn full_scans(c: &Connection, sql: &str, names: &BTreeSet<String>) -> Result<Vec<String>, String> {
    let mut st = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).map_err(|e| e.to_string())?;
    let mut rows = st.raw_query();
    let mut details = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        details.push(row.get::<_, String>(3).map_err(|e| e.to_string())?);
    }
    let sorts = details.iter().any(|d| d.contains("TEMP B-TREE"));
    let limited = words(sql).iter().any(|w| w == "limit");
    let partial = |index: &str| {
        c.query_row("SELECT sql FROM sqlite_master WHERE type='index' AND name=?1", [index], |r| r.get::<_, Option<String>>(0))
            .ok()
            .flatten()
            .is_some_and(|ddl| words(&ddl).iter().any(|w| w == "where"))
    };
    let mut found = Vec::new();
    for detail in &details {
        let Some(rest) = detail.strip_prefix("SCAN ") else { continue };
        let mut parts = rest.split_whitespace();
        if !names.contains(&parts.next().unwrap_or("").to_ascii_lowercase()) {
            continue;
        }
        let index = rest.split_once(" INDEX ").map(|(_, i)| i.split_whitespace().next().unwrap_or(""));
        let fine = match index {
            None => false,
            Some(i) => partial(i) || (limited && !sorts),
        };
        if !fine {
            found.push(detail.clone());
        }
    }
    Ok(found)
}

#[test]
fn queries_on_the_big_tables_use_an_index() {
    let c = Connection::open_in_memory().unwrap();
    ax_db::schema::create_fresh(&c).unwrap();
    let root = workspace();
    let mut files = Vec::new();
    rust_files(&root.join("crates"), &mut files);
    files.retain(|f| f.components().any(|p| p.as_os_str() == "src"));
    files.sort();
    let mut problems = Vec::new();
    let mut checked = 0;
    let mut used_allowed = BTreeSet::new();
    let mut used_not_queries = BTreeSet::new();
    for file in &files {
        let shown = file.strip_prefix(&root).unwrap_or(file).display().to_string();
        let source = fs::read_to_string(file).unwrap();
        let consts = str_consts(&source);
        for literal in string_literals(&source) {
            let names = hot_names(&literal);
            if names.is_empty() {
                continue;
            }
            if let Some((key, _)) = NOT_QUERIES.iter().find(|(k, _)| literal.contains(k)) {
                used_not_queries.insert(*key);
                continue;
            }
            // one space for each run of white space, so line ends (LF or CRLF) and indents do not matter
            let sql = fill(&literal, &consts).split_whitespace().collect::<Vec<_>>().join(" ");
            match full_scans(&c, &sql, &names) {
                Err(e) => problems.push(format!("{shown}: cannot plan ({e}): {sql}")),
                Ok(scans) if scans.is_empty() => checked += 1,
                Ok(scans) => {
                    checked += 1;
                    match ALLOWED.iter().find(|(k, _)| sql.contains(k)) {
                        Some((key, _)) => {
                            used_allowed.insert(*key);
                        }
                        None => problems.push(format!("{shown}: {} in: {sql}", scans.join(", "))),
                    }
                }
            }
        }
    }
    for (key, _) in ALLOWED {
        if !used_allowed.contains(key) {
            problems.push(format!("ALLOWED entry no longer matches a query with a whole-table step: {key}"));
        }
    }
    for (key, _) in NOT_QUERIES {
        if !used_not_queries.contains(key) {
            problems.push(format!("NOT_QUERIES entry no longer matches a literal: {key}"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    assert!(checked >= 40, "only {checked} queries found: is the scanner still reading the sources?");
}

#[test]
fn a_full_scan_and_an_alias_are_seen() {
    let c = Connection::open_in_memory().unwrap();
    ax_db::schema::create_fresh(&c).unwrap();
    let sql = "SELECT m.id FROM media m WHERE m.title LIKE ?";
    assert_eq!(full_scans(&c, sql, &hot_names(sql)).unwrap(), ["SCAN m"]);
    let sql = "SELECT id FROM media WHERE id=?";
    assert!(full_scans(&c, sql, &hot_names(sql)).unwrap().is_empty());
    // an ordered walk that stops at the limit is fine; the same walk without the limit reads every row
    let sql = "SELECT * FROM media ORDER BY upload_date DESC, id DESC LIMIT 20";
    assert!(full_scans(&c, sql, &hot_names(sql)).unwrap().is_empty());
    let sql = "SELECT COUNT(*) FROM media INDEXED BY idx_media_upload_date_id";
    assert_eq!(full_scans(&c, sql, &hot_names(sql)).unwrap().len(), 1);
    // a partial index holds only the rows asked for
    let sql = "SELECT COUNT(*) FROM jobs WHERE execution_id IS NOT NULL";
    assert!(full_scans(&c, sql, &hot_names(sql)).unwrap().is_empty());
    // a limit does not help when the rows must be sorted first
    let sql = "SELECT * FROM media ORDER BY title LIMIT 20";
    assert_eq!(full_scans(&c, sql, &hot_names(sql)).unwrap(), ["SCAN media"]);
    let none = std::collections::HashMap::new();
    assert_eq!(fill("UPDATE jobs SET {} WHERE id IN ({marks})", &none), "UPDATE jobs SET updated_at=? WHERE id IN (?)");
    // a constant of the same file is filled in; a name that is not one is a NULL
    let consts = str_consts("const PART: &str = \"FROM media m\";\nconst lower: &str = \"x\";");
    assert_eq!(consts.len(), 1);
    assert_eq!(fill("SELECT m.id {PART} WHERE {other}", &consts), "SELECT m.id FROM media m WHERE NULL");
}
