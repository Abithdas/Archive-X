//! Replays `send_copy_cases.json`, recorded from Python's `engines/telegram_sender.py` (`repair_existing_cover`, `_register_copy`,
//! `_record_verified_send_copy`, `reconcile_existing_send_copy`) by `tools/parity/gen_send_copy_vectors.py`: the repairs through the
//! Rust fake Telegram, the bookkeeping on the tables of Python's own `Database()`.

use std::sync::Mutex;

use ax_db::rusqlite::{types::ValueRef, Connection};
use ax_db::upgrade::delivery::Delivery;
use ax_telegram::cover::{CoverReuse, Sending};
use ax_telegram::fake::FakeTelegram;
use ax_telegram::local_send::SendError;
use ax_telegram::send_copy::*;
use ax_telegram::send_retry::Pause;
use ax_telegram::send_settings::video_fields;
use ax_telegram::transfer::TransferTimer;
use ax_telegram::TelegramApi;
use serde_json::{json, Value};

const CASES: &str = include_str!("send_copy_cases.json");
const SRC: i64 = -1001000000008;
const DST: i64 = -1001000000009;

#[derive(Default)]
struct Pauses(Mutex<Vec<f64>>);

impl Pause for Pauses {
    async fn sleep(&self, seconds: f64) {
        self.0.lock().unwrap().push(seconds);
    }
}

fn sheet(size: usize) -> Vec<u8> {
    (0..size).map(|i| ((i * 7 + 1) & 0xFF) as u8).collect()
}

/// The generator's own texts are compared whole; Telegram's, which the two fakes word differently, by class.
fn own_text(e: &SendError) -> bool {
    !matches!(e, SendError::Telegram(_) | SendError::Fault(_))
}

#[test]
fn each_cover_repair_as_python_makes_it() {
    let c: Value = serde_json::from_str(CASES).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let size = c["thumb_size"].as_u64().unwrap() as usize;
    for case in c["repairs"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let mut world = c["world"].clone();
        world["faults"] = case.get("faults").cloned().unwrap_or(json!([]));
        let api = FakeTelegram::new(&world);
        let pauses = Pauses::default();
        let timer = Mutex::new(TransferTimer::new());
        let sending = Sending { pause: &pauses, timer: &timer, status: None, interval: 15.0 };
        let reuse = CoverReuse::default();
        let asked = Mutex::new(Vec::<Value>::new());
        let thumb = |channel: i64, message: i64| {
            asked.lock().unwrap().push(json!([channel, message]));
            let got = match case.get("thumb") {
                Some(Value::Null) => None,
                Some(Value::String(s)) if s.is_empty() => Some(Vec::new()),
                _ => Some(sheet(size)),
            };
            std::future::ready(got)
        };
        let got = rt.block_on(repair_existing_cover(
            &api,
            &sending,
            &reuse,
            case["source_channel"].as_i64().unwrap_or(SRC),
            case["source"].as_i64().unwrap_or(10),
            case["target_channel"].as_i64().unwrap_or(DST),
            case["target"].as_i64().unwrap_or(20),
            thumb,
        ));
        let result = match got {
            Ok(v) => json!({"ok": v}),
            Err(e) => json!({"error": e.class(), "text": if own_text(&e) { e.to_string() } else { String::new() }}),
        };
        let mut want = case["result"].clone();
        if result["text"] == "" {
            want["text"] = json!("");
        }
        assert_eq!(result, want, "{label}");
        assert_eq!(serde_json::to_value(api.calls()).unwrap(), case["calls"], "{label}: calls");
        assert_eq!(json!(*asked.lock().unwrap()), case["asked"], "{label}: sheet asked for");
        assert_eq!(json!(*pauses.0.lock().unwrap()), case["sleeps"], "{label}: sleeps");
        let ids = [20, 21, 22, 23];
        let found = rt.block_on(api.messages(DST, &ids)).unwrap();
        let covers: serde_json::Map<String, Value> = ids.iter().zip(found).map(|(id, m)| (id.to_string(), json!(m.and_then(|m| m.document.and_then(|d| d.cover))))).collect();
        assert_eq!(Value::Object(covers), case["covers"], "{label}: covers");
    }
}

const DUMPS: [(&str, &str); 7] = [
    ("sent_log", "SELECT * FROM sent_log ORDER BY rowid"),
    ("media", "SELECT * FROM media WHERE source_channel=?1 ORDER BY id"),
    ("video_studios", "SELECT * FROM video_studios ORDER BY video_id, studio_id"),
    ("video_tags", "SELECT * FROM video_tags ORDER BY video_id, tag_id"),
    ("video_performers", "SELECT * FROM video_performers ORDER BY video_id, performer_id"),
    (
        "thumbnail_cache",
        "SELECT source_channel,video_message_id,thumbnail_message_id,mime,width,height,hex(data),source,updated_at FROM thumbnail_cache \
         ORDER BY source_channel, video_message_id",
    ),
    ("channels", "SELECT telegram_id,updated_at FROM channels ORDER BY telegram_id"),
];

