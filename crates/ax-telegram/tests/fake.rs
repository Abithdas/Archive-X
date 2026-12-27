//! The Rust fake Telegram answers as the Python one (`tools/tests/fake_telegram.py`): every case of `fake_cases.json`, recorded from
//! Python by `tools/parity/gen_fake_telegram_vectors.py`, is played here call by call, and each answer and the count of calls compared.

use ax_telegram::fake::{FakeTelegram, ACCESS_HASH};
use ax_telegram::{FileLocation, Message, TelegramApi, TelegramError, Upload, Video};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn ids(v: &Value) -> Vec<i64> {
    v.as_array().unwrap().iter().map(|i| i.as_i64().unwrap()).collect()
}

fn plain_message(m: &Message) -> Value {
    let document = m.document.as_ref().map(|d| {
        json!({"id": d.id, "name": d.name, "mime": d.mime, "size": d.size, "file_reference": String::from_utf8(d.file_reference.clone()).unwrap(),
               "video": d.video.as_ref().map(|v| json!({"w": v.w, "h": v.h, "duration": v.duration}))})
    });
    json!({"id": m.id, "peer": m.peer, "text": m.text, "date": m.date, "document": document, "forwarded_from": m.forwarded_from})
}

fn plain_messages(ms: Vec<Option<Message>>) -> Value {
    Value::Array(ms.iter().map(|m| m.as_ref().map(plain_message).unwrap_or(Value::Null)).collect())
}

fn plain_error(e: TelegramError) -> Value {
    match e {
        TelegramError::FloodWait { seconds } => json!({"error": "flood_wait", "seconds": seconds}),
        other => json!({"error": other.kind()}),
    }
}

async fn call(tg: &FakeTelegram, c: &Value) -> Result<Value, TelegramError> {
    let peer = c["peer"].as_i64().unwrap_or(0);
    Ok(match c["op"].as_str().unwrap() {
        "me" => {
            let me = tg.me().await?;
            json!({"id": me.id, "username": me.username, "premium": me.premium})
        }
        "entity" => {
            let ch = tg.channel(peer).await?;
            json!({"id": ch.id, "title": ch.title})
        }
        "messages" => plain_messages(tg.messages(peer, &ids(&c["ids"])).await?),
        "history" => {
            let page = tg.history(peer, c["offset_id"].as_i64().unwrap(), c["limit"].as_u64().unwrap() as usize).await?;
            Value::Array(page.iter().map(plain_message).collect())
        }
        "send" => {
            let video =
                c.get("video")
                    .filter(|v| v.is_object())
                    .map(|v| Video { w: v["w"].as_i64().unwrap(), h: v["h"].as_i64().unwrap(), duration: v["duration"].as_f64().unwrap() });
            let upload = Upload { name: c["name"].as_str().unwrap().into(), size: c["size"].as_i64().unwrap(), mime: c["mime"].as_str().unwrap().into(), video };
            plain_message(&tg.send_file(peer, &upload, c["caption"].as_str().unwrap()).await?)
        }
        "edit" => plain_message(&tg.edit_text(peer, c["id"].as_i64().unwrap(), c["text"].as_str().unwrap()).await?),
        "forward" => plain_messages(tg.forward(c["to"].as_i64().unwrap(), c["from"].as_i64().unwrap(), &ids(&c["ids"])).await?),
        "delete" => json!({"deleted": tg.delete(peer, &ids(&c["ids"])).await?}),
        "get_file" => {
            let id = c["document"].as_i64().unwrap();
            let file_reference = match c.get("reference") {
                Some(r) => r.as_str().unwrap().as_bytes().to_vec(),
                None => tg.reference(id).unwrap_or_default(),
            };
            let access_hash = c.get("access_hash").and_then(Value::as_i64).unwrap_or(ACCESS_HASH);
            let data = tg.get_file(&FileLocation { id, access_hash, file_reference }, c["offset"].as_i64().unwrap(), c["limit"].as_i64().unwrap()).await?;
            json!({"len": data.len(), "sha256": format!("{:x}", Sha256::digest(&data))})
        }
        other => panic!("unknown op {other}"),
    })
}

#[tokio::test]
async fn every_case_answers_as_python() {
    let cases: Value = serde_json::from_str(include_str!("fake_cases.json")).unwrap();
    let cases = cases["cases"].as_array().unwrap();
    assert!(cases.len() >= 8);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let tg = FakeTelegram::new(&case["world"]);
        for (i, r) in case["results"].as_array().unwrap().iter().enumerate() {
            let got = call(&tg, &r["call"]).await.unwrap_or_else(plain_error);
            assert_eq!(got, r["answer"], "{name}: call {i} {}", r["call"]);
        }
        let calls: Value = serde_json::to_value(tg.calls()).unwrap();
        assert_eq!(calls, case["calls"], "{name}: calls");
    }
}

/// The trait is what Phase 4's code will be written against: a reader generic over it runs on the fake.
async fn read_whole<T: TelegramApi>(tg: &T, peer: i64, id: i64) -> Result<Vec<u8>, TelegramError> {
    let mut message = tg.messages(peer, &[id]).await?.remove(0).ok_or(TelegramError::MessageIdInvalid)?;
    let mut out = Vec::new();
    let mut refreshed = false;
    while (out.len() as i64) < message.document.as_ref().unwrap().size {
        let location = message.document.as_ref().unwrap().location();
        match tg.get_file(&location, out.len() as i64, ax_telegram::ONE_MIB).await {
            Ok(part) => {
                out.extend(part);
                refreshed = false;
            }
            Err(TelegramError::FileReferenceExpired) if !refreshed => {
                refreshed = true;
                message = tg.messages(peer, &[id]).await?.remove(0).ok_or(TelegramError::MessageIdInvalid)?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

#[tokio::test]
async fn a_reader_written_against_the_trait_runs_on_the_fake() {
    let world = json!({"channels": [{"id": -1001000000001_i64, "messages": [
        {"id": 5, "document": {"id": 7001, "name": "a.mp4", "size": 3 * 1024 * 1024 + 17}}]}], "reference_lifetime": 2});
    let tg = FakeTelegram::new(&world);
    let data = read_whole(&tg, -1001000000001, 5).await.unwrap();
    assert_eq!(data, ax_telegram::fake::document_bytes(7001, 0, 3 * 1024 * 1024 + 17));
    // four reads of 1 MiB; the reference lasts two, so the third read is refused once and the message read again
    assert_eq!(tg.calls()["get_messages"], 2);
    assert_eq!(tg.calls()["get_file"], 5);
}

#[tokio::test]
async fn a_floodwait_reaches_the_caller_and_is_not_retried() {
    let world = json!({"channels": [{"id": -1001000000001_i64, "messages": []}],
                       "faults": [{"method": "send_file", "call": 1, "error": "flood_wait", "seconds": 42}]});
    let tg = FakeTelegram::new(&world);
    let upload = Upload { name: "a".into(), size: 1, mime: "x/y".into(), video: None };
    assert_eq!(tg.send_file(-1001000000001, &upload, "").await, Err(TelegramError::FloodWait { seconds: 42 }));
    assert_eq!(tg.log(), vec![("send_file".to_string(), Some(-1001000000001))]);
    assert!(tg.send_file(1000000001, &upload, "").await.is_ok()); // the bare id is the same channel
}
