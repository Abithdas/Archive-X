//! The runtime facts of the diagnostics, `_process_topology`, `_sha256`, `collect_environment` and `write_runtime_snapshot` of
//! `core/diagnostics.py`: the processes and the player port's owners (read on Windows from PowerShell's JSON), the source files and
//! their hashes, the environment of this run, and the runtime snapshot kept on disk so it survives a crash.
//!
//! What is read from the system (the commands' output, the executable, the host name) is the host's, passed in as facts; the shape,
//! the parsing, the cut to 500 characters, the 15 s cache and the redaction are Python's. One difference: Python's cache starts at a
//! monotonic time of 0, so in the first 15 s after the machine starts it answers an empty topology; here the first ask always makes one.
//!
//! Recorded from Python by `tools/parity/gen_runtime_vectors.py` and replayed by `tests/runtime.rs`.

use crate::diagnostics::{loads, safe};
use crate::py::{dumps_indent, head, py_str, Unsure};
use ax_core::scene_parser::py_strip;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;

/// An exception: its type and message.
pub type Raised = (String, String);

/// How long a topology is kept before it is made again.
pub const TOPOLOGY_SECONDS: f64 = 15.0;

/// `_sha256(path)`: the file's SHA-256 in lower-case hex, or none when it cannot be read.
pub fn sha256_file(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Some(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// The objects in PowerShell's `ConvertTo-Json -Compress` output: one object is a list of one, no output is none. A value that is
/// not a list of objects raises as Python's loop does; text that is not JSON is left to Python, whose message this port does not copy.
fn objects(stdout: &str) -> Result<Result<Vec<Map<String, Value>>, String>, Unsure> {
    let raw = py_strip(stdout);
    let value = if raw.is_empty() {
        json!([])
    } else {
        match loads(raw)? {
            Some(v) => v,
            None => return Err(Unsure),
        }
    };
    let items = match value {
        Value::Object(m) => vec![Value::Object(m)],
        Value::Array(a) => a,
        Value::String(s) if s.is_empty() => Vec::new(),
        Value::String(_) => return Ok(Err("AttributeError: 'str' object has no attribute 'items'".into())),
        other => return Ok(Err(format!("TypeError: '{}' object is not iterable", type_name(&other)))),
    };
    let mut out = Vec::new();
    for item in items {
        match item {
            Value::Object(m) => out.push(m),
            other => return Ok(Err(format!("AttributeError: '{}' object has no attribute 'items'", type_name(&other)))),
        }
    }
    Ok(Ok(out))
}

/// The rows of a command's output, or the one row naming what went wrong.
fn rows(stdout: &Result<String, Raised>, row: impl Fn(Map<String, Value>) -> Value) -> Result<Value, Unsure> {
    let found = match stdout {
        Err((kind, message)) => Err(format!("{kind}: {message}")),
        Ok(out) => objects(out)?,
    };
    Ok(match found {
        Ok(items) => Value::Array(items.into_iter().map(row).collect()),
        Err(text) => json!([{"error": text}]),
    })
}

/// The `python.exe` processes from `Get-CimInstance Win32_Process ... | ConvertTo-Json -Compress`: each field that is not null, as text
/// of at most 500 characters.
pub fn process_rows(stdout: &Result<String, Raised>) -> Result<Value, Unsure> {
    rows(stdout, |m| Value::Object(m.into_iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k, json!(head(&py_str(&v), 500)))).collect()))
}

/// The owners of the player port from `Get-NetTCPConnection ... | ConvertTo-Json -Compress`, as they are.
pub fn port_owner_rows(stdout: &Result<String, Raised>) -> Result<Value, Unsure> {
    rows(stdout, Value::Object)
}

/// What the running process loaded of Telegram: the files of `telegram_archive.telegram.service` and `.client_policy` as `str()` gives
/// them (`""` when a module has no `__file__`), and whether the service has `make_telegram_client`; or what the import raised.
pub type TelegramModules = Result<(String, String, bool), Raised>;

/// The `telegram_import` part of the topology: the loaded files, and whether each is inside the package directory that runs.
pub fn telegram_import(found: &TelegramModules, package_dir: &str) -> Value {
    match found {
        Ok((service, policy, factory)) => json!({
            "service_module": service, "client_policy_module": policy, "make_telegram_client_available": factory,
            "service_package_matches_runtime": service.starts_with(package_dir),
            "client_policy_package_matches_runtime": policy.starts_with(package_dir),
        }),
        Err((kind, message)) => json!({"error": format!("{kind}: {message}")}),
    }
}

/// What `_process_topology` reports.
#[derive(Debug, Clone)]
pub struct TopologyFacts {
    pub app_dir: String,
    pub package_dir: String,
    pub cwd: String,
    /// The running program (`sys.executable` in Python).
    pub executable: String,
    pub player_port: i64,
    /// The processes and the port's owners as [`process_rows`] and [`port_owner_rows`] made them; empty off Windows.
    pub processes: Value,
    pub port_owners: Value,
    /// The source files by name: their path and [`sha256_file`].
    pub source_files: Vec<(String, String, Option<String>)>,
    /// What [`telegram_import`] made.
    pub telegram_import: Value,
}

