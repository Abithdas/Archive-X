//! `ax_telegram::move_cleanup` deletes the sources of verified moves as Python's `retry_pending_move_deletions` does: every cleanup
//! case of `ax-db/tests/telegram_registry_cases.json` (recorded by `tools/parity/gen_telegram_registry_vectors.py` on the Python fake
//! Telegram) runs here on the Rust fake over the same world and tables, with the same outcome counts, Telegram calls and rows.

use std::sync::Mutex;

use ax_db::rusqlite::Connection;
use ax_telegram::fake::FakeTelegram;
use ax_telegram::move_cleanup::{retry_pending_move_deletions, CleanupPass};
use ax_telegram::TelegramApi;
use serde_json::{json, Map, Value};

const TABLES: [&str; 4] = ["telegram_document_registry", "telegram_document_locations", "telegram_channel_registry_state", "telegram_move_cleanup"];

fn cell(v: ax_db::rusqlite::types::ValueRef<'_>) -> Value {
    use ax_db::rusqlite::types::ValueRef;
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
        ValueRef::Blob(_) => json!("<blob>"),
    }
}

fn dump(c: &Connection) -> Value {
    let mut out = Map::new();
    for table in TABLES {
        let mut stmt = c.prepare(&format!("SELECT * FROM {table} ORDER BY rowid")).unwrap();
        let names: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
        let mut rows = Vec::new();
        let mut q = stmt.query([]).unwrap();
        while let Some(r) = q.next().unwrap() {
            let mut item: Map<String, Value> = names.iter().enumerate().map(|(i, n)| (n.clone(), cell(r.get_ref(i).unwrap()))).collect();
            if table == "telegram_move_cleanup" {
                if let Some(next) = item["next_attempt_at"].as_str().map(str::to_string) {
                    if !["2000-01-01 00:00:00", "2999-01-01 00:00:00"].contains(&next.as_str()) {
                        let minutes: i64 = c.query_row("SELECT CAST(ROUND((julianday(?)-julianday('now'))*1440) AS INTEGER)", [&next], |r| r.get(0)).unwrap();
                        item.insert("next_attempt_at".into(), json!(format!("<in {minutes} minutes>")));
                    }
                }
                if item["status"] == "PENDING" && item["last_error"].as_str().is_some_and(|e| !e.is_empty()) {
                    item.insert("last_error".into(), json!("<error>"));
                }
            }
            rows.push(Value::Object(item));
        }
        out.insert(table.into(), Value::Array(rows));
    }
    let mut stmt = c.prepare("SELECT key,value FROM settings WHERE key LIKE 'inventory_highwater_v1_%' ORDER BY key").unwrap();
    let settings: Vec<Value> = stmt.query_map([], |r| Ok(json!({"key": r.get::<_, String>(0)?, "value": r.get::<_, String>(1)?}))).unwrap().map(Result::unwrap).collect();
    out.insert("settings".into(), Value::Array(settings));
    Value::Object(out)
}

fn sql_value(v: &Value) -> ax_db::rusqlite::types::Value {
    use ax_db::rusqlite::types::Value as S;
    match v {
        Value::Null => S::Null,
        Value::Number(n) => S::Integer(n.as_i64().unwrap()),
        Value::String(s) => S::Text(s.clone()),
        other => panic!("{other}"),
    }
}

