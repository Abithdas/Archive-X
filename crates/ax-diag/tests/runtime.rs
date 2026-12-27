//! Replays `runtime_cases.json` (recorded from Python by `tools/parity/gen_runtime_vectors.py`): `_process_topology` over PowerShell
//! output of every shape, source files and Telegram modules; its 15 s cache; `collect_environment`; and the file
//! `write_runtime_snapshot` writes. Each answer is compared as the text `json.dumps` writes.

use ax_core::pyjson::dumps;
use ax_diag::py::Unsure;
use ax_diag::runtime::{
    environment, port_owner_rows, process_rows, process_topology, runtime_payload, sha256_file, telegram_import, write_runtime_snapshot, EnvironmentFacts, Raised, RuntimeState,
    TelegramModules, TopologyCache, TopologyFacts,
};
use serde_json::{json, Map, Value};

fn cases(kind: &str) -> Vec<Value> {
    let all: Value = serde_json::from_str(include_str!("runtime_cases.json")).unwrap();
    all["cases"].as_array().unwrap().iter().filter(|c| c["kind"] == kind).cloned().collect()
}

fn parse(v: &Value) -> Value {
    serde_json::from_str(v.as_str().unwrap()).unwrap()
}

fn s(v: &Value) -> String {
    v.as_str().unwrap().to_string()
}

fn output(v: &Value) -> Result<String, Raised> {
    match v {
        Value::String(text) => Ok(text.clone()),
        other => Err((s(&other["raise"][0]), s(&other["raise"][1]))),
    }
}

/// What `str(getattr(module, "__file__", ""))` gives for the case's module.
fn file_of(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::String(x) if x == "<missing>" => String::new(),
        other => s(other),
    }
}

fn modules(v: &Value) -> TelegramModules {
    match v.get("raise") {
        Some(r) => Err((s(&r[0]), s(&r[1]))),
        None => Ok((file_of(&v["service"]), file_of(&v["policy"]), v["factory"].as_bool().unwrap())),
    }
}

const FILES: [(&str, &str); 5] = [
    ("config", "config.py"),
    ("routes", "web/routes.py"),
    ("stream_server", "playback/stream_server.py"),
    ("telegram_service", "telegram/service.py"),
    ("telegram_client_policy", "telegram/client_policy.py"),
];

/// The case's source files written to a folder of this test's, hashed by [`sha256_file`]; the hash of Python's own `diagnostics.py`
/// is not recorded, so it is taken from the answer.
fn source_files(case: &Value, answer: &Value) -> Vec<(String, String, Option<String>)> {
    let dir = tempfile::tempdir().unwrap();
    let mut out = Vec::new();
    for (name, rel) in FILES {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        match &case["files"][name] {
            Value::String(x) if x == "<dir>" => std::fs::create_dir(&path).unwrap(),
            Value::String(body) => std::fs::write(&path, body).unwrap(),
            _ => {}
        }
        out.push((name.to_string(), format!("<PKG>/{rel}"), sha256_file(&path)));
    }
    let own = &answer["source_files"]["diagnostics"];
    out.push(("diagnostics".into(), s(&own["path"]), Some(s(&own["sha256"]))));
    out
}

fn rows(case: &Value) -> Result<(Value, Value), Unsure> {
    if case["os_name"] != "nt" {
        return Ok((json!([]), json!([])));
    }
    Ok((process_rows(&output(&case["procs"]))?, port_owner_rows(&output(&case["ports"]))?))
}

#[test]
fn the_topology_is_made_as_python_makes_it() {
    let all = cases("topology");
    for c in &all {
        let name = c["name"].as_str().unwrap();
        let Ok((processes, port_owners)) = rows(c) else {
            assert_eq!(c["unsure"], true, "{name}: unsure");
            continue;
        };
        assert_eq!(c["unsure"], false, "{name}: Python reads this differently, so the port must not answer");
        let answer = parse(&c["answer"]);
        let facts = TopologyFacts {
            app_dir: "<APP>".into(),
            package_dir: "<PKG>".into(),
            cwd: s(&c["facts"]["cwd"]),
            executable: s(&c["facts"]["executable"]),
            player_port: 8444,
            processes,
            port_owners,
            source_files: source_files(c, &answer),
            telegram_import: telegram_import(&modules(&c["modules"]), "<PKG>"),
        };
        assert_eq!(dumps(&process_topology(&facts), true), s(&c["answer"]), "{name}");
        let asked = if c["os_name"] == "nt" { json!(["procs", "ports"]) } else { json!([]) };
        assert_eq!(c["asked"], asked, "{name}");
    }
    assert_eq!(all.len(), 23);
}

