//! `ax_telegram::local_videos` answers as Python's `local_scanner.py` and `local_videos.py` do: every case of `local_videos_cases.json`,
//! recorded by `tools/parity/gen_local_videos_vectors.py`. The walks run over the same folder trees; the index cases write the same files
//! with the same sizes and modified times, and compare each answer, the rows after it and the snapshot folders left.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ax_db::rusqlite::{types::ValueRef, Connection};
use ax_telegram::local_videos as lv;
use serde_json::{json, Value};

fn cases() -> Value {
    serde_json::from_str(include_str!("local_videos_cases.json")).unwrap()
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap()
}

fn at(t: f64) -> SystemTime {
    if t >= 0.0 {
        UNIX_EPOCH + Duration::from_secs_f64(t)
    } else {
        UNIX_EPOCH - Duration::from_secs_f64(-t)
    }
}

#[test]
fn names_titles_ids_and_times_are_pythons() {
    let c = cases();
    let p = &c["pure"];
    for pair in p["splitext"].as_array().unwrap() {
        let (stem, ext) = lv::splitext(s(&pair[0]));
        assert_eq!(json!([stem, ext]), pair[1], "{}", pair[0]);
    }
    for pair in p["titles"].as_array().unwrap() {
        assert_eq!(lv::title_of(s(&pair[0])), s(&pair[1]), "{}", pair[0]);
    }
    for pair in p["resolutions"].as_array().unwrap() {
        assert_eq!(lv::resolution_category(pair[0].as_i64().unwrap()), s(&pair[1]), "{}", pair[0]);
    }
    for case in p["channels"].as_array().unwrap() {
        let ch = s(&case["channel"]);
        assert_eq!(lv::is_local_channel(ch), case["local"].as_bool().unwrap(), "{ch:?}");
        // a folder number past 64 bits has no answer here
        assert_eq!(lv::source_id_of(ch), case["source"].as_i64(), "{ch:?}");
    }
    for pair in p["channel_ids"].as_array().unwrap() {
        assert_eq!(lv::channel_id(pair[0].as_i64().unwrap()), s(&pair[1]));
    }
    for pair in p["mtimes"].as_array().unwrap() {
        assert_eq!(lv::mtime_iso(at(pair[0].as_f64().unwrap())), s(&pair[1]), "{}", pair[0]);
    }
}

fn build_tree(root: &Path, entries: &Value) {
    for e in entries.as_array().unwrap() {
        let p = root.join(s(&e[1]));
        match s(&e[0]) {
            "dir" => fs::create_dir_all(&p).unwrap(),
            "file" => {
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(&p, b"x").unwrap();
            }
            _ => {
                #[cfg(unix)]
                std::os::unix::fs::symlink(root.join(s(&e[2])), &p).unwrap();
            }
        }
    }
}

#[test]
fn walks_find_what_python_finds() {
    let c = cases();
    for w in c["walks"].as_array().unwrap() {
        if w["links"].as_bool() == Some(true) && !cfg!(unix) {
            continue;
        }
        let dir = tempfile::tempdir().unwrap();
        build_tree(dir.path(), &c["tree"]);
        if w["links"].as_bool() == Some(true) {
            build_tree(dir.path(), &c["links"]);
        }
        let excluded: Vec<String> = w["excluded"].as_array().unwrap().iter().map(|e| s(e).to_string()).collect();
        let limit = w["limit"].as_u64().map_or(lv::MAX_FILES, |l| l as usize);
        let found = lv::walk_files(dir.path(), w["recursive"].as_bool().unwrap(), &excluded, limit);
        let real = lv::realpath(dir.path());
        if w["limit"].is_u64() {
            assert_eq!(json!(found.len()), w["found"], "{}", w["name"]);
            continue;
        }
        let mut got: Vec<Value> = found.iter().map(|(p, k)| json!([p.strip_prefix(&real).unwrap().to_string_lossy().replace('\\', "/"), k])).collect();
        got.sort_by_key(|v| v.to_string());
        assert_eq!(Value::Array(got), w["found"], "{}", w["name"]);
    }
}

