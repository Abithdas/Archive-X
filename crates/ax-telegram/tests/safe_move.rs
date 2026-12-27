//! `ax_telegram::safe_move` copies, verifies and deletes as Python's `engines/safe_message_move.py` does: every case of
//! `safe_move_cases.json`, recorded from Python on the Python fake Telegram by `tools/parity/gen_safe_move_vectors.py`, runs here on
//! the Rust fake over the same world, with the destination copy altered the same way, and gives the same answers, errors, calls and
//! channel contents after every step.

use std::sync::Mutex;

use ax_telegram::fake::FakeTelegram;
use ax_telegram::safe_move::{
    copy_message_verified, delete_verified_source, discover_companion_thumbnail, matches_name, move_message_verified, move_split_group_verified, MoveError, SplitGroup, SplitPart,
};
use ax_telegram::{Channel, FileLocation, Me, Message, Result, TelegramApi, Upload};
use serde_json::{json, Map, Value};

const SRC: i64 = -1001000000001;
const DST: i64 = -1001000000002;

/// The fake, with the destination copy read back altered once.
struct Tampered {
    tg: FakeTelegram,
    tamper: Mutex<Option<Value>>,
}

impl TelegramApi for Tampered {
    async fn me(&self) -> Result<Me> {
        self.tg.me().await
    }
    async fn channel(&self, peer: i64) -> Result<Channel> {
        self.tg.channel(peer).await
    }
    async fn messages(&self, peer: i64, ids: &[i64]) -> Result<Vec<Option<Message>>> {
        let mut found = self.tg.messages(peer, ids).await?;
        if peer == DST && ids.len() == 1 {
            if let Some(Some(m)) = found.first_mut() {
                if let Some(t) = self.tamper.lock().unwrap().take() {
                    let doc = m.document.as_mut().unwrap();
                    if let Some(size) = t.get("size") {
                        doc.size = size.as_i64().unwrap();
                    }
                    if let Some(name) = t.get("name") {
                        doc.name = name.as_str().unwrap().into();
                    }
                    if let Some(id) = t.get("document") {
                        doc.id = id.as_i64().unwrap();
                    }
                    if t.get("media") == Some(&json!(false)) {
                        m.document = None;
                    }
                }
            }
        }
        Ok(found)
    }
    async fn history(&self, peer: i64, offset_id: i64, limit: usize) -> Result<Vec<Message>> {
        self.tg.history(peer, offset_id, limit).await
    }
    async fn send_file(&self, peer: i64, upload: &Upload, caption: &str) -> Result<Message> {
        self.tg.send_file(peer, upload, caption).await
    }
    async fn edit_text(&self, peer: i64, id: i64, text: &str) -> Result<Message> {
        self.tg.edit_text(peer, id, text).await
    }
    async fn forward(&self, to: i64, from: i64, ids: &[i64]) -> Result<Vec<Option<Message>>> {
        self.tg.forward(to, from, ids).await
    }
    async fn delete(&self, peer: i64, ids: &[i64]) -> Result<usize> {
        self.tg.delete(peer, ids).await
    }
    async fn get_file(&self, location: &FileLocation, offset: i64, limit: i64) -> Result<Vec<u8>> {
        self.tg.get_file(location, offset, limit).await
    }
}

/// Telegram's own error texts are Telethon's wording: kept as their class only, as the recorder keeps them.
fn normal(value: Value, key: &str) -> Value {
    let known = ["ValueError", "RuntimeError"];
    match value {
        Value::String(s) if key == "deletion_error" => match s.split_once(": ") {
            Some((cls, _)) if cls.ends_with("Error") && !known.contains(&cls) => json!(format!("{cls}: <text>")),
            _ => json!(s),
        },
        Value::String(s) => {
            let re = regex::Regex::new(r"\b(\w+Error): [^;)]*").unwrap();
            json!(re.replace_all(&s, |c: &regex::Captures| if known.contains(&&c[1]) { c[0].to_string() } else { format!("{}: <text>", &c[1]) }).into_owned())
        }
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k.clone(), normal(v, &k))).collect()),
        Value::Array(a) => Value::Array(a.into_iter().map(|v| normal(v, "")).collect()),
        other => other,
    }
}

