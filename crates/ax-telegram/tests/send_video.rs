//! Replays `send_video_cases.json`, recorded from Python's `send_video` through the Python fake Telegram by
//! `tools/parity/gen_send_video_vectors.py`, on the Rust fake, the tables of Python's `Database()`, and a [`SendHost`] that answers as
//! the generator's stand-ins do.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use ax_db::rusqlite::{types::ValueRef, Connection};
use ax_db::upgrade::delivery::Delivery;
use ax_telegram::cover::{CoverReuse, Sending};
use ax_telegram::fake::FakeTelegram;
use ax_telegram::local_send::SendError;
use ax_telegram::send_copy::CopyError;
use ax_telegram::send_retry::Pause;
use ax_telegram::send_video::*;
use ax_telegram::transfer::TransferTimer;
use ax_telegram::{Message, TelegramApi};
use serde_json::{json, Value};

const CASES: &str = include_str!("send_video_cases.json");
const SRC: i64 = -1001000000008;
const DST: i64 = -1001000000009;

#[derive(Default)]
struct Pauses(Mutex<Vec<f64>>);

impl Pause for Pauses {
    async fn sleep(&self, seconds: f64) {
        self.0.lock().unwrap().push(seconds);
    }
}

struct Host<'a> {
    case: &'a Value,
    sheet: Vec<u8>,
    still: Vec<u8>,
    now: String,
    identified: Mutex<Vec<Value>>,
    asked: Mutex<Vec<Value>>,
    logs: Mutex<Vec<Value>>,
}