/// `_process_topology()`: the processes, the port, the source files and the loaded modules.
pub fn process_topology(f: &TopologyFacts) -> Value {
    let files: Map<String, Value> = f.source_files.iter().map(|(name, path, sha)| (name.clone(), json!({"path": path, "sha256": sha}))).collect();
    json!({
        "app_dir": f.app_dir, "package_dir": f.package_dir, "cwd": f.cwd, "python_executable": f.executable,
        "python_processes": f.processes, "player_port": f.player_port, "player_port_owners": f.port_owners,
        "source_files": files, "telegram_import": f.telegram_import,
    })
}

/// The topology kept for [`TOPOLOGY_SECONDS`] of the monotonic clock.
#[derive(Debug, Clone, Default)]
pub struct TopologyCache {
    made: Option<(f64, Value)>,
}

impl TopologyCache {
    /// The kept topology while it is under 15 s old, else a new one from `make`.
    pub fn get(&mut self, now: f64, make: impl FnOnce() -> Value) -> Value {
        if let Some((at, value)) = &self.made {
            if now - at < TOPOLOGY_SECONDS {
                return value.clone();
            }
        }
        let value = make();
        self.made = Some((now, value.clone()));
        value
    }
}

/// The facts of this run that `collect_environment` and the runtime snapshot report.
#[derive(Debug, Clone)]
pub struct EnvironmentFacts {
    pub app_version: String,
    pub pid: u32,
    /// `os.getenv("ARCHIVE_X_LAUNCH_ID")`; `-` when it is unset or empty.
    pub launch_id: Option<String>,
    /// The runtime's version line (`sys.version` in Python) and its program.
    pub runtime: String,
    pub executable: String,
    pub platform: String,
    pub machine: String,
    pub processor: String,
    pub hostname: String,
    /// `os.name`: `nt` on Windows, `posix` elsewhere.
    pub os_name: String,
    pub cwd: String,
}

fn launch(id: &Option<String>) -> String {
    id.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| "-".into())
}

/// `collect_environment()`: the facts of this run, the topology and the browser telemetry, redacted.
pub fn environment(f: &EnvironmentFacts, topology: &Value, browser: &Value) -> Value {
    safe(&json!({
        "app_version": f.app_version, "pid": f.pid, "launch_id": launch(&f.launch_id), "python": f.runtime,
        "python_executable": f.executable, "platform": f.platform, "machine": f.machine, "processor": f.processor,
        "hostname": f.hostname, "os_name": f.os_name, "cwd": f.cwd, "runtime_topology": topology, "browser_diagnostics": browser,
    }))
}

/// What the runtime snapshot holds besides the facts of the run, as the host read it.
#[derive(Debug, Clone, Default)]
pub struct RuntimeState {
    /// `config.now_iso()`.
    pub captured_at: String,
    pub user_data_dir: String,
    /// Whether Telegram is connected; none without a Telegram service.
    pub telegram_connected: Option<bool>,
    /// `db.active_jobs()`, `jobs.pipeline_snapshot()`, `jobs.watchdogs.snapshot()` and `governor.snapshot()` (`[]`, `[]`, `{}` and
    /// `{}` without them).
    pub active_jobs: Value,
    pub pipelines: Value,
    pub watchdogs: Value,
    pub governor: Value,
    /// What the caller adds.
    pub extra: Map<String, Value>,
}

/// The payload of `write_runtime_snapshot`, redacted (Python redacts `extra` twice; once covers it), with the topology and the browser telemetry under `extra`.
pub fn runtime_payload(f: &EnvironmentFacts, s: &RuntimeState, topology: &Value, browser: &Value) -> Value {
    let mut extra = s.extra.clone();
    extra.insert("runtime_topology".into(), topology.clone());
    extra.insert("browser_diagnostics".into(), browser.clone());
    safe(&json!({
        "schema": 1, "captured_at": s.captured_at, "pid": f.pid, "launch_id": launch(&f.launch_id), "app_version": f.app_version,
        "host": f.hostname, "platform": f.platform, "python": f.runtime, "user_data_dir": s.user_data_dir,
        "telegram_connected": s.telegram_connected, "active_jobs": s.active_jobs, "pipelines": s.pipelines, "watchdogs": s.watchdogs,
        "governor": s.governor, "extra": extra,
    }))
}

/// `write_runtime_snapshot`: the payload written, its folder made first, as `json.dumps(indent=2, ensure_ascii=False)` to `runtime_snapshot.tmp` beside
/// `path`, then moved over `path`, so a reader never sees half of it. Python writes it in text mode, so its lines end in `\r\n` on
/// Windows; the JSON's strings hold no raw line breaks, so every `\n` is one. Python notes a failure as an ignored error
/// (`diagnostics.write_runtime_snapshot`) and goes on.
pub fn write_runtime_snapshot(path: &Path, payload: &Value) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let text = dumps_indent(payload, 2, false);
    std::fs::write(&tmp, if cfg!(windows) { text.replace('\n', "\r\n") } else { text })?;
    std::fs::rename(&tmp, path)
}