#[test]
fn the_topology_is_kept_for_15_seconds() {
    let all = cases("cache");
    for c in &all {
        let mut cache = TopologyCache::default();
        let mut made = 0;
        let got: Vec<Value> = c["times"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                cache.get(t.as_f64().unwrap(), || {
                    made += 1;
                    json!(format!("making {made}"))
                })
            })
            .collect();
        assert_eq!(Value::Array(got), c["answers"], "{}", c["name"]);
    }
    assert_eq!(all.len(), 2);
}

#[test]
fn a_hash_is_none_for_what_cannot_be_read() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(sha256_file(&dir.path().join("missing")), None);
    assert_eq!(sha256_file(dir.path()), None);
    let big = dir.path().join("big");
    // past the 1 MiB chunk, so the hash is of every chunk
    std::fs::write(&big, vec![b'a'; 3 * 1024 * 1024 + 7]).unwrap();
    assert_eq!(sha256_file(&big).as_deref(), Some("7d8aedf62548b6943c912ca5192d7a2c13322cd689d7a47d4b3944b4bb2e30c6"));
}

fn env_facts(v: &Value) -> EnvironmentFacts {
    EnvironmentFacts {
        app_version: s(&v["app_version"]),
        pid: v["pid"].as_u64().unwrap() as u32,
        launch_id: v["launch_id"].as_str().map(String::from),
        runtime: s(&v["runtime"]),
        executable: s(&v["executable"]),
        platform: s(&v["platform"]),
        machine: s(&v["machine"]),
        processor: s(&v["processor"]),
        hostname: s(&v["hostname"]),
        os_name: s(&v["os_name"]),
        cwd: s(&v["cwd"]),
    }
}

#[test]
fn the_environment_is_told_as_python_tells_it() {
    let all = cases("environment");
    for c in &all {
        let got = environment(&env_facts(&parse(&c["facts"])), &parse(&c["topology"]), &parse(&c["browser"]));
        assert_eq!(dumps(&got, true), s(&c["answer"]), "{}", c["name"]);
    }
    assert_eq!(all.len(), 6);
}

/// What the host reads for the snapshot, as `write_runtime_snapshot` reads it from the services it was given.
fn state(v: &Value) -> RuntimeState {
    let or = |key: &str, empty: Value| if v[key].is_null() { empty } else { v[key].clone() };
    let watchdogs = if v["pipelines"].is_null() || v["watchdogs"] == "missing" { json!({}) } else { v["watchdogs"].clone() };
    RuntimeState {
        captured_at: s(&v["captured_at"]),
        user_data_dir: s(&v["user_data_dir"]),
        telegram_connected: v["telegram"].as_object().map(|t| t.get("connected").is_some_and(ax_diag::py::truthy)),
        active_jobs: or("active_jobs", json!([])),
        pipelines: or("pipelines", json!([])),
        watchdogs,
        governor: or("governor", json!({})),
        extra: v["extra"].as_object().cloned().unwrap_or_else(Map::new),
    }
}

#[test]
fn the_runtime_snapshot_is_written_as_python_writes_it() {
    let all = cases("snapshot");
    for c in &all {
        let name = c["name"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("state").join("deep");
        let fails = c["written"].is_null();
        if fails {
            std::fs::create_dir_all(folder.parent().unwrap()).unwrap();
            std::fs::write(&folder, "a file where the folder goes").unwrap();
        }
        let path = folder.join("runtime_snapshot.json");
        let payload = runtime_payload(&env_facts(&parse(&c["facts"])), &state(&parse(&c["state"])), &parse(&c["topology"]), &parse(&c["browser"]));
        let wrote = write_runtime_snapshot(&path, &payload);
        assert_eq!(wrote.is_err(), fails, "{name}");
        assert_eq!(c["noted"], if fails { json!(["diagnostics.write_runtime_snapshot"]) } else { json!([]) }, "{name}");
        if fails {
            continue;
        }
        let mut want = s(&c["written"]);
        if cfg!(windows) {
            want = want.replace('\n', "\r\n");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), want, "{name}");
        let left: Vec<String> = std::fs::read_dir(&folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        assert_eq!(json!(left), c["left"], "{name}: the temporary file is moved, not left");
    }
    assert_eq!(all.len(), 8);
}