fn group(v: &Value) -> SplitGroup {
    let i = |v: &Value, k: &str| v.get(k).and_then(Value::as_i64).unwrap_or(0);
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    SplitGroup {
        group_id: s(v, "group_id"),
        logical_filename: s(v, "logical_filename"),
        total_size: i(v, "total_size"),
        primary_message_id: i(v, "primary_message_id"),
        thumbnail_message_id: i(v, "thumbnail_message_id"),
        parts: v["parts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| SplitPart { part_index: i(p, "part_index"), message_id: i(p, "message_id"), size_bytes: i(p, "size_bytes"), telegram_filename: s(p, "telegram_filename") })
            .collect(),
    }
}

fn id_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

async fn run(api: &Tampered, o: &Value) -> std::result::Result<Value, MoveError> {
    let n = |k: &str| o[k].as_i64().unwrap();
    Ok(match o["op"].as_str().unwrap() {
        "copy" => {
            *api.tamper.lock().unwrap() = o.get("tamper").cloned();
            copy_message_verified(api, SRC, DST, n("message"), o["expected_name"].as_str().unwrap_or("")).await?.to_json()
        }
        "delete" => delete_verified_source(api, SRC, n("message"), &id_text(&o["document"]), &id_text(&o["photo"])).await.to_json(),
        "move" => move_message_verified(api, SRC, DST, n("message")).await?.to_json(),
        "split" => move_split_group_verified(api, SRC, DST, &group(&o["group"])).await?.to_json(),
        "discover" => {
            json!(discover_companion_thumbnail(api, SRC, n("video"), o["name"].as_str().unwrap(), o.get("look_ahead").and_then(Value::as_i64).unwrap_or(3)).await)
        }
        "names" => json!(o["pairs"].as_array().unwrap().iter().map(|p| matches_name(p[0].as_str().unwrap(), p[1].as_str().unwrap())).collect::<Vec<_>>()),
        other => panic!("{other}"),
    })
}

fn held(tg: &FakeTelegram, peer: i64) -> Value {
    json!(tg.held(peer).into_iter().map(|(id, doc, from)| json!([id, doc, from])).collect::<Vec<_>>())
}

#[tokio::test]
async fn every_recorded_step_gives_the_same_answer_calls_and_channels() {
    let all: Value = serde_json::from_str(include_str!("safe_move_cases.json")).unwrap();
    let cases = all["cases"].as_array().unwrap();
    assert!(cases.len() >= 12);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let api = Tampered { tg: FakeTelegram::new(&case["world"]), tamper: Mutex::new(None) };
        for (step, (o, want)) in case["ops"].as_array().unwrap().iter().zip(case["results"].as_array().unwrap()).enumerate() {
            let mut got = Map::new();
            match run(&api, o).await {
                Ok(answer) => {
                    got.insert("answer".into(), normal(answer, ""));
                }
                Err(e) => {
                    let text = match &e {
                        MoveError::Telegram(_) => "<text>".to_string(),
                        other => other.to_string(),
                    };
                    got.insert("error".into(), json!(e.py_class()));
                    got.insert("text".into(), json!(text));
                }
            }
            *api.tamper.lock().unwrap() = None;
            let calls: Map<String, Value> = api.tg.calls().into_iter().filter(|(_, n)| *n > 0).map(|(k, n)| (k, json!(n))).collect();
            got.insert("calls".into(), Value::Object(calls));
            got.insert("held".into(), json!({"source": held(&api.tg, SRC), "destination": held(&api.tg, DST)}));
            assert_eq!(Value::Object(got), *want, "{name} step {step} ({})", o["op"]);
        }
    }
}

/// What the fake cannot show: a photo (it has none) and a deletion Telegram does not carry out.
struct PhotoAndStubborn {
    tg: FakeTelegram,
    photo_of: i64,
    stays: i64,
}

impl TelegramApi for PhotoAndStubborn {
    async fn me(&self) -> Result<Me> {
        self.tg.me().await
    }
    async fn channel(&self, peer: i64) -> Result<Channel> {
        self.tg.channel(peer).await
    }
    async fn messages(&self, peer: i64, ids: &[i64]) -> Result<Vec<Option<Message>>> {
        let mut found = self.tg.messages(peer, ids).await?;
        for m in found.iter_mut().flatten() {
            if m.id == self.photo_of && peer == SRC {
                m.document = None;
                m.photo = Some(555);
            }
        }
        Ok(found)
    }
    async fn history(&self, peer: i64, offset_id: i64, limit: usize) -> Result<Vec<Message>> {
        self.tg.history(peer, offset_id, limit).await
    }
    async fn send_file(&self, peer: i64, upload: &Upload, caption: &str) -> Result<Message> {
        self.tg.send_file(peer, upload, caption).await
    }
    async fn edit_text(&self, peer: i64, id: i64, text: &str) -> Result<Message> {
        self.tg.edit_text(peer, id, text).await
    }
    async fn forward(&self, to: i64, from: i64, ids: &[i64]) -> Result<Vec<Option<Message>>> {
        self.tg.forward(to, from, ids).await
    }
    async fn delete(&self, peer: i64, ids: &[i64]) -> Result<usize> {
        let kept: Vec<i64> = ids.iter().copied().filter(|id| *id != self.stays).collect();
        self.tg.delete(peer, &kept).await
    }
    async fn get_file(&self, location: &FileLocation, offset: i64, limit: i64) -> Result<Vec<u8>> {
        self.tg.get_file(location, offset, limit).await
    }
}

#[tokio::test]
async fn a_photo_is_deleted_by_its_id_and_a_sheet_that_stays_is_said_to() {
    let all: Value = serde_json::from_str(include_str!("safe_move_cases.json")).unwrap();
    let world = &all["cases"][0]["world"];
    let api = PhotoAndStubborn { tg: FakeTelegram::new(world), photo_of: 52, stays: 12 };
    let refused = delete_verified_source(&api, SRC, 52, "", "556").await;
    assert!(!refused.source_deleted);
    let deleted = delete_verified_source(&api, SRC, 52, "", "555").await;
    assert!(deleted.source_deleted, "{deleted:?}");
    assert_eq!(api.tg.held(SRC).iter().filter(|m| m.0 == 52).count(), 0);
    let stays = delete_verified_source(&api, SRC, 10, "7001", "").await;
    assert!(stays.source_deleted, "message 10 is not the one that stays");

    let api = PhotoAndStubborn { tg: FakeTelegram::new(world), photo_of: 0, stays: 12 };
    let mut g = group(&all["cases"][5]["ops"][0]["group"]);
    g.thumbnail_message_id = 12;
    let moved = move_split_group_verified(&api, SRC, DST, &g).await.unwrap();
    assert!(moved.thumbnail_warning.ends_with("; it is still in the source channel"), "{}", moved.thumbnail_warning);
    assert!(!moved.source_deletion_pending, "the volumes went; only the sheet stays");
}
