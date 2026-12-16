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