#[tokio::test]
async fn every_recorded_cleanup_pass_gives_the_same_outcome_calls_and_rows() {
    let all: Value = serde_json::from_str(include_str!("../../ax-db/tests/telegram_registry_cases.json")).unwrap();
    let cleanups = all["cleanups"].as_array().unwrap();
    assert!(cleanups.len() >= 5);
    for case in cleanups {
        let name = case["name"].as_str().unwrap();
        let dir = tempfile_dir();
        let c = Connection::open(dir.join("a.db")).unwrap();
        for sql in all["schema"].as_array().unwrap() {
            c.execute_batch(sql.as_str().unwrap()).unwrap();
        }
        for seed in case["seed"].as_array().unwrap() {
            let args: Vec<_> = seed[1].as_array().unwrap().iter().map(sql_value).collect();
            c.execute(seed[0].as_str().unwrap(), ax_db::rusqlite::params_from_iter(args)).unwrap();
        }
        for location in case["locations"].as_array().unwrap() {
            let message = location[0].as_i64().unwrap();
            c.execute(
                "INSERT INTO telegram_document_locations(channel_id,message_id,registry_key,location_state,last_seen_at) VALUES(?,?,?,'PRESENT','t')",
                ax_db::rusqlite::params!["-1001000000001", message, format!("doc:{message}")],
            )
            .unwrap();
        }
        let tg = FakeTelegram::new(&case["world"]);
        let conn = Mutex::new(c);
        let pass = retry_pending_move_deletions(&conn, &tg, case["limit"].as_i64().unwrap(), case["now"].as_str().unwrap()).await.unwrap();
        let CleanupPass { checked, deleted, deferred, needs_review } = pass;
        assert_eq!(json!({"checked": checked, "deleted": deleted, "deferred": deferred, "needs_review": needs_review}), case["answer"], "{name}");
        let calls: Map<String, Value> = tg.calls().into_iter().filter(|(_, n)| *n > 0).map(|(k, n)| (k, json!(n))).collect();
        assert_eq!(Value::Object(calls), case["calls"], "{name}: the calls");
        assert_eq!(dump(&conn.lock().unwrap()), case["state"], "{name}: the rows");
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A source Telegram still gives back after its deletion is tried again later, as is a row whose channel is not a number.
#[tokio::test]
async fn a_source_that_stays_or_is_not_a_channel_is_tried_again() {
    struct Stubborn(FakeTelegram);
    impl TelegramApi for Stubborn {
        async fn me(&self) -> ax_telegram::Result<ax_telegram::Me> {
            self.0.me().await
        }
        async fn channel(&self, peer: i64) -> ax_telegram::Result<ax_telegram::Channel> {
            self.0.channel(peer).await
        }
        async fn messages(&self, peer: i64, ids: &[i64]) -> ax_telegram::Result<Vec<Option<ax_telegram::Message>>> {
            self.0.messages(peer, ids).await
        }
        async fn history(&self, peer: i64, offset_id: i64, limit: usize) -> ax_telegram::Result<Vec<ax_telegram::Message>> {
            self.0.history(peer, offset_id, limit).await
        }
        async fn send_file(&self, peer: i64, upload: &ax_telegram::Upload, caption: &str) -> ax_telegram::Result<ax_telegram::Message> {
            self.0.send_file(peer, upload, caption).await
        }
        async fn edit_text(&self, peer: i64, id: i64, text: &str) -> ax_telegram::Result<ax_telegram::Message> {
            self.0.edit_text(peer, id, text).await
        }
        async fn forward(&self, to: i64, from: i64, ids: &[i64]) -> ax_telegram::Result<Vec<Option<ax_telegram::Message>>> {
            self.0.forward(to, from, ids).await
        }
        async fn delete(&self, _peer: i64, ids: &[i64]) -> ax_telegram::Result<usize> {
            Ok(ids.len())
        }
        async fn get_file(&self, location: &ax_telegram::FileLocation, offset: i64, limit: i64) -> ax_telegram::Result<Vec<u8>> {
            self.0.get_file(location, offset, limit).await
        }
    }
    let all: Value = serde_json::from_str(include_str!("../../ax-db/tests/telegram_registry_cases.json")).unwrap();
    let dir = tempfile_dir();
    let c = Connection::open(dir.join("b.db")).unwrap();
    for sql in all["schema"].as_array().unwrap() {
        c.execute_batch(sql.as_str().unwrap()).unwrap();
    }
    for (channel, message) in [("-1001000000001", 10), ("local_upload", 11)] {
        c.execute(
            "INSERT INTO telegram_move_cleanup(source_channel,source_message_id,destination_channel,destination_message_id,document_id,status,created_at,updated_at) \
             VALUES(?,?,'-1001000000002',1,'501','PENDING',?,'t')",
            ax_db::rusqlite::params![channel, message, format!("2026-01-0{}", message - 9)],
        )
        .unwrap();
    }
    let tg = Stubborn(FakeTelegram::new(&all["cleanups"][0]["world"]));
    let conn = Mutex::new(c);
    let pass = retry_pending_move_deletions(&conn, &tg, 10, "now").await.unwrap();
    assert_eq!(pass, CleanupPass { checked: 2, deleted: 0, deferred: 2, needs_review: 0 });
    let errors: Vec<(i64, String, i64)> = conn
        .lock()
        .unwrap()
        .prepare("SELECT source_message_id,last_error,retry_count FROM telegram_move_cleanup ORDER BY source_message_id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        errors,
        vec![(10, "RuntimeError: Telegram still returns the source after deletion".into(), 1), (11, "ValueError: not a Telegram channel id: local_upload".into(), 1)]
    );
    let _ = std::fs::remove_dir_all(dir);
}

fn tempfile_dir() -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!("ax-move-cleanup-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
