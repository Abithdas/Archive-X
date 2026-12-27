//! The Media Manager runner's thread and job loop (`media_manager/runner.py`: `MediaManagerRunner._thread_main`, `run_job`).
//!
//! The job loop starts the manager on its own thread and, every half second while it runs, keeps the job alive (a heartbeat and the
//! job's checkpoint) and reports what changed: the counts and the operation, which is the question waiting for an answer, else the
//! line being written, else the last operation. The thread body loads the manager, prints the dependency check and runs the chosen
//! workflow; a stop is printed, any other failure is kept as the job's error.

use ax_config::pyfmt::py_truthy;
use serde_json::{json, Map, Value};

use crate::media_manager::{mode_name, resolve_job_mode};
use crate::mover_scan::PyFault;
use crate::runner_host::summary_lines;

/// The class of the error a job's checkpoint raises when the operator stops it.
pub const JOB_CANCELLED: &str = "JobCancelled";
/// The classes of a stopped workflow (`asyncio.CancelledError`, `MediaManagerStopped`).
pub const STOPPED: [&str; 2] = ["CancelledError", "MediaManagerStopped"];

fn fault(class: &str, text: impl Into<String>) -> PyFault {
    PyFault { class: class.into(), text: text.into(), seconds: 0 }
}

/// What the runner's thread body asks of the app.
pub trait ThreadHost {
    /// `_load_module()`: the manager wired to the app; gives the preflight.
    fn load_module(&self) -> Result<Value, PyFault>;
    fn print(&self, line: &str);
    /// `db.log(text, level)`; false without a record book.
    fn db_log(&self, text: &str, level: &str) -> bool;
    /// `mod.STARTUP_IMPORT_ERRORS`
    fn startup_errors(&self) -> Vec<String>;
    /// `run_workflow(mode, ...)` on the thread's own event loop.
    fn run_mode(&self, mode: &str) -> Result<(), PyFault>;
    /// `self.error = ...`
    fn set_error(&self, error: &str);
    /// The `finally`: the manager's job hooks cleared, the job and mode cleared, the client disconnected (at most 10 s), the loop's
    /// tasks cancelled and the loop closed, the last partial line committed, the question and live line cleared.
    fn finish(&self);
}

/// `_thread_main(mode)`
pub fn thread_main<H: ThreadHost>(host: &H, mode: &str) {
    let run = (|| {
        let preflight = host.load_module()?;
        for line in summary_lines(&preflight) {
            host.print(&line);
        }
        if !py_truthy(&preflight["av"]["ok"]) {
            host.print("  NOTE: PyAV is unavailable; thumbnail generation will use the FFmpeg fallback.");
            if py_truthy(&preflight["ffmpeg"]["ok"]) {
                host.db_log("Telegram Media Manager: PyAV unavailable — using FFmpeg thumbnail fallback", "INFO");
            }
        }
        host.print("");
        let errors = host.startup_errors();
        if !errors.is_empty() {
            return Err(fault("RuntimeError", errors.join("; ")));
        }
        host.run_mode(mode)
    })();
    match run {
        Ok(()) => {}
        Err(e) if STOPPED.contains(&e.class.as_str()) => host.print("\nStopped."),
        Err(e) => {
            let error = format!("{}: {}", e.class, e.text);
            host.set_error(&error);
            host.print(&format!("\nERROR: {error}"));
        }
    }
    host.finish();
}

/// The runner's state the job loop reads.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunnerStatus {
    pub completed: Value,
    pub total: Value,
    pub prompt: String,
    pub live: String,
    pub operation: String,
}

