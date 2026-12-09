//! Every query the Rust code runs on the big tables (`media`, `jobs`, `telegram_document_*`) must find its rows through an index (lesson 7b of
//! docs/rust-migration-plan.md: a full scan of these tables at every request is what made 30.12.3x slow on large libraries).
//!
//! The SQL is read from the string literals in `crates/*/src`, as the ownership test does, so a new query is checked without being listed.
//! A `format!` template is filled in first (`{marks}` becomes `?`, `{ACTIVE_STATUSES}` its value, `{}` after `SET` a column, other `{}` a
//! `NULL`). Each query is planned on a database made from `schema.sql`, Python's own schema with its indexes. A step that reads a whole hot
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
const ALLOWED: [(&str, &str); 5] = [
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
];

/// Literals that mention a hot table but are not a query on their own (a fragment joined to others at run time), and what they are.
const NOT_QUERIES: [(&str, &str); 0] = [];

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
fn fill(sql: &str) -> String {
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
        for literal in string_literals(&fs::read_to_string(file).unwrap()) {
            let names = hot_names(&literal);
            if names.is_empty() {
                continue;
            }
            if let Some((key, _)) = NOT_QUERIES.iter().find(|(k, _)| literal.contains(k)) {
                used_not_queries.insert(*key);
                continue;
            }
            // one space for each run of white space, so line ends (LF or CRLF) and indents do not matter
            let sql = fill(&literal).split_whitespace().collect::<Vec<_>>().join(" ");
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
    assert_eq!(fill("UPDATE jobs SET {} WHERE id IN ({marks})"), "UPDATE jobs SET updated_at=? WHERE id IN (?)");
}
