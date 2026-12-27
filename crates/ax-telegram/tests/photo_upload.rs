//! Replays `photo_upload_cases.json`, recorded from Python's `engines/photo_uploader.py` by `tools/parity/gen_photo_upload_vectors.py`.

mod winpath;
use std::fs;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};
use winpath::*;

use ax_telegram::local_videos::realpath;
use ax_telegram::photo_upload::*;
use serde_json::{json, Value};

const CASES: &str = include_str!("photo_upload_cases.json");

const TREE: [&str; 18] = [
    "B.JPG",
    "a.jpg",
    "a-c.png",
    "notes.txt",
    "README",
    ".hidden.jpg",
    "raw.CR2",
    "photo.Heic",
    "x.tar.gz",
    "y.jpg.txt",
    "a/b.jpg",
    "a/c.webp",
    "a/deep/d.tiff",
    "a/deep/e",
    "a/.secret/f.jpg",
    ".cache/g.png",
    "Z/z.JPEG",
    "a/b.jpg.bak",
];

/// A path as the recording writes it: the test folder as `<folder>`, `/` between the parts.
fn rel(text: &str, folder: &str) -> String {
    posix(&text.replacen(folder, "<folder>", 1), &[(folder, "<folder>")]).replace('\\', "/")
}

fn sorted(v: &Value) -> Value {
    let mut items: Vec<String> = v.as_array().unwrap().iter().map(|s| s.as_str().unwrap().replace('\\', "/")).collect();
    items.sort();
    json!(items)
}

#[test]
fn photo_folders_are_read_as_python_reads_them() {
    let c: Value = serde_json::from_str(CASES).unwrap();
    let mut ours: Vec<&str> = PHOTO_EXTENSIONS.to_vec();
    ours.sort_unstable();
    assert_eq!(json!(ours), c["extensions"]);

    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    let tree = base.join("tree");
    for name in TREE {
        let p = tree.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, name).unwrap();
    }
    let real = realpath(base).to_string_lossy().into_owned();
    let folders: [(&Path, &str); 4] =
        [(&tree, "the tree"), (&tree.join("a"), "a nested folder"), (&base.join("missing"), "a folder that is not there"), (&tree.join("a.jpg"), "a file")];
    for (case, (folder, label)) in c["folders"].as_array().unwrap().iter().zip(folders) {
        assert_eq!(case["label"], label);
        let shown = folder.to_string_lossy().into_owned();
        for sub in [false, true] {
            let mut got = match find_photos(folder, sub) {
                Ok(found) => json!(found.iter().map(|p| rel(&p.to_string_lossy(), &shown)).collect::<Vec<_>>()),
                Err(e) => json!({"error": os_error_kind(&e)}),
            };
            let mut want = case["found"][if sub { "True" } else { "False" }].clone();
            if cfg!(windows) && got.is_array() {
                // Windows orders paths without regard to letter case, as Python does there; the recording was made on POSIX
                (got, want) = (sorted(&got), sorted(&want));
            }
            assert_eq!(got, want, "{label}: the photos found, subfolders {sub}");
        }
        let mut scan = scan_photo_folder(folder);
        scan["folder"] = json!(rel(scan["folder"].as_str().unwrap(), &real));
        scan["direct_samples"] = sorted(&scan["direct_samples"]);
        scan["nested_samples"] = sorted(&scan["nested_samples"]);
        let mut want = case["scan"].clone();
        if let Some(text) = scan.get("scan_error").and_then(Value::as_str).map(str::to_string) {
            let text = rel(&text, &shown);
            if cfg!(windows) {
                // Windows words the system's errors its own way; the kind of error is the same
                let kind = |t: &str| t.split(':').next().unwrap().to_string();
                assert_eq!(kind(&text), kind(want["scan_error"].as_str().unwrap()), "{label}");
                want["scan_error"] = json!(text);
            }
            scan["scan_error"] = json!(text);
        }
        assert_eq!(scan, want, "{label}: what the folder holds");
    }

    let deep = tree.join("a").join("deep");
    fs::write(deep.join("photo.jpg"), (0..=255u8).collect::<Vec<_>>().repeat(5000)).unwrap();
    fs::write(deep.join("empty.jpg"), b"").unwrap();
    let t = UNIX_EPOCH + Duration::from_nanos(1_700_000_000_123_456_700);
    fs::File::options().write(true).open(deep.join("photo.jpg")).unwrap().set_modified(t).unwrap();
    for case in c["fingerprints"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        match fingerprint_file(&deep.join(name)) {
            Ok(fp) => {
                let key = photo_key(&fp);
                let mut got = fp.to_json();
                got["path"] = json!(rel(&fp.path, &real));
                assert_eq!(got, case["fingerprint"], "{name}");
                assert_eq!(rel(&key, &real), case["key"].as_str().unwrap(), "{name}");
            }
            Err(e) => assert_eq!(json!(e), case["error"], "{name}"),
        }
    }
}

#[test]
fn names_are_compared_as_python_compares_them() {
    let c: Value = serde_json::from_str(CASES).unwrap();
    for d in c["documents"].as_array().unwrap() {
        let attrs: Vec<Option<&str>> = d["attributes"].as_array().map(|a| a.iter().map(Value::as_str).collect()).unwrap_or_default();
        assert_eq!(document_name(d["file_name"].as_str(), &attrs), d["name"].as_str().unwrap(), "{d}");
    }
    for n in c["names"].as_array().unwrap() {
        let name = n["name"].as_str().unwrap();
        assert_eq!(normal_filename(name), n["normal"].as_str().unwrap(), "{name:?}");
        let (ext, stem) = filename_signature(name);
        assert_eq!(json!([ext, stem]), n["signature"], "{name:?}");
    }
    for p in c["pairs"].as_array().unwrap() {
        let (l, r) = (p["left"].as_str().unwrap(), p["right"].as_str().unwrap());
        assert_eq!(filename_similarity(l, r), p["similarity"].as_f64().unwrap(), "{l:?} and {r:?}");
    }
}