fn dump(conn: &Connection) -> Value {
    let mut out = serde_json::Map::new();
    for (name, sql) in DUMPS {
        let mut stmt = conn.prepare(sql).unwrap();
        let n = stmt.column_count();
        let bind: Vec<String> = if sql.contains("?1") { vec![DST.to_string()] } else { Vec::new() };
        let rows: Vec<Value> = stmt
            .query_map(ax_db::rusqlite::params_from_iter(bind), |r| {
                Ok(Value::Array(
                    (0..n)
                        .map(|i| match r.get_ref(i).unwrap() {
                            ValueRef::Null => Value::Null,
                            ValueRef::Integer(v) => json!(v),
                            ValueRef::Real(v) => json!(v),
                            ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                            ValueRef::Blob(b) => json!(b.iter().map(|x| format!("{x:02x}")).collect::<String>()),
                        })
                        .collect(),
                ))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        out.insert(name.into(), Value::Array(rows));
    }
    Value::Object(out)
}

/// What the ledger is asked, as Python's keyword arguments.
fn asked_json(d: &Delivery) -> Value {
    json!({
        "action": d.action,
        "audio_codec": d.audio_codec,
        "bitrate": d.bitrate,
        "caption": d.caption,
        "codec": d.codec,
        "destination_channel": d.destination_channel,
        "destination_thumbnail_message_id": Some(d.destination_thumbnail_message_id).filter(|&t| t != 0),
        "destination_video_message_id": d.destination_video_message_id,
        "duration": d.duration,
        "file_path": d.file_path.as_ref().map(|p| p.to_string_lossy().to_string()),
        "file_size": d.file_size,
        "filename": d.filename,
        "fps": d.fps,
        "height": d.height,
        "identity_key": d.identity_key,
        "source_channel": d.source_channel,
        "source_media_id": d.source_media_id,
        "source_message_id": d.source_message_id,
        "width": d.width,
    })
}

#[test]
fn each_copy_is_booked_as_python_books_it() {
    let c: Value = serde_json::from_str(CASES).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let ch = SRC.to_string();
    let now = c["now"].as_str().unwrap();
    let thumb_size = c["thumb_size"].as_u64().unwrap() as usize;
    for case in c["books"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let conn = Connection::open_in_memory().unwrap();
        for sql in c["schema"].as_array().unwrap() {
            conn.execute_batch(sql.as_str().unwrap()).unwrap();
        }
        if !case["drop_view"].as_bool().unwrap_or(false) {
            conn.execute_batch(c["library_view"].as_str().unwrap()).unwrap();
        }
        for sql in c["rows"].as_array().unwrap().iter().chain(case["rows"].as_array().into_iter().flatten()) {
            conn.execute_batch(sql.as_str().unwrap()).unwrap();
        }
        let conn = Mutex::new(conn);
        let mut world = c["world"].clone();
        world["faults"] = case.get("faults").cloned().unwrap_or(json!([]));
        let api = FakeTelegram::new(&world);
        let asked = Mutex::new(Vec::<Value>::new());
        let answer = case.get("answer").cloned().unwrap_or(json!({"op": "record", "state": "READY"}));
        let record = |d: &Delivery| -> Result<Value, CopyError> {
            asked.lock().unwrap().push(asked_json(d));
            if answer["op"] == "raise" {
                return Err(CopyError::Ledger(answer["text"].as_str().unwrap().into()));
            }
            Ok(json!({
                "library_media_id": 77,
                "destination_channel": d.destination_channel,
                "destination_video_message_id": d.destination_video_message_id,
                "snapshot_state": answer["state"],
                "filename": d.filename,
                "status": "VERIFIED",
            }))
        };
        let sheet = sheet(thumb_size);
        let mut results = Vec::new();
        for step in case["steps"].as_array().unwrap() {
            let message = step["message"].as_i64().unwrap();
            let got: Result<Value, CopyError> = match step["op"].as_str().unwrap() {
                "register" => {
                    let db = conn.lock().unwrap();
                    let v = video_fields(&db, &ch, message, None).unwrap();
                    let snapshot: Option<Vec<u8>> = step["snapshot"].as_str().map(|k| (0..64).map(|i| ((k.as_bytes()[0] as usize + i) & 0xFF) as u8).collect());
                    let target = DST.to_string();
                    let copy = Copy {
                        channel_id: &ch,
                        message_id: message,
                        target_id: &target,
                        sent_id: step["sent"].as_i64().unwrap(),
                        sent_size: step["size"].as_i64().unwrap(),
                        thumb_message_id: step["thumb_message"].as_i64(),
                        has_thumb: step["thumb"].as_bool().unwrap() && !sheet.is_empty(),
                        fields: &v,
                        caption: step["caption"].as_str(),
                        playback_snapshot: snapshot.as_deref(),
                        now,
                    };
                    register_copy(&db, &copy).map(|()| Value::Null).map_err(CopyError::from)
                }
                "delivery" => {
                    let v = video_fields(&conn.lock().unwrap(), &ch, message, None).unwrap();
                    let thumb = step["thumb_message"].as_i64().filter(|&t| t != 0);
                    record(&send_copy_delivery(&ch, message, &DST.to_string(), step["sent"].as_i64().unwrap(), thumb, &v, step["caption"].as_str().unwrap()))
                }
                _ => rt.block_on(reconcile_existing_send_copy(&api, &conn, &ch, message, step["target"].as_i64().unwrap_or(DST), &record)).map(|r| json!(r)),
            };
            results.push(match got {
                Ok(v) => json!({"ok": v}),
                Err(e) => json!({"error": e.class(), "text": e.to_string()}),
            });
        }
        assert_eq!(json!(results), case["results"], "{label}");
        assert_eq!(json!(*asked.lock().unwrap()), case["asked"], "{label}: the ledger asked");
        assert_eq!(serde_json::to_value(api.calls()).unwrap(), case["calls"], "{label}: calls");
        assert_eq!(dump(&conn.lock().unwrap()), case["tables"], "{label}: tables");
    }
}