/// What `run_job` asks of the runner and the job.
pub trait RunJobHost {
    /// `self.running`: the manager's thread is alive.
    fn running(&self) -> bool;
    /// The job's Telegram is connected, with a client.
    fn telegram_connected(&self) -> bool;
    /// The console and its answers cleared, stop and pause released, for a new run.
    fn reset(&self);
    /// The job's settings taken (`resume_after_restart`, the client, the record book, the job, the mode and its detail) and the thread
    /// started.
    fn start(&self, mode: &str, resume_after_restart: bool, detail: &Value);
    /// `ctx.report(**fields)`
    fn report(&self, fields: Value);
    fn sleep(&self, seconds: f64);
    fn heartbeat(&self);
    /// `await ctx.checkpoint()`: a stop raises [`JOB_CANCELLED`].
    fn checkpoint(&self) -> Result<(), PyFault>;
    fn alive(&self) -> bool;
    fn status(&self) -> RunnerStatus;
    fn cancel_requested(&self) -> bool;
    /// `self.stop()`
    fn stop(&self);
    /// `self.error`
    fn error(&self) -> Option<String>;
}

/// `json.loads(detail or "{}")`, `{}` when it does not read.
fn detail_of(job: &Value) -> Value {
    let text = match job.get("detail") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => "{}".into(),
    };
    serde_json::from_str(&text).unwrap_or_else(|_| json!({}))
}

fn report(host: &impl RunJobHost, fields: &[(&str, Value)]) {
    let map: Map<String, Value> = fields.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    host.report(Value::Object(map));
}

/// `run_job(ctx)`: one Media Manager job, from start to `Completed`. A stop asked while it runs stops the manager and waits for it
/// (at most 30 s) before the cancel goes back; the manager's own error fails the job.
pub fn run_job<H: RunJobHost>(host: &H, job: &Value) -> Result<(), PyFault> {
    if host.running() {
        return Err(fault("RuntimeError", "Telegram Media Manager is already running"));
    }
    let detail = detail_of(job);
    let job_type = [&job["job_type"], &job["type"]].into_iter().find(|v| py_truthy(v)).map(crate::router_delivery::py_str).unwrap_or_default();
    // a detail that is not an object has no mode (`Value::get` gives `None`), as Python's `isinstance` check gives `{}`
    let mode = resolve_job_mode(&job_type, &detail).map_err(|e| fault("RuntimeError", e))?;
    if !host.telegram_connected() {
        return Err(fault("RuntimeError", "Telegram is not connected"));
    }
    host.reset();
    let resume = detail.as_object().map(|d| d.get("resume_after_restart").is_some_and(py_truthy)).unwrap_or(false);
    let name = mode_name(&mode);
    report(host, &[("progress", json!(0)), ("operation", json!(format!("Starting {name}"))), ("force", json!(true))]);
    host.start(&mode, resume, &detail);
    let mut last: Option<(Value, Value, String)> = None;
    let watched = (|| {
        while host.alive() {
            host.sleep(0.5);
            host.heartbeat();
            host.checkpoint()?;
            let s = host.status();
            let op = if !s.prompt.is_empty() {
                format!("Waiting for your answer: {}", s.prompt)
            } else if !s.live.is_empty() {
                s.live.clone()
            } else {
                s.operation.clone()
            };
            let snap = (s.completed, s.total, op.chars().take(200).collect::<String>());
            if last.as_ref() != Some(&snap) {
                let operation = if snap.2.is_empty() { name.to_string() } else { snap.2.clone() };
                let progress = if py_truthy(&snap.1) { Value::Null } else { json!(0) };
                report(host, &[("completed", snap.0.clone()), ("total", snap.1.clone()), ("operation", json!(operation)), ("progress", progress)]);
                last = Some(snap);
            }
        }
        if host.cancel_requested() {
            host.stop();
            return Err(fault(JOB_CANCELLED, ""));
        }
        Ok(())
    })();
    if let Err(e) = watched {
        if e.class == JOB_CANCELLED {
            host.stop();
            for _ in 0..60 {
                if !host.alive() {
                    break;
                }
                host.sleep(0.5);
            }
        }
        return Err(e);
    }
    if let Some(error) = host.error().filter(|e| !e.is_empty()) {
        return Err(fault("RuntimeError", error));
    }
    report(host, &[("progress", json!(100)), ("operation", json!("Completed")), ("force", json!(true))]);
    Ok(())
}
