//! `ax_telegram::channels` answers as Python's three helpers do: every case of `channel_helpers_cases.json`, recorded by
//! `tools/parity/gen_channel_helpers_vectors.py` from `core/telegram_identity.py`, `core/channel_index_state.py` and
//! `core/channel_sync.py`. A photo is compared by what Python made of it (the error, or a JPEG of that size), not by its bytes.

use std::collections::HashMap;
use std::io::Cursor;

use ax_telegram::channels::*;
use base64::Engine;
use serde_json::{json, Map, Value};

fn cases() -> Value {
    serde_json::from_str(include_str!("channel_helpers_cases.json")).unwrap()
}

#[test]
fn peer_ids_are_telethons() {
    for case in cases()["peers"].as_array().unwrap() {
        let kind = case["kind"].as_str().unwrap();
        let answer = match kind {
            "none" => String::new(),
            "raw" => match &case["raw"] {
                Value::String(s) => canonical_raw_id(s),
                other => canonical_raw_id(&other.to_string()),
            },
            _ => {
                let peer = match kind {
                    "peer_channel" | "input_peer_channel" | "channel" => PeerKind::Channel,
                    "peer_chat" | "input_peer_chat" | "chat" => PeerKind::Chat,
                    "peer_user" | "input_peer_user" | "user" => PeerKind::User,
                    other => panic!("unknown kind {other}"),
                };
                canonical_peer_id(peer, case["id"].as_i64().unwrap())
            }
        };
        assert_eq!(json!(answer), case["answer"], "{case}");
    }
}

#[test]
fn change_info_permission_is_pythons() {
    for case in cases()["permissions"].as_array().unwrap() {
        let given = &case["given"];
        let permissions = (case["name"] != "none").then(|| Permissions {
            is_creator: given["creator"].as_bool().unwrap_or(false),
            change_info: given["change_info"].as_bool(),
            admin_change_info: given["admin_change_info"].as_bool().unwrap_or(false),
        });
        assert_eq!(json!(has_change_info_permission(permissions.as_ref())), case["answer"], "{}", case["name"]);
    }
}

#[derive(Default)]
struct Settings(HashMap<String, Value>);

impl IndexStateStore for Settings {
    fn setting(&self, key: &str) -> Option<Value> {
        self.0.get(key).cloned()
    }
    fn set_setting(&mut self, key: &str, value: Value) {
        self.0.insert(key.to_string(), value);
    }
}

#[test]
fn the_index_state_is_pythons() {
    let index = &cases()["index"];
    assert_eq!(json!(DEFAULT_FRESHNESS_SECONDS), index["default_max_age"]);
    for pair in index["keys"].as_array().unwrap() {
        let channel: i64 = match &pair[0] {
            Value::String(s) => s.parse().unwrap(),
            n => n.as_i64().unwrap(),
        };
        assert_eq!(json!(index_state_key(channel)), pair[1]);
    }
    for check in index["checks"].as_array().unwrap() {
        let state: Map<String, Value> = check["state"].as_object().unwrap().clone();
        let (now, max_age) = (check["now"].as_f64().unwrap(), check["max_age"].as_i64().unwrap());
        assert_eq!(freshness(&state, now, max_age), check["freshness"], "freshness of {check}");
        assert_eq!(status(&state, now, max_age), check["status"], "status of {check}");
    }
    for save in index["saves"].as_array().unwrap() {
        let args = &save["args"];
        let mut settings = Settings::default();
        let state = IndexState {
            record_count: args["record_count"].as_i64().unwrap(),
            highest_message_id: args["highest_message_id"].as_i64().unwrap(),
            complete: args["complete"].as_bool().unwrap_or(true),
            dirty: args["dirty"].as_bool().unwrap_or(false),
            indexed_at: save["state"]["indexed_at"].as_f64().unwrap(),
        };
        assert_eq!(save_index_state(&mut settings, -1001234567890, state), save["state"]);
        assert_eq!(settings.0.keys().collect::<Vec<_>>(), vec![save["key"].as_str().unwrap()]);
        assert_eq!(Value::Object(load_index_state(&settings, -1001234567890)), save["loaded"]);
    }
    for load in index["loads"].as_array().unwrap() {
        let mut settings = Settings::default();
        if !load["stored"].is_null() {
            settings.0.insert(index_state_key(7), load["stored"].clone());
        }
        assert_eq!(Value::Object(load_index_state(&settings, 7)), load["loaded"], "{load}");
    }
}

fn one_colour_png(width: u32, height: u32) -> Vec<u8> {
    let picture = image::RgbImage::from_pixel(width, height, image::Rgb([200, 30, 60]));
    let mut out = Cursor::new(Vec::new());
    picture.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

#[test]
fn photos_are_judged_as_python_judges_them() {
    for case in cases()["photos"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let raw = match case.get("png") {
            Some(size) => one_colour_png(size[0].as_u64().unwrap() as u32, size[1].as_u64().unwrap() as u32),
            None => base64::engine::general_purpose::STANDARD.decode(case["bytes"].as_str().unwrap()).unwrap(),
        };
        let answer = match normalize_telegram_photo(&raw) {
            Ok(jpeg) => {
                assert!(jpeg.len() <= PHOTO_MAX_BYTES);
                let back = image::load_from_memory(&jpeg).unwrap();
                assert_eq!(image::guess_format(&jpeg).unwrap(), image::ImageFormat::Jpeg, "{name}");
                json!({"format": "JPEG", "mode": if back.color().has_alpha() { "RGBA" } else { "RGB" }, "size": [back.width(), back.height()]})
            }
            Err(e) => json!({"error": e.message()}),
        };
        assert_eq!(answer, case["answer"], "{name}");
    }
}
