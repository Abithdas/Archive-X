//! Start-up recovery must change the database and log like Python's `JobManager.start()`. Recorded by
//! `tools/parity/gen_recovery_vectors.py`: a starting database, then the rows afterwards, the log lines and the Content Automation reset.

use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use ax_db::jobs;
use ax_db::leases::Now;
use ax_db::rusqlite::Connection;
use ax_jobs::recovery::{self, TempRoots};
use serde_json::{json, Value};

mod common;
use common::{load, state};

fn age_folder(dir: &Path, base: i64, age: i64) {
    std::fs::create_dir(dir).unwrap();
    let t = UNIX_EPOCH + Duration::from_secs((base - age) as u64);
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        open.write(true).custom_flags(0x0200_0000); // FILE_FLAG_BACKUP_SEMANTICS: a folder can be opened only with it
    }
    open.open(dir).unwrap().set_times(std::fs::FileTimes::new().set_accessed(t).set_modified(t)).unwrap();
}

#[test]
fn startup_recovery_like_python() {
    let cases: Value = serde_json::from_str(include_str!("recovery_cases.json")).unwrap();
    let base = cases["base"].as_i64().unwrap();
    let launch = cases["launch_id"].as_str().unwrap();
    let mut checked = 0;
    for (name, case) in cases["cases"].as_object().unwrap() {
        let c = Connection::open_in_memory().unwrap();
        ax_db::schema::create_fresh(&c).unwrap();
        load(&c, &case["start"]);
        assert_eq!(state(&c), case["start"], "{name}: the starting rows load as recorded");
        let tmp = tempfile::tempdir().unwrap();
        for t in case["temp"].as_array().unwrap() {
            age_folder(&tmp.path().join(t[0].as_str().unwrap()), base, t[1].as_i64().unwrap());
        }
        let data_tmp = tempfile::tempdir().unwrap(); // the data folder's own `tmp`, empty
        jobs::set_clock_for_tests(Some(base));
        c.execute_batch("BEGIN IMMEDIATE").unwrap();
        let roots = [tmp.path(), data_tmp.path()];
        let out = recovery::startup(&c, Now { secs: base, micros: 0 }, launch, &TempRoots { roots: &roots, older_than_seconds: 86_400 }).unwrap();
        c.execute_batch("COMMIT").unwrap();
        jobs::set_clock_for_tests(None);

        let end = state(&c);
        for t in end.as_object().unwrap().keys() {
            assert_eq!(end[t], case["end"][t], "{name}: table {t}");
        }
        let logs: Vec<Value> = out
            .logs
            .iter()
            .map(|l| json!({"message": l.message, "level": l.level, "event": l.event, "job_id": l.job_id, "details": l.details}))
            .collect();
        assert_eq!(json!(logs), case["logs"], "{name}: log lines");
        let resets = case["reset_content_automation"].as_array().unwrap();
        assert_eq!(out.reset_content_automation, !resets.is_empty(), "{name}: Content Automation reset");
        assert!(resets.iter().all(|r| r == &json!(true)), "{name}: Python reset to not started, not paused");
        let mut left: Vec<String> = std::fs::read_dir(tmp.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        left.sort();
        assert_eq!(json!(left), case["temp_left"], "{name}: temporary folders left");
        checked += 1;
    }
    assert!(checked >= 7, "every recorded case replayed");
}

#[test]
fn the_clean_shutdown_marker_is_written_like_python() {
    let c = Connection::open_in_memory().unwrap();
    ax_db::schema::create_fresh(&c).unwrap();
    let line = recovery::mark_clean_shutdown(&c, Now { secs: 1_930_713_967, micros: 0 }, "launch-x").unwrap();
    let v: String = c.query_row("SELECT value FROM settings WHERE key='recovery.clean_shutdown'", [], |r| r.get(0)).unwrap();
    assert_eq!(v, r#"{"clean": true, "launch_id": "launch-x", "timestamp": "2031-03-08T05:26:07+00:00"}"#);
    assert_eq!(line.event, "recovery.clean_shutdown");
}

/// What the job routes read and write through recovery (`recovery_snapshot`, `RecoveryCoordinator.record`,
/// `clear_maintenance_suppression`), as `jobs/recovery.py` and `jobs/manager.py` do it.
#[test]
fn the_job_routes_recovery_reads_and_writes() {
    let c = Connection::open_in_memory().unwrap();
    ax_db::schema::create_fresh(&c).unwrap();
    ax_jobs::execution::ensure_tables(&c).unwrap();
    let new = |status: &str| {
        let id = jobs::create_job(&c, "UPLOAD_LOCAL", &jobs::NewJob::default()).unwrap();
        c.execute("UPDATE jobs SET status=? WHERE id=?", [status, &id]).unwrap();
        id
    };
    let (a, _b, _r) = (new("INTERRUPTED"), new("INTERRUPTED"), new("RECOVERING"));
    c.execute_batch(
        "INSERT INTO idempotency_records VALUES ('k1','j','op','STARTED',NULL,'t','t'),('k2','j','op','FAILED',NULL,'t','t'),('k3','j','op','COMPLETED',NULL,'t','t');",
    )
    .unwrap();
    recovery::record_operation(&c, "launch-x", &a, "RETRY_QUEUED", "QUEUED", "Retry", json!({"source": "api"})).unwrap();
    let snap = recovery::recovery_snapshot(&c, "launch-x").unwrap();
    assert_eq!(snap["launch_id"], "launch-x");
    assert_eq!((snap["interrupted"].clone(), snap["recovering"].clone(), snap["pending_idempotency"].clone()), (json!(2), json!(1), json!(2)));
    assert_eq!(snap["resource_leases"], json!(0));
    let events = snap["events"].as_array().unwrap();
    assert_eq!(events.len(), 4, "the three created and the retry, newest first");
    let first = &events[0];
    assert_eq!((first["job_id"].as_str(), first["event_type"].as_str(), first["status"].as_str()), (Some(a.as_str()), Some("RETRY_QUEUED"), Some("QUEUED")));
    assert_eq!((first["operation"].as_str(), first["launch_id"].as_str()), (Some("Retry"), Some("launch-x")));
    assert_eq!(first["payload"], json!("{\"source\":\"api\"}"), "the payload as it is stored");
    let keys: Vec<&String> = first.as_object().unwrap().keys().collect();
    assert_eq!(keys.len(), 12, "{keys:?}");

    recovery::clear_maintenance_suppression(&c, "asset_prefetch", "Operator explicitly retried maintenance").unwrap();
    let stored: String = c.query_row("SELECT value FROM settings WHERE key='maintenance.operator_suppressed.ASSET_PREFETCH'", [], |r| r.get(0)).unwrap();
    let v: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(
        (v["suppressed"].clone(), v["job_id"].clone(), v["reason"].clone()),
        (json!(false), json!(""), json!("Operator explicitly retried maintenance"))
    );
    assert!(!recovery::maintenance_suppressed(&c, "ASSET_PREFETCH").unwrap());
}
