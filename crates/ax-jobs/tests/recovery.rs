//! Start-up recovery must change the database and log like Python's `JobManager.start()`. Recorded by
//! `tools/parity/gen_recovery_vectors.py`: a starting database, then the rows afterwards, the log lines and the Content Automation reset.

use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use ax_db::jobs;
use ax_db::leases::Now;
use ax_db::rusqlite::{params_from_iter, types::ValueRef, Connection};
use ax_jobs::recovery::{self, TempRoots};
use serde_json::{json, Map, Value};

const TABLES: [&str; 6] = ["jobs", "job_executions", "resource_leases", "execution_lane_slots", "job_checkpoints", "job_journal"];

fn rows(c: &Connection, sql: &str) -> Vec<Value> {
    let mut st = c.prepare(sql).unwrap();
    let cols: Vec<String> = st.column_names().map(|s| s.to_string()).collect();
    st.query_map([], |r| {
        let mut m = Map::new();
        for (i, name) in cols.iter().enumerate() {
            if name == "event_id" {
                continue; // random
            }
            m.insert(
                name.clone(),
                match r.get_ref(i)? {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(v) => json!(v),
                    ValueRef::Real(v) => json!(v),
                    ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                    ValueRef::Blob(_) => Value::Null,
                },
            );
        }
        Ok(Value::Object(m))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

fn state(c: &Connection) -> Value {
    let mut s = Map::new();
    for t in TABLES {
        s.insert(t.into(), json!(rows(c, &format!("SELECT * FROM {t} ORDER BY rowid"))));
    }
    s.insert("settings".into(), json!(rows(c, "SELECT key,value FROM settings WHERE key LIKE 'recovery.%' OR key LIKE 'maintenance.%' ORDER BY key")));
    Value::Object(s)
}

fn bind(v: &Value) -> ax_db::rusqlite::types::Value {
    use ax_db::rusqlite::types::Value as S;
    match v {
        Value::Null => S::Null,
        Value::Bool(b) => S::Integer(i64::from(*b)),
        Value::Number(n) => n.as_i64().map(S::Integer).unwrap_or_else(|| S::Real(n.as_f64().unwrap())),
        Value::String(s) => S::Text(s.clone()),
        other => S::Text(other.to_string()),
    }
}

fn load(c: &Connection, start: &Value) {
    c.execute("DELETE FROM settings WHERE key LIKE 'recovery.%' OR key LIKE 'maintenance.%'", []).unwrap();
    for (table, list) in start.as_object().unwrap() {
        for row in list.as_array().unwrap() {
            let row = row.as_object().unwrap();
            let cols: Vec<&String> = row.keys().collect();
            let marks = vec!["?"; cols.len()].join(",");
            let names = cols.iter().map(|c| format!("\"{c}\"")).collect::<Vec<_>>().join(",");
            c.execute(&format!("INSERT INTO {table} ({names}) VALUES ({marks})"), params_from_iter(row.values().map(bind))).unwrap();
        }
    }
}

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
