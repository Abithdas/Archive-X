//! `ax_telegram::local_scan` scans a local folder as Python's `local_scanner.scan_source` does: every case of `local_scan_cases.json`,
//! recorded by `tools/parity/gen_local_scan_vectors.py`. The same pictures and files are written with the same modified times; after each
//! scan the answer, the folder's photo, source, scan-state and video rows and its progress are compared. Message ids follow the order the
//! file system lists a folder in, so each is shown as the path it first had, as the recording does.

use std::collections::HashMap;
use std::fs;
use std::time::{Duration, UNIX_EPOCH};

use ax_db::rusqlite::{types::ValueRef, Connection};
use ax_telegram::local_scan::{self, ScanError};
use base64::Engine;
use serde_json::{json, Value};

fn cases() -> Value {
    serde_json::from_str(include_str!("local_scan_cases.json")).unwrap()
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap()
}

fn rows(conn: &Connection, sql: &str, arg: &str, folder: &str) -> Vec<Vec<Value>> {
    let mut stmt = conn.prepare(sql).unwrap();
    let n = stmt.column_count();
    stmt.query_map([arg], |r| {
        Ok((0..n)
            .map(|i| match r.get_ref(i).unwrap() {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(v) => json!(v),
                ValueRef::Real(v) => json!(v),
                ValueRef::Text(t) => json!(local(&String::from_utf8_lossy(t), folder)),
                ValueRef::Blob(_) => json!("<blob>"),
            })
            .collect())
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

/// A path under the test folder as the recording writes it: `<folder>` and `/` (Windows writes `\\`).
fn local(text: &str, folder: &str) -> String {
    match text.strip_prefix(folder) {
        Some(rest) => format!("<folder>{}", if cfg!(windows) { rest.replace('\\', "/") } else { rest.to_string() }),
        None => match text.find(folder) {
            Some(at) => format!("{}{}", &text[..at], local(&text[at..], folder)),
            None => text.to_string(),
        },
    }
}

fn labelled(found: Vec<Vec<Value>>, labels: &mut HashMap<i64, Value>, at: usize) -> Value {
    let mut out: Vec<Vec<Value>> = found
        .into_iter()
        .map(|mut r| {
            let id = r[0].as_i64().unwrap();
            let label = labels.entry(id).or_insert_with(|| r[at].clone()).clone();
            r[0] = label;
            r
        })
        .collect();
    out.sort_by(|a, b| s(&a[0]).cmp(s(&b[0])));
    json!(out)
}

#[test]
fn folder_scans_are_pythons() {
    let c = cases();
    let now = s(&c["now"]);
    let pictures = c["pictures"].as_object().unwrap();
    for case in c["cases"].as_array().unwrap() {
        let name = s(&case["name"]);
        let dir = tempfile::tempdir().unwrap();
        // as long a path as the recording's, so an error cut at 300 characters is cut at the same place
        let length = c["folder_length"].as_u64().unwrap() as usize;
        let base = ax_telegram::local_videos::realpath(dir.path()).to_string_lossy().chars().count();
        assert!(base + 8 < length, "the temporary folder's path is too long for the recording");
        let folder = dir.path().join(format!("folder{}", "x".repeat(length - base - 7)));
        fs::create_dir(&folder).unwrap();
        let real = ax_telegram::local_videos::realpath(&folder).to_string_lossy().into_owned();
        assert_eq!(real.chars().count(), length);
        let cache = dir.path().join("player-cache");
        let conn = Connection::open_in_memory().unwrap();
        for sql in c["schema"].as_array().unwrap() {
            conn.execute_batch(s(sql)).unwrap();
        }
        for sql in case["rows"].as_array().unwrap() {
            conn.execute_batch(&s(sql).replace("<folder>", &real)).unwrap();
        }
        let mut results = case["results"].as_array().unwrap().iter();
        let (mut photo_labels, mut video_labels) = (HashMap::new(), HashMap::new());
        for step in case["steps"].as_array().unwrap() {
            match s(&step["op"]) {
                "write" => {
                    for f in step["files"].as_array().unwrap() {
                        let p = folder.join(s(&f[0]));
                        fs::create_dir_all(p.parent().unwrap()).unwrap();
                        fs::write(&p, base64::engine::general_purpose::STANDARD.decode(s(&pictures[s(&f[1])])).unwrap()).unwrap();
                        let t = UNIX_EPOCH + Duration::from_secs_f64(f[2].as_f64().unwrap());
                        fs::File::options().write(true).open(&p).unwrap().set_modified(t).unwrap();
                    }
                }
                "move" => {
                    let to = folder.join(s(&step["to"]));
                    fs::create_dir_all(to.parent().unwrap()).unwrap();
                    fs::rename(folder.join(s(&step["from"])), to).unwrap();
                }
                "delete" => {
                    for p in step["paths"].as_array().unwrap() {
                        fs::remove_file(folder.join(s(p))).unwrap();
                    }
                }
                "remove_folder" => fs::remove_dir_all(&folder).unwrap(),
                _ => {
                    let want = results.next().unwrap();
                    let sid = step["source"].as_i64().unwrap();
                    let answer = match local_scan::scan_source(&conn, &cache, sid, now) {
                        Ok(d) => json!({"photos": d.photos, "videos": d.videos, "added": d.added, "removed": d.removed, "moved": d.moved}),
                        Err(ScanError::NoFolder(id)) => json!(format!("KeyError: 'no local folder {id}'")),
                        Err(ScanError::Failed(text)) => json!(local(&text, &real)),
                        Err(e) => panic!("{name}: {e}"),
                    };
                    assert_eq!(answer, want["answer"], "{name}: the answer for folder {sid}");
                    let ch = ax_telegram::local_videos::channel_id(sid);
                    let photos = rows(&conn, "SELECT message_id,filename,mime_type,size,width,height,message_date,source_kind,local_path,cached_at,created_at,updated_at FROM photo_library_items WHERE channel_id=?", &ch, &real);
                    assert_eq!(labelled(photos, &mut photo_labels, 8), want["photos"], "{name}: photos of folder {sid}");
                    let source = rows(&conn, "SELECT id,path,last_status,last_error,last_scan_at,photos,videos FROM local_sources WHERE id=?", &sid.to_string(), &real);
                    assert_eq!(json!(source), want["source"], "{name}: folder {sid}");
                    let state = rows(
                        &conn,
                        "SELECT channel_id,status,last_scan_at,photos_found,messages_scanned,last_error,updated_at FROM photo_library_scan_state WHERE channel_id=?",
                        &ch,
                        &real,
                    );
                    assert_eq!(json!(state), want["state"], "{name}: scan state of folder {sid}");
                    let videos = rows(&conn, "SELECT source_message_id,filename,size FROM media WHERE source_channel=?", &ch, &real);
                    assert_eq!(labelled(videos, &mut video_labels, 1), want["videos"], "{name}: videos of folder {sid}");
                    let mut progress = local_scan::progress(sid);
                    progress.remove("started");
                    assert_eq!(Value::Object(progress), want["progress"], "{name}: progress of folder {sid}");
                }
            }
        }
    }
}
