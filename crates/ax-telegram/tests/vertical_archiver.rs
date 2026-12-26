//! Replays `vertical_archiver_cases.json` (recorded from Python by `tools/parity/gen_vertical_archiver_vectors.py`): the video
//! dimensions, the state key, the three sends with their FloodWaits and cover reuse, and the thumbnail watchdog.

use std::sync::Mutex;

use ax_telegram::cover::CoverReuse;
use ax_telegram::vertical_archiver::{
    await_thumbnail_watchdog, forward_without_tag, get_video_dimensions, state_key, upload_thumbnail_bytes_document, upload_thumbnail_document, DimsInput, RawAttr, SendError,
    SendHost,
};
use serde_json::{json, Value};

const CASES: &str = include_str!("vertical_archiver_cases.json");

fn attrs(v: &Value) -> Vec<RawAttr> {
    v.as_array()
        .map(|a| {
            a.iter()
                .map(|x| RawAttr {
                    class: x["class"].as_str().unwrap().into(),
                    w: x.get("w").cloned(),
                    h: x.get("h").cloned(),
                    rotation: x.get("rotation").cloned(),
                    supports_streaming: x.get("supports_streaming").cloned(),
                    duration: x.get("duration").cloned(),
                })
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn dimensions_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["dims"].as_array().unwrap() {
        let input = DimsInput {
            document: (!case["document"].is_null()).then(|| attrs(&case["document"])),
            file_width: case.get("width").cloned(),
            file_height: case.get("height").cloned(),
            media_document: attrs(&case["media"]),
        };
        let d = get_video_dimensions(&input);
        assert_eq!(json!([d.width, d.height, d.rotation, d.supports_streaming]), case["out"], "{}", case["label"]);
    }
    for k in all["keys"].as_array().unwrap() {
        assert_eq!(state_key(k[0].as_i64().unwrap(), k[1].as_i64().unwrap(), k[2].as_i64().unwrap()), k[3].as_str().unwrap());
    }
}

struct Host {
    answers: Mutex<Vec<Value>>,
    events: Mutex<Vec<Value>>,
}

impl Host {
    fn push(&self, v: Value) {
        self.events.lock().unwrap().push(v);
    }
    fn answer(&self) -> Result<i64, SendError> {
        let a = self.answers.lock().unwrap().remove(0);
        if let Some(n) = a.as_str().and_then(|s| s.strip_prefix("flood:")) {
            let seconds: i64 = n.parse().unwrap();
            return Err(SendError { class: "Flood".into(), text: format!("A wait of {seconds} seconds is required (caused by SendMediaRequest)"), seconds });
        }
        if let Some(rest) = a.as_str().and_then(|s| s.strip_prefix("text:")) {
            let (class, text) = rest.split_once(':').unwrap();
            return Err(SendError { class: class.into(), text: text.into(), seconds: 0 });
        }
        Ok(a.as_i64().unwrap_or_else(|| a[0].as_i64().unwrap()))
    }
}

impl SendHost for Host {
    type Sent = i64;
    type Uploaded = ();
    async fn send_media(&self, destination: i64, message: i64) -> Result<i64, SendError> {
        self.push(json!(["send_media", destination, message, {"caption": null, "force_document": false, "supports_streaming": false, "allow_cache": true}]));
        self.answer()
    }
    async fn send_bytes(&self, destination: i64, bytes: &[u8], name: &str, force_document: bool) -> Result<i64, SendError> {
        self.push(json!(["send_bytes", destination, String::from_utf8_lossy(bytes), name, {"force_document": force_document, "progress_callback": true}]));
        self.answer()
    }
    async fn send_uploaded(&self, destination: i64, _uploaded: &(), name: &str) -> Result<i64, SendError> {
        self.push(json!(["send_uploaded", destination, [name], {"force_document": true, "mime_type": "image/jpeg"}]));
        self.answer()
    }
    fn timer_flood(&self, seconds: i64) {
        self.push(json!(["timer_flood", seconds]));
    }
    fn timer_reuse(&self, ok: bool) {
        self.push(json!(["timer_reuse", ok]));
    }
    fn print(&self, line: &str) {
        self.push(json!(["print", line]));
    }
    async fn sleep(&self, seconds: i64) {
        self.push(json!(["sleep", seconds]));
    }
}

#[tokio::test]
async fn sends_match_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let cases: Vec<&Value> = ["sends", "names", "thumb_names"].iter().flat_map(|k| all[*k].as_array().unwrap()).collect();
    assert!(cases.len() >= 30);
    for case in cases {
        let label = case["label"].as_str().unwrap();
        let host = Host { answers: Mutex::new(case["answers"].as_array().unwrap().clone()), events: Mutex::new(vec![]) };
        let reuse = CoverReuse::default();
        if case["reuse"] == false {
            reuse.disable();
        }
        let tmp = tempfile::tempdir().unwrap();
        let bytes = case["bytes"].as_str().unwrap_or("").as_bytes().to_vec();
        let got = match case["op"].as_str().unwrap() {
            "forward" => forward_without_tag(&host, 900, 42).await,
            "sheet" => {
                let path = tmp.path().join(case["file"].as_str().unwrap_or("absent.jpg"));
                if !case["file"].is_null() {
                    std::fs::write(&path, &bytes).unwrap();
                }
                upload_thumbnail_document(&host, 900, &path).await
            }
            _ => {
                let uploaded = (case["uploaded"] == true).then_some(());
                upload_thumbnail_bytes_document(&host, &reuse, 900, &bytes, case["video"].as_str().unwrap(), uploaded.as_ref()).await
            }
        };
        match got {
            Ok(id) => assert_eq!(json!(id), case["ok"], "{label}"),
            Err(e) => {
                assert_eq!(Some(e.class.as_str()), case["error"].as_str(), "{label}: {}", e.text);
                assert_eq!(e.text, case["text"].as_str().unwrap(), "{label}");
            }
        }
        assert_eq!(Value::Array(host.events.lock().unwrap().clone()), case["events"], "{label}: events");
        assert_eq!(json!(reuse.enabled()), case["reuse_after"], "{label}: reuse");
    }
}

#[tokio::test(start_paused = true)]
async fn watchdog_matches_python() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    for case in all["watch"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let lines = Mutex::new(Vec::<String>::new());
        let delay = case["delay"].as_f64().unwrap();
        let fail = case["raise"].as_str().map(str::to_string);
        let work = async move {
            tokio::time::sleep(std::time::Duration::from_secs_f64(delay)).await;
            match fail {
                Some(t) => Err(("ValueError".to_string(), t)),
                None => Ok("done".to_string()),
            }
        };
        let got = await_thumbnail_watchdog(work, case["timeout"].as_f64().unwrap(), "clip.mp4", |l| lines.lock().unwrap().push(l.into())).await;
        match got {
            Ok(v) => assert_eq!(json!(v), case["ok"], "{label}"),
            Err((class, text)) => assert_eq!(json!([class, text]), json!([case["error"], case["text"]]), "{label}"),
        }
        assert_eq!(json!(*lines.lock().unwrap()), case["lines"], "{label}: lines");
    }
}