impl SendHost for Host<'_> {
    fn identify(&self, channel_id: i64, message_id: i64, filename: &str, oshash: Option<&str>) -> impl std::future::Future<Output = Result<Value, String>> + Send {
        self.identified.lock().unwrap().push(json!([channel_id, message_id, filename, oshash]));
        std::future::ready(match self.case.get("identify") {
            Some(Value::String(s)) if s == "raise" => Err("RuntimeError".to_string()),
            Some(v) => Ok(v.clone()),
            None => Ok(json!({})),
        })
    }

    fn contact_sheet(&self, _: i64, _: i64, _: &Message) -> impl std::future::Future<Output = Result<Option<(Vec<u8>, String)>, SendError>> + Send {
        let mime = self.case["sheet_mime"].as_str().unwrap_or("image/jpeg").to_string();
        std::future::ready(Ok(match self.case.get("sheet") {
            Some(Value::Null) => None,
            Some(Value::String(s)) if s.is_empty() => Some((Vec::new(), mime)),
            _ => Some((self.sheet.clone(), mime)),
        }))
    }

    fn representative(&self, _: i64, _: i64) -> Option<Vec<u8>> {
        if self.case.get("still").is_some() {
            None
        } else {
            Some(self.still.clone())
        }
    }

    fn record(&self, d: &Delivery) -> Result<Value, CopyError> {
        self.asked.lock().unwrap().push(json!({
            "action": d.action, "audio_codec": d.audio_codec, "bitrate": d.bitrate, "caption": d.caption, "codec": d.codec,
            "destination_channel": d.destination_channel,
            "destination_thumbnail_message_id": Some(d.destination_thumbnail_message_id).filter(|&t| t != 0),
            "destination_video_message_id": d.destination_video_message_id, "duration": d.duration, "file_path": Value::Null,
            "file_size": d.file_size, "filename": d.filename, "fps": d.fps, "height": d.height, "identity_key": d.identity_key,
            "source_channel": d.source_channel, "source_media_id": d.source_media_id, "source_message_id": d.source_message_id, "width": d.width,
        }));
        match self.case["ledger"].as_str() {
            Some("raise") => Err(CopyError::Ledger("no destination channel".into())),
            state => Ok(json!({"library_media_id": self.case["ledger_id"].as_i64().unwrap_or(77), "snapshot_state": state.unwrap_or("READY"), "filename": d.filename})),
        }
    }

    fn cleanup_sheet(&self, _: i64, _: i64) -> Result<(), String> {
        if self.case["cleanup"] == "raise" {
            Err("OSError: the sheet is in use".into())
        } else {
            Ok(())
        }
    }

    fn log(&self, message: &str, level: &str, event: Option<&str>) {
        self.logs.lock().unwrap().push(json!([message, level, event]));
    }

    fn now(&self) -> String {
        self.now.clone()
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

#[test]
fn each_send_to_telegram_as_python_makes_it() {
    let c: Value = serde_json::from_str(CASES).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let sheet: Vec<u8> = (0..c["sheet_size"].as_u64().unwrap() as usize).map(|i| ((i * 3 + 5) & 0xFF) as u8).collect();
    let still: Vec<u8> = (0..c["still_size"].as_u64().unwrap() as usize).map(|i| ((i * 9 + 2) & 0xFF) as u8).collect();
    for case in c["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let conn = Connection::open_in_memory().unwrap();
        for sql in c["schema"].as_array().unwrap().iter().chain([&c["library_view"]]).chain(c["rows"].as_array().unwrap()) {
            conn.execute_batch(sql.as_str().unwrap()).unwrap();
        }
        let conn = Mutex::new(conn);
        let mut world = c["world"].clone();
        world["faults"] = case.get("faults").cloned().unwrap_or(json!([]));
        let api = FakeTelegram::new(&world);
        let pauses = Pauses::default();
        let timer = Mutex::new(TransferTimer::new());
        let sending = Sending { pause: &pauses, timer: &timer, status: None, interval: 15.0 };
        let reuse = CoverReuse::default();
        let bits = AtomicU64::new(1001);
        let random_bits = || bits.fetch_add(1, Ordering::SeqCst);
        let host = Host {
            case,
            sheet: sheet.clone(),
            still: still.clone(),
            now: c["now"].as_str().unwrap().into(),
            identified: Mutex::default(),
            asked: Mutex::default(),
            logs: Mutex::default(),
        };
        let opts = SendOptions { template: case["template"].as_str().unwrap().into(), cover_mode: case["mode"].as_str().unwrap_or("both").into() };
        let got = rt.block_on(send_video(
            &api,
            &sending,
            &reuse,
            &random_bits,
            &conn,
            &host,
            &opts,
            SRC,
            case["message"].as_i64().unwrap_or(10),
            case["target"].as_i64().unwrap_or(DST),
            case["premium"].as_bool().unwrap_or(false),
        ));
        let result = match got {
            Ok(v) => json!({"ok": v}),
            Err(e) => {
                let own = !matches!(e, SendError::Telegram(_) | SendError::Fault(_));
                json!({"error": e.class(), "text": if own { e.to_string() } else { String::new() }})
            }
        };
        let mut want = case["result"].clone();
        if result["text"] == "" {
            want["text"] = json!("");
        }
        assert_eq!(result, want, "{label}");
        assert_eq!(serde_json::to_value(api.calls()).unwrap(), case["calls"], "{label}: calls");
        assert_eq!(json!(*host.identified.lock().unwrap()), case["identified"], "{label}: identification asked");
        assert_eq!(json!(*host.asked.lock().unwrap()), case["asked"], "{label}: the ledger asked");
        assert_eq!(json!(*host.logs.lock().unwrap()), case["logs"], "{label}: log");
        assert_eq!(json!(*pauses.0.lock().unwrap()), case["sleeps"], "{label}: sleeps");
        assert_eq!(dump(&conn.lock().unwrap()), case["tables"], "{label}: tables");
        let ids: Vec<i64> = api.held(DST).iter().map(|h| h.0).collect();
        let found = rt.block_on(api.messages(DST, &ids)).unwrap();
        let left: Vec<Value> = ids
            .iter()
            .zip(found)
            .map(|(id, m)| {
                let d = m.and_then(|m| m.document);
                json!([id, d.is_some(), d.as_ref().and_then(|d| d.cover), d.map(|d| d.name)])
            })
            .collect();
        assert_eq!(json!(left), case["left"], "{label}: messages left");
    }
}
