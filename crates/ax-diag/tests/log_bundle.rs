//! Replays `log_bundle_cases.json`, recorded from `core/log_bundle.py` by `tools/parity/gen_log_bundle_vectors.py`.

use ax_core::pyjson::dumps_with;
use ax_diag::log_bundle::{build_bundle, build_to_file, bundle_name, environment_text, list_logs, read_tail, redact, unique_path, BundleOptions, LocalTime};
use serde_json::{json, Value};
use std::io::Read;
use std::path::Path;

fn cases() -> Value {
    serde_json::from_str(include_str!("log_bundle_cases.json")).expect("cases")
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap()).collect()
}

/// 2027-01-15 08:12:45 at UTC+05:30, the time the cases were made with.
const NOW: LocalTime = LocalTime { year: 2027, month: 1, day: 15, hour: 8, minute: 12, second: 45, offset_seconds: 5 * 3600 + 30 * 60 };
const LATER: LocalTime = LocalTime { year: 2027, month: 1, day: 15, hour: 8, minute: 13, second: 0, offset_seconds: 0 };

fn write_tree(dir: &Path, tree: &Value) {
    for row in tree.as_array().unwrap() {
        let p = dir.join(row[0].as_str().unwrap());
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, unhex(row[1].as_str().unwrap())).unwrap();
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(row[2].as_u64().unwrap());
        std::fs::File::options().write(true).open(&p).unwrap().set_modified(at).unwrap();
    }
}

fn py(v: &Value) -> String {
    dumps_with(v, false, (", ", ": "))
}

#[test]
fn texts_are_redacted_like_python() {
    let all = cases();
    for pair in all["redact"].as_array().unwrap() {
        assert_eq!(redact(pair[0].as_str().unwrap()), pair[1].as_str().unwrap(), "{}", pair[0]);
    }
}

#[test]
fn environment_names_and_bundle_names_are_pythons() {
    let all = cases();
    for pair in all["environ"].as_array().unwrap() {
        let env: serde_json::Map<String, Value> = serde_json::from_str(pair[0].as_str().unwrap()).unwrap();
        let env: Vec<(String, String)> = env.into_iter().map(|(k, v)| (k, v.as_str().unwrap().to_string())).collect();
        assert_eq!(environment_text(&env), pair[1].as_str().unwrap());
    }
    assert_eq!(NOW.isoformat(), all["now"].as_str().unwrap());
    for pair in all["isoformats"].as_array().unwrap() {
        let t = LocalTime { offset_seconds: pair[0].as_i64().unwrap() as i32, ..NOW };
        assert_eq!(t.isoformat(), pair[1].as_str().unwrap());
    }
    assert_eq!(bundle_name(&NOW), all["bundle_name"].as_str().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let first = bundle_name(&NOW);
    std::fs::write(dir.path().join(&first), b"").unwrap();
    std::fs::write(dir.path().join(first.replace(".zip", "-2.zip")), b"").unwrap();
    assert_eq!(unique_path(dir.path(), &first).file_name().unwrap().to_str().unwrap(), all["unique"].as_str().unwrap());
}

#[test]
fn logs_are_listed_and_cut_like_python() {
    let all = cases();
    let dir = tempfile::tempdir().unwrap();
    for name in ["TREE", "TREE2"] {
        std::fs::create_dir(dir.path().join(name)).unwrap();
        write_tree(&dir.path().join(name), &all["trees"][name]);
    }
    for listing in all["listings"].as_array().unwrap() {
        let limit = listing["limit"].as_u64().unwrap() as usize;
        let root = dir.path().join(listing["tree"].as_str().unwrap());
        let (found, skipped) = list_logs(&root, limit);
        let found: Vec<String> = found.iter().map(|p| p.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/")).collect();
        assert_eq!(json!(found), listing["found"], "limit {limit}");
        assert_eq!(Value::Array(skipped), listing["skipped"], "limit {limit}");
    }
    for case in all["tails"].as_array().unwrap() {
        let p = dir.path().join("tail.txt");
        std::fs::write(&p, unhex(case["data"].as_str().unwrap())).unwrap();
        let (text, size, cut) = read_tail(&p, case["max_bytes"].as_u64().unwrap()).unwrap();
        assert_eq!(json!([text, size, cut]), json!([case["text"], case["size"], case["cut"]]), "{}", case["name"]);
    }
}

/// The entries as Python's reader saw them: name, compression, date (the README's and the manifest's are the clock's) and text.
fn entries(data: &[u8]) -> Vec<Value> {
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(data)).unwrap();
    (0..z.len())
        .map(|i| {
            let mut f = z.by_index(i).unwrap();
            let mut text = String::new();
            f.read_to_string(&mut text).unwrap();
            let t = f.last_modified().unwrap();
            let name = f.name().unwrap().to_string();
            let date = if name == "README.txt" || name == "manifest.json" { Value::Null } else { json!([t.year(), t.month(), t.day(), t.hour(), t.minute(), t.second()]) };
            json!({"name": name, "deflated": f.compression() == zip::CompressionMethod::Deflated, "date_time": date, "text": text})
        })
        .collect()
}

#[test]
fn bundles_are_pythons() {
    let all = cases();
    for case in all["bundles"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path(), &all["trees"][case["tree"].as_str().unwrap()]);
        let extras: Vec<(String, Value)> = serde_json::from_str::<Vec<(String, Value)>>(case["extras"].as_str().unwrap()).unwrap();
        let o = BundleOptions {
            now: NOW,
            written_at: LATER,
            app_version: case["version"].as_str().unwrap(),
            max_file_bytes: case["max_file_bytes"].as_u64().unwrap(),
            max_total_bytes: case["max_total_bytes"].as_u64().unwrap(),
        };
        let mut buf = std::io::Cursor::new(Vec::new());
        let manifest = build_bundle(&mut buf, dir.path(), &extras, &o).unwrap();
        assert_eq!(py(&manifest), case["manifest"].as_str().unwrap(), "{name}: manifest");
        assert_eq!(Value::Array(entries(buf.get_ref())), case["entries"], "{name}");
    }
}

#[test]
fn a_bundle_saved_to_a_folder_takes_a_free_name_and_leaves_no_part_file() {
    let all = cases();
    let logs = tempfile::tempdir().unwrap();
    write_tree(logs.path(), &all["trees"]["TREE"]);
    let out = tempfile::tempdir().unwrap();
    let o = BundleOptions { now: NOW, written_at: LATER, app_version: "1", max_file_bytes: 1024, max_total_bytes: 1 << 20 };
    let (first, _) = build_to_file(out.path(), logs.path(), &[], &o).unwrap();
    let (second, manifest) = build_to_file(out.path(), logs.path(), &[], &o).unwrap();
    assert_eq!(first.file_name().unwrap().to_str().unwrap(), "archive-x-logs-2027-01-15_08-12-45.zip");
    assert_eq!(second.file_name().unwrap().to_str().unwrap(), "archive-x-logs-2027-01-15_08-12-45-2.zip");
    assert_eq!(manifest["created"], "2027-01-15T08:12:45+05:30");
    let mut names: Vec<String> = std::fs::read_dir(out.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    assert_eq!(names.len(), 2, "{names:?}");
}