fn cell(v: ValueRef, folder: &str) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) => {
            let t = String::from_utf8_lossy(t).into_owned();
            match t.strip_prefix(folder) {
                Some(rest) => json!(format!("<folder>{}", rest.replace('\\', "/"))),
                None => json!(t),
            }
        }
        ValueRef::Blob(_) => json!("<blob>"),
    }
}

fn rows(conn: &Connection, sql: &str, folder: &str) -> Value {
    let mut stmt = conn.prepare(sql).unwrap();
    let n = stmt.column_count();
    let out: Vec<Value> = stmt
        .query_map([], |r| Ok(Value::Array((0..n).map(|i| cell(r.get_ref(i).unwrap(), folder)).collect())))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    Value::Array(out)
}

#[test]
fn the_index_of_a_folder_is_pythons() {
    let c = cases();
    for case in c["index"].as_array().unwrap() {
        let name = s(&case["name"]);
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("folder");
        fs::create_dir(&folder).unwrap();
        let real = lv::realpath(&folder);
        let real_text = real.to_string_lossy().into_owned();
        let cache = dir.path().join("player-cache");
        let conn = Connection::open_in_memory().unwrap();
        for sql in c["schema"].as_array().unwrap() {
            conn.execute_batch(s(sql)).unwrap();
        }
        let ch = s(&case["channel"]);
        let mut results = case["results"].as_array().unwrap().iter();
        for step in case["steps"].as_array().unwrap() {
            match s(&step["op"]) {
                "write" => {
                    for f in step["files"].as_array().unwrap() {
                        let p = folder.join(s(&f[0]));
                        fs::create_dir_all(p.parent().unwrap()).unwrap();
                        fs::write(&p, vec![b'v'; f[1].as_u64().unwrap() as usize]).unwrap();
                        fs::File::options().write(true).open(&p).unwrap().set_modified(at(f[2].as_f64().unwrap())).unwrap();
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
                "frames" => {
                    for m in step["mids"].as_array().unwrap() {
                        let p = ax_db::upgrade::preview_frames_path(&cache, ch, m.as_i64().unwrap()).unwrap();
                        fs::create_dir_all(&p).unwrap();
                        fs::write(p.join("frame_01.jpg"), b"f").unwrap();
                    }
                }
                "sql" => conn.execute_batch(s(&step["sql"])).unwrap(),
                _ => {
                    let want = results.next().unwrap();
                    let paths: Vec<PathBuf> = step["paths"].as_array().unwrap().iter().map(|p| real.join(s(p))).collect();
                    let got = lv::index_videos(&conn, &cache, ch, &paths, s(&c["now"])).unwrap();
                    let answer = json!({"videos": got.videos, "added": got.added, "removed": got.removed, "moved": got.moved});
                    assert_eq!(answer, want["answer"], "{name}: the answer to {}", step["paths"]);
                    let frames: Vec<i64> = (1..12)
                        .take_while(|_| ax_db::upgrade::preview_frames_path(&cache, ch, 1).is_some())
                        .filter(|m| ax_db::upgrade::preview_frames_path(&cache, ch, *m).unwrap().exists())
                        .collect();
                    let snapshot = json!({
                        "media": rows(&conn, "SELECT source_channel,source_message_id,filename,title,size,duration,streamable,status,upload_date,created_at,updated_at FROM media ORDER BY source_channel,source_message_id", &real_text),
                        "files": rows(&conn, "SELECT channel_id,message_id,path,size,mtime,probed,snapshots FROM local_video_files ORDER BY channel_id,message_id", &real_text),
                        "thumbnails": rows(&conn, "SELECT source_channel,video_message_id FROM thumbnail_cache ORDER BY 1,2", &real_text),
                        "timelines": rows(&conn, "SELECT source_channel,video_message_id FROM timeline_preview_cache ORDER BY 1,2", &real_text),
                        "frames": frames,
                    });
                    for key in ["media", "files", "thumbnails", "timelines", "frames"] {
                        assert_eq!(snapshot[key], want[key], "{name}: {key} after indexing {}", step["paths"]);
                    }
                }
            }
        }
    }
}
