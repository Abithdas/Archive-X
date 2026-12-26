//! The local uploader's file helpers against what Python's `engines/uploader.py` answered (`tools/parity/gen_uploader_vectors.py`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

use ax_db::rusqlite::Connection;
use ax_telegram::fake::FakeTelegram;
use ax_telegram::send_retry::Pause;
use ax_telegram::uploader::*;
use serde_json::{json, Map, Value};

const CASES: &str = include_str!("uploader_cases.json");

fn cases() -> Value {
    serde_json::from_str(CASES).unwrap()
}

fn list(c: &Value, key: &str) -> Vec<Value> {
    c[key].as_array().unwrap().clone()
}

fn text(v: &Value) -> String {
    v.as_str().unwrap().to_string()
}

/// A path as the cases write it: `/` between parts.
fn shown(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// The case folder written `<folder>`, in its normalized form and as it is.
fn norm(s: &str, folder: &Path) -> String {
    let mut out = s.to_string();
    for f in [norm_source_path(folder), folder.to_string_lossy().into_owned()] {
        out = out.replace(&f, "<folder>");
    }
    out.replace('\\', "/")
}

/// The cases were recorded where Python sorts paths by their text; on Windows it sorts them with case folded, as the port does.
fn platform_order(expected: &Value) -> Value {
    let mut names: Vec<String> = expected.as_array().unwrap().iter().map(text).collect();
    if cfg!(windows) {
        names.sort_by_key(|n| n.to_lowercase().split('/').map(str::to_string).collect::<Vec<_>>());
    }
    json!(names)
}

struct NoPause;

impl Pause for NoPause {
    async fn sleep(&self, _seconds: f64) {}
}

#[test]
fn the_app_s_own_files_known_as_python_knows_them() {
    for case in list(&cases(), "artifacts") {
        let got = is_app_artifact(Path::new(case["path"].as_str().unwrap()), Path::new(case["folder"].as_str().unwrap()));
        assert_eq!(got, case["artifact"].as_bool().unwrap(), "{case}");
    }
}

#[test]
fn the_delivered_name_as_python_gives_it() {
    for case in list(&cases(), "names") {
        assert_eq!(delivered_filename(Path::new(case["name"].as_str().unwrap())), text(&case["delivered"]), "{case}");
    }
}

#[test]
fn orientation_and_sizes_as_python_works_them_out() {
    let c = cases();
    for case in list(&c, "orientations") {
        assert_eq!(display_orientation(&case["width"], &case["height"], case["rotation"].as_i64().unwrap()), case["orientation"], "{case}");
    }
    for case in list(&c, "scales") {
        let got = scale_even(case["width"].as_i64().unwrap(), case["height"].as_i64().unwrap(), case["target"].as_i64().unwrap());
        let got = match got {
            Ok((w, h)) => json!({"ok": [w, h]}),
            Err(e) => json!({"error": "RuntimeError", "text": e}),
        };
        assert_eq!(got, case["result"], "{case}");
    }
    for case in list(&c, "prepares") {
        let src = PathBuf::from(case["src"].as_str().unwrap());
        let got = prepare_video_command("ffmpeg", &src, case["codec"].as_str().unwrap(), case["width"].as_i64().unwrap(), case["height"].as_i64().unwrap());
        let (result, calls) = match got {
            Ok((out, args)) => (json!({"ok": shown(&out)}), json!([args.iter().map(|a| a.replace('\\', "/")).collect::<Vec<_>>()])),
            Err(e) => (json!({"error": "RuntimeError", "text": e}), json!([])),
        };
        assert_eq!(result, case["result"], "{case}");
        assert_eq!(calls, case["calls"], "{case}");
    }
}

#[test]
fn ffprobe_s_answer_read_as_python_reads_it() {
    let c = cases();
    for case in list(&c, "probes") {
        let got = match ffprobe_meta(case["stdout"].as_str().unwrap()) {
            Ok(meta) => json!({"ok": meta}),
            Err(e) => json!({"error": "RuntimeError", "text": probe_failure(Path::new("/v/Clip One.mkv"), &e)}),
        };
        assert_eq!(got, case["result"], "{case}");
    }
    for case in list(&c, "rotations") {
        assert_eq!(ffprobe_rotation(case["stdout"].as_str().unwrap()), case["rotation"].as_i64().unwrap(), "{case}");
    }
}

#[test]
fn an_mp4_s_index_found_as_python_finds_it() {
    for case in list(&cases(), "indexes") {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(case["name"].as_str().unwrap());
        let hex = case["hex"].as_str().unwrap();
        let bytes: Vec<u8> = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect();
        fs::write(&path, bytes).unwrap();
        assert_eq!(mp4_index_is_first(&path), case["first"].as_bool().unwrap(), "{case}");
    }
}

#[test]
fn the_queue_ordered_as_python_orders_it() {
    let c = cases();
    for case in list(&c, "sorts") {
        let videos: Vec<PathBuf> = case["videos"].as_array().unwrap().iter().map(|v| PathBuf::from(v.as_str().unwrap())).collect();
        let manifest: Map<String, Value> = case["manifest"].as_object().unwrap().clone();
        let got = match sort_local_upload_candidates(&videos, &manifest) {
            Ok(order) => json!({"ok": order.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>()}),
            Err(e) => json!({"error": "ValueError", "text": e}),
        };
        assert_eq!(got, case["result"], "{case}");
    }
    for case in list(&c, "hashes") {
        assert_eq!(local_message_id(case["oshash"].as_str().unwrap()), case["id"].as_i64().unwrap(), "{case}");
    }
}

#[test]
fn a_folder_s_videos_found_as_python_finds_them() {
    let c = cases();
    for case in list(&c, "trees") {
        let dir = tempfile::tempdir().unwrap();
        for rel in case["files"].as_array().unwrap() {
            let p = dir.path().join(rel.as_str().unwrap());
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, b"x").unwrap();
        }
        for rel in case["dirs"].as_array().unwrap() {
            fs::create_dir_all(dir.path().join(rel.as_str().unwrap())).unwrap();
        }
        let rel = |ps: Vec<PathBuf>| -> Value { json!(ps.iter().map(|p| shown(p.strip_prefix(dir.path()).unwrap())).collect::<Vec<_>>()) };
        assert_eq!(rel(find_videos(dir.path(), false).unwrap()), platform_order(&case["flat"]), "{case}");
        assert_eq!(rel(find_videos(dir.path(), true).unwrap()), platform_order(&case["deep"]), "{case}");
    }
    for case in list(&c, "changing") {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("v.mp4");
        let now = case["now"].as_f64().unwrap();
        if case.get("missing").is_none() {
            fs::write(&p, b"x").unwrap();
            let at = UNIX_EPOCH + Duration::from_secs_f64(now - case["age"].as_f64().unwrap());
            fs::File::options().write(true).open(&p).unwrap().set_modified(at).unwrap();
        }
        assert_eq!(is_still_changing(&p, now), case["changing"].as_bool().unwrap(), "{case}");
    }
}

