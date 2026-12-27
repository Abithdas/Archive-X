//! How the local uploader plans its job, against what Python's `run` did up to its first send
//! (`tools/parity/gen_uploader_plan_vectors.py`).

use std::path::PathBuf;

use ax_telegram::fake::FakeTelegram;
use ax_telegram::uploader::*;
use serde_json::{json, Value};

mod upload_world;
use upload_world::*;

const CASES: &str = include_str!("uploader_plan_cases.json");

#[tokio::test]
async fn a_local_upload_planned_as_python_plans_it() {
    let c: Value = serde_json::from_str(CASES).unwrap();
    let wall = c["wall"].as_f64().unwrap();
    let mtime = c["mtime"].as_u64().unwrap();
    for case in c["plans"].as_array().unwrap() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let label = &case["label"];
        let brief = case.get("brief").and_then(Value::as_bool).unwrap_or(false);
        let files: Vec<Value> = match case.get("files") {
            Some(Value::Array(f)) => f.clone(),
            _ if brief => (0..1001).map(|i| json!({"name": format!("w{i:04}.mp4"), "size": 3, "row": 100 + i})).collect(),
            _ => c["two"].as_array().unwrap().clone(),
        };
        let conn = world(folder, case, &files, mtime, wall);
        let mut world_json = c["world"].clone();
        if let Some(me) = case.get("me") {
            world_json["me"] = me.clone();
        }
        let api = FakeTelegram::new(&world_json);
        let state = norm_text_back(case.get("given_state").unwrap_or(&json!({})), folder);
        let host = Host::new(case, files, &c["hd"], wall, folder, state);
        let (result, plan) = match plan_local_upload(&api, &conn, &host).await {
            Ok(p) => {
                let key = |v: &PathBuf| json!(v.to_string_lossy());
                let plan = json!({
                    "dest_id": p.dest_id, "resolution_filter": p.resolution_filter, "max_minutes": p.max_minutes, "orientation": p.orientation,
                    "include_subfolders": p.include_subfolders, "delete_local_after_delivery": p.delete_local_after_delivery,
                    "oversized_file_policy": p.oversized_file_policy, "split_upload": p.split_upload, "ffmpeg": p.ffmpeg, "ffprobe": p.ffprobe,
                    "failed": p.failed, "pending_delivery": p.pending_delivery, "manifest": p.manifest, "total": p.total, "state": p.state,
                    "uploaded": sorted_texts(p.uploaded.clone()), "uploaded_hashes": sorted_texts(p.uploaded_hashes.clone()),
                    "skipped_limit": sorted_texts(p.skipped_limit.clone()), "videos": p.videos.iter().map(key).collect::<Vec<_>>(),
                    "pending": p.pending.iter().map(key).collect::<Vec<_>>(), "automation_owned": p.automation_owned, "work_root": key(&p.work_root),
                });
                (json!({"ok": true}), if brief { json!({"total": p.total}) } else { plan })
            }
            Err(e) => (json!({"error": e.class, "text": e.text}), json!({})),
        };
        assert_eq!(norm(&result, folder), case["result"], "{label}: result");
        let mut events = host.events.into_inner().unwrap();
        let mut checks = host.checks.into_inner().unwrap();
        if brief {
            events.retain(|e| e[0] == "log");
            checks.clear();
        }
        let want = case["events"].as_array().unwrap();
        for (i, (e, w)) in events.iter().zip(want).enumerate() {
            assert_eq!(&norm(e, folder), w, "{label}: event {i}");
        }
        assert_eq!(events.len(), want.len(), "{label}: events");
        let checks: Vec<Value> = checks.iter().map(|v| norm(v, folder)).collect();
        assert_eq!(sorted(&checks), sorted(case["checks"].as_array().unwrap()), "{label}: checks");
        let plan = norm(&plan, folder);
        for (k, w) in case["plan"].as_object().unwrap() {
            if cfg!(windows) && w.is_array() {
                // a set saved sorted: Windows' paths start with the drive letter, so they sort after digits there
                let order = |v: &Value| {
                    let mut items: Vec<String> = v.as_array().unwrap().iter().map(|x| x.to_string()).collect();
                    items.sort();
                    items
                };
                assert_eq!(order(&plan[k]), order(w), "{label}: plan {k}");
                continue;
            }
            assert_eq!(&plan[k], w, "{label}: plan {k}");
        }
        assert_eq!(plan.as_object().map_or(0, |m| m.len()), case["plan"].as_object().unwrap().len(), "{label}: plan");
        assert_eq!(json!(api.calls()), case["calls"], "{label}: calls");
    }
}