struct Thumb {
    snapshot: Option<Vec<u8>>,
    made: std::path::PathBuf,
}

impl ax_telegram::vertical_archiver::ThumbnailSource for Thumb {
    fn playback_snapshot(&self) -> Option<impl std::future::Future<Output = Result<Vec<u8>, ax_telegram::thumbnail_capture::PyError>> + Send> {
        self.snapshot.clone().map(|b| async move { Ok(b) })
    }
    async fn create_thumbnail(&self) -> Result<std::path::PathBuf, ax_telegram::thumbnail_capture::PyError> {
        Ok(self.made.clone())
    }
    fn video_name(&self) -> String {
        "dir/Clip.mp4".into()
    }
    fn print(&self, _line: &str) {}
}

/// `generate_thumbnail_with_timeout`: with the app's database, the playback snapshot under the video's thumbnail name; else the
/// message's own thumbnail.
#[tokio::test]
async fn thumbnail_source_is_chosen_as_in_python() {
    use ax_telegram::vertical_archiver::generate_thumbnail_with_timeout;
    let tmp = tempfile::tempdir().unwrap();
    let with_db = Thumb { snapshot: Some(b"SNAP".to_vec()), made: tmp.path().join("unused.jpg") };
    let out = generate_thumbnail_with_timeout(&with_db, tmp.path()).await.unwrap();
    assert_eq!(out, tmp.path().join("Clip.jpg"));
    assert_eq!(std::fs::read(&out).unwrap(), b"SNAP");
    let without = Thumb { snapshot: None, made: tmp.path().join("made.jpg") };
    assert_eq!(generate_thumbnail_with_timeout(&without, tmp.path()).await.unwrap(), tmp.path().join("made.jpg"));
}