#[test]
fn the_library_name_repaired_as_python_repairs_it() {
    for case in list(&cases(), "library") {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE media(id INTEGER PRIMARY KEY, filename TEXT, source_channel TEXT, source_message_id INTEGER);
             INSERT INTO media VALUES(1,'Movie.ts','-1001',5),(2,'Edited Name.ts','-1001',6),(3,'Movie.mp4','-1001',7),(4,NULL,'-1001',8),
                                     (5,'dir/Clip.mkv','-1001',9);",
        )
        .unwrap();
        fix_library_extension(&conn, case["channel"].as_str().unwrap(), case["message_id"].as_i64().unwrap(), case["name"].as_str().unwrap()).unwrap();
        let mut stmt = conn.prepare("SELECT id,filename FROM media ORDER BY id").unwrap();
        let rows: Vec<Value> = stmt.query_map([], |r| Ok(json!([r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?]))).unwrap().map(Result::unwrap).collect();
        assert_eq!(json!(rows), case["rows"], "{case}");
    }
}

#[test]
fn content_automation_s_files_known_as_python_knows_them() {
    for case in list(&cases(), "owned") {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let conn = Connection::open_in_memory().unwrap();
        if case.get("table").is_none() {
            conn.execute_batch("CREATE TABLE automation_items(id INTEGER PRIMARY KEY, local_path)").unwrap();
            for row in case["rows"].as_array().unwrap() {
                let value: ax_db::rusqlite::types::Value = match row {
                    Value::String(s) => ax_db::rusqlite::types::Value::Text(s.replace("{f}", &folder.to_string_lossy())),
                    Value::Null => ax_db::rusqlite::types::Value::Null,
                    v if v.is_i64() => ax_db::rusqlite::types::Value::Integer(v.as_i64().unwrap()),
                    v => ax_db::rusqlite::types::Value::Real(v.as_f64().unwrap()),
                };
                conn.execute("INSERT INTO automation_items(local_path) VALUES(?)", [value]).unwrap();
            }
        }
        // The paths come back with `/` already: any `\\` left would be the port's.
        let mut owned: Vec<String> = automation_owned_paths(&conn).iter().map(|p| p.replace(&norm_source_path(folder), "<folder>")).collect();
        owned.sort();
        assert_eq!(json!(owned), case["owned"], "{case}");
    }
}

#[tokio::test]
async fn a_verified_source_removed_as_python_removes_it() {
    for case in list(&cases(), "deletes") {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let target = folder.join("Clip One.mp4");
        match case["make"].as_str() {
            Some("file") => fs::write(&target, b"video").unwrap(),
            Some("dir") => fs::create_dir(&target).unwrap(),
            _ => {}
        }
        if case.get("neighbour").is_some() {
            fs::write(folder.join("Other.mp4"), b"keep").unwrap();
        }
        let logs = Mutex::new(Vec::new());
        let log = |m: &str, level: &str| logs.lock().unwrap().push(json!([norm(m, folder), level]));
        let attempts = case.get("attempts").and_then(Value::as_i64).unwrap_or(20);
        let ok = delete_verified_source_file(&target, Some(&log), attempts, 0.0, &NoPause, &|| "0123abcd".into()).await;
        let mut left: Vec<String> = fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(ok, case["ok"].as_bool().unwrap(), "{case}");
        assert_eq!(json!(logs.into_inner().unwrap()), case["logs"], "{case}");
        assert_eq!(json!(left), case["left"], "{case}");
    }
}

#[tokio::test]
async fn the_newest_message_read_as_python_reads_it() {
    let c = cases();
    let fake = FakeTelegram::new(&c["telegram"]["world"]);
    for pair in c["telegram"]["latest"].as_array().unwrap() {
        assert_eq!(latest_destination_message_id(&fake, pair[0].as_i64().unwrap()).await.unwrap(), pair[1].as_i64().unwrap(), "{pair}");
    }
}
