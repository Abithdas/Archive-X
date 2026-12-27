//! `ax_telegram::caption` and `ax_telegram::send_settings` answer as Python's `telegram_sender.py` does: every case of
//! `send_caption_cases.json`, recorded by `tools/parity/gen_send_caption_vectors.py`. The database cases run on the tables of Python's
//! own `Database()` and compare each answer and the settings rows after it.

use ax_db::rusqlite::Connection;
use ax_telegram::caption::{self, CaptionFields};
use ax_telegram::send_settings::{self, MessageFacts};
use serde_json::{json, Value};

fn cases() -> Value {
    serde_json::from_str(include_str!("send_caption_cases.json")).unwrap()
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap()
}

fn fields(v: &Value) -> CaptionFields {
    let list = |k: &str| v[k].as_array().unwrap().iter().map(|x| s(x).to_string()).collect();
    CaptionFields {
        title: s(&v["title"]).into(),
        filename: s(&v["filename"]).into(),
        studio: s(&v["studio"]).into(),
        performers: list("performers"),
        tags: list("tags"),
        date: s(&v["date"]).into(),
        duration: v["duration"].as_f64().unwrap(),
        height: v["height"].as_i64().unwrap(),
    }
}

#[test]
fn every_named_reference_reads_as_pythons() {
    let c = cases();
    let entities = c["pure"]["entities"].as_object().unwrap();
    assert_eq!(entities.len(), 2231);
    for (name, text) in entities {
        assert_eq!(caption::unescape(&format!("&{name}")), s(text), "&{name}");
    }
    for pair in c["pure"]["unescape"].as_array().unwrap() {
        assert_eq!(caption::unescape(s(&pair[0])), s(&pair[1]), "{:?}", pair[0]);
    }
}

#[test]
fn tags_durations_and_templates_are_pythons() {
    let c = cases();
    let p = &c["pure"];
    for pair in p["strip_tags"].as_array().unwrap() {
        assert_eq!(caption::strip_tags(s(&pair[0])), s(&pair[1]), "{:?}", pair[0]);
    }
    for pair in p["durations"].as_array().unwrap() {
        assert_eq!(caption::fmt_duration(pair[0].as_f64().unwrap()), s(&pair[1]), "{}", pair[0]);
    }
    for pair in p["remove_hashtags"].as_array().unwrap() {
        assert_eq!(caption::remove_hashtag_placeholders(s(&pair[0])), s(&pair[1]), "{:?}", pair[0]);
    }
    for pair in p["sanitize"].as_array().unwrap() {
        assert_eq!(caption::sanitize_send_template(s(&pair[0])), s(&pair[1]), "{:?}", pair[0]);
    }
    for r in p["remote"].as_array().unwrap() {
        let present: Vec<(&str, bool)> = r["fields"].as_array().unwrap().iter().map(|f| (s(&f[0]), f[1].as_bool().unwrap())).collect();
        assert_eq!(caption::requires_remote_metadata(s(&r["template"]), &present), r["needs"].as_bool().unwrap(), "{r}");
    }
}

#[test]
fn captions_are_pythons() {
    for r in cases()["pure"]["render"].as_array().unwrap() {
        let got = caption::render_caption(s(&r["template"]), &fields(&r["fields"]), r["limit"].as_i64().unwrap());
        assert_eq!(got, s(&r["caption"]), "{}", r["template"]);
    }
}

fn stores(dir: &std::path::Path) -> ax_db::settings::Stores {
    ax_db::settings::Stores {
        secrets: ax_config::secrets::SecretsStore::new(
            ax_core::vault::Vault { secret: None, key_dir: dir.to_path_buf(), encrypted_user_files: Vec::new() },
            dir.join("credentials.json"),
        ),
        provider_keys: dir.join("provider_keys.json"),
    }
}

fn fields_json(v: &send_settings::VideoFields) -> Value {
    let f = &v.fields;
    let row = if v.row.is_empty() { json!({}) } else { json!({"id": v.row["id"], "filename": v.row["filename"], "title": v.row["title"]}) };
    json!({"title": f.title, "filename": f.filename, "studio": f.studio, "performers": f.performers, "tags": f.tags, "date": f.date,
           "duration": f.duration, "height": f.height, "mapping_locks": v.mapping_locks, "row": row})
}

#[test]
fn settings_and_caption_fields_are_pythons() {
    let c = cases();
    for case in c["db"].as_array().unwrap() {
        let name = s(&case["name"]);
        let dir = tempfile::tempdir().unwrap();
        let st = stores(dir.path());
        let conn = Connection::open_in_memory().unwrap();
        for sql in c["schema"].as_array().unwrap() {
            conn.execute_batch(s(sql)).unwrap();
        }
        for sql in case["rows"].as_array().into_iter().flatten() {
            conn.execute_batch(s(sql)).unwrap();
        }
        for (i, (step, want)) in case["steps"].as_array().unwrap().iter().zip(case["results"].as_array().unwrap()).enumerate() {
            let answer = match s(&step["op"]) {
                "settings" => Value::Object(send_settings::send_settings(&conn, &st).unwrap()),
                "save" => Value::Object(send_settings::save_send_settings(&conn, &st, step["data"].as_object().unwrap()).unwrap()),
                "sent" => json!(send_settings::already_sent(&conn, s(&step["channel"]), step["message"].as_i64().unwrap(), s(&step["target"])).unwrap()),
                "sql" => {
                    conn.execute_batch(s(&step["sql"])).unwrap();
                    Value::Null
                }
                _ => {
                    let msg = step["msg"].as_object().map(|m| MessageFacts {
                        file_name: m["file_name"].as_str().map(str::to_string),
                        duration: m["duration"].as_f64().unwrap(),
                        date: m["date"].as_str().map(str::to_string),
                    });
                    fields_json(&send_settings::video_fields(&conn, s(&step["channel"]), step["message"].as_i64().unwrap(), msg.as_ref()).unwrap())
                }
            };
            assert_eq!(answer, want["answer"], "{name}, step {}", i + 1);
            let mut stmt = conn.prepare("SELECT key,value FROM settings WHERE key LIKE 'send_%' OR key LIKE 'content_automation_%' ORDER BY key").unwrap();
            let rows: Vec<Value> = stmt.query_map([], |r| Ok(json!([r.get::<_, String>(0)?, r.get::<_, String>(1)?]))).unwrap().map(Result::unwrap).collect();
            assert_eq!(Value::Array(rows), want["settings"], "{name}, step {}: settings rows", i + 1);
        }
    }
}
