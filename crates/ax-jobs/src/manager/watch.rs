//! The job watchdog's loops over the manager (`WatchdogManager.start` in `core/watchdogs.py`):
//!
//! * the evaluation loop (`_run` around `_tick`), every `WATCHDOG_SUPERVISOR_INTERVAL_SECONDS` (at least a quarter second, half a
//!   second after a pass that failed): [`Supervisor::run_once`];
//! * the loop heartbeat (`_loop_heartbeat_loop`), every half-second at most: [`Supervisor::beat_loop`] and the stall guard's beat;
//! * the independent monitor (`_independent_monitor_loop`), a thread of its own every `WATCHDOG_MONITOR_SECONDS`, which keeps
//!   enforcing the grace when the runtime is busy: [`Supervisor::monitor_once`], its stops run on the runtime, and a restart of the
//!   evaluation loop that stopped servicing checks;
//! * the stall guard (`EventLoopGuard`), checked from the monitor's thread: the runtime is stalled once the loop heartbeat is
//!   `stall_after` seconds old (it writes no stack dump: a frozen Rust runtime has no Python frame to show).
//!
//! The engines still run on the backend and beat their clocks there. The backend writes each beat, failure and registration into a
//! feed ([`EngineLink::watch`]), which the evaluation loop reads before each pass and replays into its own registry; the feed also
//! carries what else lives there (the pipelines, the isolated workers, the supervised children, Telegram). A beat is replayed at the
//! moment it is read, up to a pass late (a second, against timeouts of thirty seconds and more).
//!
//! A run's clock is the manager's: it registers it fresh as the engine starts and lets it go as the run ends, as
//! `_run_locked_impl` does.

use super::{monotonic, warn, JobManager, State};
use crate::controls::{self, ControlError, ControlState, Effect};
use crate::python_engine::EngineLink;
use crate::recovery::LogLine;
use crate::watchdog_supervisor::{Manager, Settings, Supervisor, Telegram};
use ax_db::leases::Now;
use ax_db::rusqlite::Connection;
use ax_db::{job_reads, jobs};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

type Row = Map<String, Value>;

/// The Unix time, as `time.time()`.
pub(super) fn wall() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// `EventLoopGuard`: whether the runtime stopped servicing its loop heartbeat.
#[derive(Debug, Clone, PartialEq)]
pub struct LoopGuard {
    pub stall_after: f64,
    last_tick: f64,
    stalled: bool,
    stall_count: i64,
    last_stall_end: Option<f64>,
}

impl LoopGuard {
    /// `EventLoopGuard(check_interval=2.0, stall_after=8.0)`.
    pub fn new(mono: f64) -> Self {
        Self::with_stall_after(mono, 8.0)
    }

    /// A guard that calls the loop stalled after `stall_after` seconds without a beat.
    pub fn with_stall_after(mono: f64, stall_after: f64) -> Self {
        LoopGuard { stall_after, last_tick: mono, stalled: false, stall_count: 0, last_stall_end: None }
    }

    /// `beat`: the loop ran; a stall, if there was one, ended now.
    pub fn beat(&mut self, mono: f64) {
        self.last_tick = mono;
        if self.stalled {
            self.last_stall_end = Some(mono);
        }
        self.stalled = false;
    }

    /// One look of the guard's thread.
    pub fn check(&mut self, mono: f64) {
        if mono - self.last_tick >= self.stall_after {
            if !self.stalled {
                self.stall_count += 1;
            }
            self.stalled = true;
        }
    }

    /// `stalled_since`: the loop was frozen at some moment since `t`, or is now.
    pub fn stalled_since(&self, t: f64) -> bool {
        self.stalled || self.last_stall_end.is_some_and(|end| end >= t)
    }

    /// `snapshot`.
    pub fn snapshot(&self, mono: f64) -> Value {
        let age = (mono - self.last_tick).max(0.0);
        json!({
            "state": if self.stalled { "STALLED" } else { "HEALTHY" },
            "last_tick_age": (age * 100.0).round() / 100.0,
            "stall_count": self.stall_count,
            "stall_after": self.stall_after,
        })
    }
}

/// What the backend told of its live state in its last answer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Seen {
    pub pipelines: Vec<Value>,
    pub processes: BTreeMap<String, bool>,
    pub children: BTreeMap<String, Value>,
    pub telegram: Option<Telegram>,
}

/// The watchdog's state, beside the manager's.
pub(super) struct Watch {
    pub sup: Supervisor,
    pub guard: LoopGuard,
    /// The last feed event replayed.
    pub after: u64,
    pub seen: Seen,
    /// The last reason the feed could not be read, said once until it can.
    pub feed_error: String,
}

impl Watch {
    pub fn new(settings: Settings) -> Self {
        let (mono, now) = (monotonic(), wall());
        Watch { sup: Supervisor::new(settings, mono, now), guard: LoopGuard::new(mono), after: 0, seen: Seen::default(), feed_error: String::new() }
    }
}

/// Replay the feed's events into the registry, keep its live state, and say what the manager should log about it.
pub fn replay(sup: &mut Supervisor, seen: &mut Seen, after: &mut u64, feed: &Value, now: f64) -> Option<LogLine> {
    let events = feed.get("events").and_then(Value::as_array).cloned().unwrap_or_default();
    for e in &events {
        let seq = e.get("seq").and_then(Value::as_u64).unwrap_or(0);
        if seq <= *after {
            continue; // already replayed
        }
        *after = seq;
        let name = e.get("name").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let flag = |k: &str| e.get(k).and_then(Value::as_bool).unwrap_or(false);
        let text = |k: &str, or: &str| e.get(k).and_then(Value::as_str).unwrap_or(or).to_string();
        let metadata = e.get("metadata").and_then(Value::as_object);
        match e.get("op").and_then(Value::as_str) {
            Some("heartbeat") => sup.registry.heartbeat(name, flag("progress"), flag("activity"), &text("reason", "heartbeat"), metadata, now),
            Some("fail") => sup.registry.fail(name, &text("reason", ""), metadata, now),
            Some("register_job") => sup.registry.register_job(name, &json!(text("job_type", "DEFAULT")), flag("replace"), now),
            Some("unregister_job") => sup.unregister_job(name),
            _ => {}
        }
    }
    if let Some(last) = feed.get("last").and_then(Value::as_u64) {
        // the backend restarted and counts from the start again
        if last < *after {
            *after = last;
        }
    }
    if let Some(p) = feed.get("pipelines").and_then(Value::as_array) {
        seen.pipelines = p.clone();
    }
    if let Some(p) = feed.get("processes").and_then(Value::as_object) {
        seen.processes = p.iter().map(|(k, v)| (k.clone(), v.as_bool().unwrap_or(false))).collect();
    }
    if let Some(c) = feed.get("children").and_then(Value::as_object) {
        seen.children = c.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    }
    if let Some(t) = feed.get("telegram") {
        seen.telegram = t.as_object().map(|t| Telegram {
            connected: t.get("connected").and_then(Value::as_bool).unwrap_or(false),
            client_connected: t.get("client_connected").and_then(Value::as_bool).unwrap_or(false),
            status_text: t.get("status_text").cloned().unwrap_or(Value::Null),
        });
    }
    feed.get("missed")
        .and_then(Value::as_bool)
        .filter(|m| *m)
        .map(|_| warn("The watchdog missed some of the engines' heartbeats (the backend let them go before they were read)".into(), "watchdog.feed_missed", None))
}

/// `"<type>: <message>"`, as the supervisor logs a stop that raised.
fn raised(e: ControlError) -> String {
    match e {
        ControlError::Refused(m) => format!("ValueError: {m}"),
        other => format!("RuntimeError: {other}"),
    }
}

/// The manager as the supervisor sees it, for one pass: its rows, its runs and the backend's live state. What the supervisor asks
/// of it (logs, controls and their effects) is gathered and done after the pass.
struct Watched<'a> {
    conn: &'a Connection,
    st: &'a mut ControlState,
    runs: &'a BTreeMap<String, Option<String>>,
    seen: &'a Seen,
    guard: &'a LoopGuard,
    runner: Option<Value>,
    logs: Vec<LogLine>,
    /// Each job a control changed (to push to the host) and the effects to do.
    changed: Vec<(String, Vec<Effect>)>,
}

impl Manager for Watched<'_> {
    fn active_jobs(&mut self) -> Vec<Row> {
        job_reads::active_jobs(self.conn, None).unwrap_or_default()
    }
    fn get_job(&mut self, job_id: &str) -> Option<Row> {
        job_reads::get_job(self.conn, job_id).ok().flatten()
    }
    fn latest_activity_id(&mut self, job_id: &str) -> Option<Value> {
        job_reads::latest_job_activity_id(self.conn, job_id).ok().map(Value::from)
    }
    fn pipelines(&self) -> Vec<Value> {
        self.seen.pipelines.clone()
    }
    fn task_alive(&self, job_id: &str) -> bool {
        self.runs.contains_key(job_id)
    }
    fn process_alive(&self, job_id: &str) -> Option<bool> {
        self.seen.processes.get(job_id).copied()
    }
    fn execution(&self, job_id: &str) -> Option<Value> {
        self.runs.get(job_id).cloned().flatten().map(|e| json!({"execution_id": e}))
    }
    fn supervised_child(&self, job_id: &str) -> Option<Value> {
        self.seen.children.get(job_id).cloned()
    }
    fn runner(&self) -> Option<Value> {
        self.runner.clone()
    }
    fn telegram(&self) -> Option<Telegram> {
        self.seen.telegram.clone()
    }
    fn now_us(&self) -> i128 {
        let now = Now::current();
        i128::from(now.secs) * 1_000_000 + i128::from(now.micros)
    }
    fn loop_stalled_since(&self, t: f64) -> bool {
        self.guard.stalled_since(t)
    }
    fn stop_unrecovered(&mut self, job_id: &str, reason: &str) -> Result<bool, String> {
        let live = self.runs.contains_key(job_id);
        let (stopped, effects) = controls::watchdog_stop_unrecovered(self.conn, self.st, job_id, reason, live, monotonic()).map_err(raised)?;
        self.changed.push((job_id.into(), effects));
        Ok(stopped)
    }
    fn cancel(&mut self, job_id: &str) -> Result<(), String> {
        let live = self.runs.contains_key(job_id);
        let (_, effects) = controls::cancel(self.conn, self.st, job_id, live, monotonic()).map_err(raised)?;
        self.changed.push((job_id.into(), effects));
        Ok(())
    }
    fn update_job(&mut self, job_id: &str, fields: Row) {
        let _ = jobs::update_job(self.conn, job_id, &fields);
    }
    fn log(&mut self, line: LogLine) {
        self.logs.push(line);
    }
}

/// What a pass asked for, done once the locks are let go.
struct Asked {
    logs: Vec<LogLine>,
    changed: Vec<(String, Vec<Effect>)>,
}

impl<L: EngineLink + Send + Sync + 'static> JobManager<L> {
    fn watch_lock(&self) -> std::sync::MutexGuard<'_, Watch> {
        self.inner.watch.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One look of the supervisor with the manager: `f` gets the supervisor and the manager's view for this pass.
    fn with_watched<T>(&self, f: impl FnOnce(&mut Supervisor, &LoopGuard, &mut dyn Manager) -> T) -> (T, Asked) {
        let runner = self.inner.sink.transfer_runner_snapshot();
        let mut s = self.lock();
        let mut w = self.watch_lock();
        let State { conn, st, runs, .. } = &mut *s;
        let Watch { sup, guard, seen, .. } = &mut *w;
        let mut m = Watched { conn, st, runs, seen, guard, runner, logs: Vec::new(), changed: Vec::new() };
        let out = f(sup, guard, &mut m);
        let asked = Asked { logs: std::mem::take(&mut m.logs), changed: std::mem::take(&mut m.changed) };
        (out, asked)
    }

    async fn do_asked(&self, asked: Asked) {
        for line in asked.logs {
            self.log(line);
        }
        for (job_id, effects) in asked.changed {
            self.push(Some(&job_id)).await;
            self.apply(effects).await;
        }
    }

    /// One turn of the evaluation loop: read the feed, replay it, and run a pass. Returns whether the pass failed.
    pub(super) async fn watch_once(&self) -> bool {
        let after = self.watch_lock().after;
        let feed = self.inner.link.watch(after).await;
        let mono = monotonic();
        let mut said = None;
        {
            let mut w = self.watch_lock();
            let Watch { sup, seen, after, feed_error, .. } = &mut *w;
            match &feed {
                Ok(feed) => {
                    feed_error.clear();
                    said = replay(sup, seen, after, feed, mono);
                }
                Err(e) if *e != *feed_error => {
                    *feed_error = e.clone();
                    said = Some(warn(format!("The watchdog could not read the engines' heartbeats: {e}"), "watchdog.feed_unread", None));
                }
                Err(_) => {}
            }
        }
        if let Some(line) = said {
            self.log(line);
        }
        let (failed, asked) = self.with_watched(|sup, _, m| {
            sup.run_once(m, mono, wall());
            !sup.last_supervisor_error.is_empty()
        });
        self.do_asked(asked).await;
        failed
    }

    /// `_run`.
    pub(super) async fn watchdog_loop(self) {
        loop {
            let failed = self.watch_once().await;
            let every = self.inner.cfg.watchdog.supervisor_interval;
            let pause = if failed { every.max(0.5) } else { every.max(0.25) };
            tokio::time::sleep(Duration::from_secs_f64(pause)).await;
        }
    }

    /// `_loop_heartbeat_loop`.
    pub(super) async fn loop_heartbeat(self) {
        let every = self.inner.cfg.monitor_every.as_secs_f64().clamp(0.1, 0.5);
        loop {
            {
                let mut w = self.watch_lock();
                let (mono, now) = (monotonic(), wall());
                w.sup.beat_loop(mono, now);
                w.guard.beat(mono);
            }
            tokio::time::sleep(Duration::from_secs_f64(every)).await;
        }
    }

    /// One look of the independent monitor (on its own thread): the guard, the grace, and what to run on the runtime.
    pub(super) fn monitor_once(&self, handle: &tokio::runtime::Handle) {
        let mono = monotonic();
        self.watch_lock().guard.check(mono);
        let (pass, asked) = self.with_watched(|sup, _, m| sup.monitor_once(m, mono));
        let me = self.clone();
        handle.spawn(async move {
            me.do_asked(asked).await;
            for (job_id, reason) in pass.stops {
                // `_independent_stop_job_on_loop`
                let ((), asked) = me.with_watched(|sup, _, m| sup.independent_stop(m, &job_id, &reason));
                me.do_asked(asked).await;
            }
            if pass.recover_task {
                me.restart_watchdog_loop();
            }
        });
    }

    /// `_recover_watchdog_task`: the old evaluation loop is ended and a new one started.
    fn restart_watchdog_loop(&self) {
        if let Some(old) = self.inner.watch_task.lock().unwrap_or_else(|e| e.into_inner()).take() {
            old.abort();
        }
        let ((), asked) = self.with_watched(|sup, _, m| sup.recover_task(m, monotonic(), wall()));
        for line in asked.logs {
            self.log(line);
        }
        if !self.inner.stopping_flag.load(Ordering::SeqCst) {
            let task = tokio::spawn(self.clone().watchdog_loop());
            *self.inner.watch_task.lock().unwrap_or_else(|e| e.into_inner()) = Some(task);
        }
    }

    /// Start the watchdog: the evaluation loop, the loop heartbeat, and the independent monitor's thread.
    pub(super) fn start_watchdog(&self) {
        let (mono, now) = (monotonic(), wall());
        {
            let mut w = self.watch_lock();
            let settings = w.sup.settings;
            // `start`: the clocks and errors begin again
            w.sup = Supervisor::new(settings, mono, now);
            w.guard = LoopGuard::with_stall_after(mono, self.inner.cfg.stall_after);
        }
        let task = tokio::spawn(self.clone().watchdog_loop());
        *self.inner.watch_task.lock().unwrap_or_else(|e| e.into_inner()) = Some(task);
        let beat = tokio::spawn(self.clone().loop_heartbeat());
        self.inner.loops.lock().unwrap_or_else(|e| e.into_inner()).push(beat);
        let me = self.clone();
        let handle = tokio::runtime::Handle::current();
        let every = self.inner.cfg.monitor_every.max(Duration::from_millis(200));
        let thread = std::thread::Builder::new().name("archive-x-independent-watchdog-monitor".into()).spawn(move || {
            while !me.inner.stopping_flag.load(Ordering::SeqCst) {
                std::thread::park_timeout(every);
                if me.inner.stopping_flag.load(Ordering::SeqCst) {
                    break;
                }
                me.monitor_once(&handle);
            }
        });
        if let Ok(t) = thread {
            *self.inner.monitor_thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
        }
    }

    /// `WatchdogManager.stop`: the monitor's thread is told to end, and the evaluation loop is ended.
    pub(super) fn stop_watchdog(&self) {
        self.watch_lock().sup.stopping = true;
        if let Some(t) = self.inner.monitor_thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            t.thread().unpark();
        }
        if let Some(task) = self.inner.watch_task.lock().unwrap_or_else(|e| e.into_inner()).take() {
            task.abort();
        }
    }

    /// The run's clock starts fresh (`register_job(..., replace=True)`).
    pub(super) fn watch_run(&self, job_id: &str, job: &Row) {
        let job_type = job.get("job_type").filter(|v| crate::manager_policy::truthy(v)).cloned().unwrap_or(json!("DEFAULT"));
        self.watch_lock().sup.registry.register_job(job_id, &job_type, true, monotonic());
    }

    /// The run's clock is let go (`unregister_job`).
    pub(super) fn unwatch_run(&self, job_id: &str) {
        self.watch_lock().sup.unregister_job(job_id);
    }

    /// `WatchdogManager.snapshot`: the health of every watched item, the counts and the monitor's clocks.
    pub fn watchdog_snapshot(&self) -> Value {
        let mono = monotonic();
        let (out, _) = self.with_watched(|sup, guard, m| sup.snapshot(m, mono, wall(), guard.snapshot(mono)));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ax_db::jobs::NewJob;

    #[test]
    fn the_guard_sees_a_stall_and_its_end() {
        let mut g = LoopGuard::new(100.0);
        g.check(107.9);
        assert!(!g.stalled_since(0.0), "not yet {}s", g.stall_after);
        g.check(108.0);
        assert!(g.stalled_since(1000.0), "at {}s", g.stall_after);
        g.check(109.0);
        assert!(g.stalled_since(1000.0), "stalled now");
        assert_eq!(g.snapshot(109.0), json!({"state": "STALLED", "last_tick_age": 9.0, "stall_count": 1, "stall_after": 8.0}));
        g.beat(110.0);
        assert!(g.stalled_since(110.0) && !g.stalled_since(110.5), "ended at 110");
        g.beat(111.0);
        assert!(g.stalled_since(110.0) && !g.stalled_since(110.5), "a beat without a stall keeps the last end");
        assert_eq!(g.snapshot(111.25)["state"], "HEALTHY");
        assert_eq!(g.snapshot(111.25)["last_tick_age"], 0.25);
        g.check(120.0);
        assert_eq!(g.snapshot(120.0)["stall_count"], 2);
    }

    fn feed(events: Value, extra: Value) -> Value {
        let mut f = json!({"events": events, "last": 3});
        f.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
        f
    }

    #[test]
    fn the_feed_is_replayed_once_and_its_state_kept() {
        let mut sup = Supervisor::new(Settings::default(), 0.0, 0.0);
        let (mut seen, mut after) = (Seen::default(), 0u64);
        let events = json!([
            {"seq": 1, "op": "register_job", "name": "j", "job_type": "METADATA_SYNC", "replace": false},
            {"seq": 2, "op": "heartbeat", "name": "", "progress": true},
            {"seq": 3, "op": "heartbeat", "name": "j", "progress": false, "activity": true, "reason": "r", "metadata": {"k": 1}},
        ]);
        let extra = json!({"pipelines": [{"job_id": "j"}], "processes": {"j": true, "k": "x"}, "children": {"c": {"parent_job_id": "j"}},
                           "telegram": {"connected": true, "client_connected": false, "status_text": "Connecting"}});
        assert!(replay(&mut sup, &mut seen, &mut after, &feed(events.clone(), extra), 5.0).is_none());
        let e = sup.registry.get("j").unwrap();
        assert_eq!((e.kind.as_str(), e.heartbeat_count, e.last_reason.as_str(), &e.metadata["k"]), ("job", 1, "r", &json!(1)));
        assert_eq!((e.progress_count, e.last_activity), (0, 5.0), "activity, not progress");
        assert_eq!(sup.registry.entries().len(), 1, "an event without a name is skipped");
        assert_eq!(after, 3);
        assert_eq!(seen.processes, BTreeMap::from([("j".to_string(), true), ("k".to_string(), false)]));
        assert_eq!((seen.pipelines.len(), seen.children["c"]["parent_job_id"].as_str()), (1, Some("j")));
        assert_eq!(seen.telegram, Some(Telegram { connected: true, client_connected: false, status_text: json!("Connecting") }));

        assert!(replay(&mut sup, &mut seen, &mut after, &json!({"events": [], "last": 3, "missed": false}), 5.5).is_none(), "nothing missed");
        // read again: nothing twice; an answer without the live state keeps the last one
        replay(&mut sup, &mut seen, &mut after, &feed(events, json!({"telegram": null})), 6.0);
        assert_eq!(sup.registry.get("j").unwrap().heartbeat_count, 1);
        assert_eq!((seen.processes.len(), seen.telegram.clone()), (2, None));

        // a failure, a fresh registration and the end of the clock
        let more = json!([
            {"seq": 4, "op": "fail", "name": "j", "reason": "boom", "metadata": null},
            {"seq": 5, "op": "register_job", "name": "j", "job_type": "BACKUP_CREATE", "replace": true},
            {"seq": 6, "op": "unregister_job", "name": "j"},
            {"seq": 7, "op": "something else", "name": "j"},
            {"seq": 8, "op": "fail", "name": "k", "reason": "down"},
        ]);
        replay(&mut sup, &mut seen, &mut after, &json!({"events": more.as_array().unwrap()[..1], "last": 4}), 7.0);
        assert_eq!((sup.registry.get("j").unwrap().state, sup.registry.get("j").unwrap().consecutive_failures), ("FAILED", 1));
        replay(&mut sup, &mut seen, &mut after, &json!({"events": more.as_array().unwrap()[1..2], "last": 5}), 8.0);
        let e = sup.registry.get("j").unwrap();
        assert_eq!((e.started_at, e.metadata["job_type"].as_str(), e.state), (8.0, Some("BACKUP_CREATE"), "UNKNOWN"));
        let line = replay(&mut sup, &mut seen, &mut after, &json!({"events": more.as_array().unwrap()[2..], "last": 8, "missed": true}), 9.0).unwrap();
        assert!(sup.registry.get("j").is_none());
        assert_eq!((sup.registry.get("k").unwrap().last_reason.as_str(), line.event, line.level), ("down", "watchdog.feed_missed", "WARN"));
        assert_eq!(after, 8);

        // the backend restarted: its feed counts from the start again
        replay(&mut sup, &mut seen, &mut after, &json!({"events": [], "last": 0}), 10.0);
        assert_eq!(after, 0);
        replay(&mut sup, &mut seen, &mut after, &json!({"events": [{"seq": 1, "op": "heartbeat", "name": "n"}], "last": 1}), 10.0);
        assert_eq!(sup.registry.get("n").unwrap().last_reason, "heartbeat");
    }

    #[test]
    fn the_supervisors_stops_are_the_managers_controls() {
        let c = Connection::open_in_memory().unwrap();
        ax_db::schema::create_fresh(&c).unwrap();
        crate::execution::ensure_tables(&c).unwrap();
        let jid = jobs::create_job(&c, "METADATA_SYNC", &NewJob::default()).unwrap();
        jobs::update_job(&c, &jid, &Row::from_iter([("status".to_string(), json!("RUNNING"))])).unwrap();
        let mut st = ControlState::default();
        let runs = BTreeMap::from([(jid.clone(), Some("exec-1".to_string()))]);
        let seen = Seen {
            children: BTreeMap::from([("c".to_string(), json!({"parent_job_id": jid}))]),
            telegram: Some(Telegram { connected: true, client_connected: true, status_text: json!("Connected") }),
            ..Seen::default()
        };
        let mut guard = LoopGuard::new(0.0);
        guard.check(9.0);
        let mut m = Watched { conn: &c, st: &mut st, runs: &runs, seen: &seen, guard: &guard, runner: Some(json!({"seq": 1})), logs: vec![], changed: vec![] };
        assert!(m.task_alive(&jid) && !m.task_alive("other"));
        assert_eq!(m.execution(&jid), Some(json!({"execution_id": "exec-1"})));
        assert_eq!((m.execution("other"), m.process_alive(&jid), m.runner()), (None, None, Some(json!({"seq": 1}))));
        assert_eq!(m.get_job(&jid).unwrap()["status"], "RUNNING");
        assert_eq!(m.supervised_child("c").unwrap()["parent_job_id"], json!(jid));
        assert!(m.telegram().unwrap().client_connected && m.loop_stalled_since(5.0));
        assert_eq!(m.active_jobs().len(), 1);
        assert!(m.latest_activity_id(&jid).is_some());
        assert!((m.now_us() - i128::from(Now::current().secs) * 1_000_000).abs() < 5_000_000);
        assert!(m.stop_unrecovered(&jid, "stuck").unwrap());
        assert_eq!(m.get_job(&jid).unwrap()["status"], "CANCELLED", "the watchdog stop is written at once");
        assert_eq!(m.changed.len(), 1);
        assert!(m.changed[0].1.contains(&Effect::TerminateWorker(jid.clone())));
        assert!(m.changed[0].1.contains(&Effect::CancelTask { job_id: jid.clone(), wait: false }), "the live run is ended: {:?}", m.changed);
        assert!(!m.stop_unrecovered("missing", "stuck").unwrap(), "nothing to stop");
        assert_eq!(m.cancel("missing"), Err("ValueError: Job not found".into()));
        m.cancel(&jid).unwrap();
        assert_eq!(m.changed.len(), 3);
        m.update_job(&jid, Row::from_iter([("current_operation".to_string(), json!("Watchdog"))]));
        assert_eq!(m.get_job(&jid).unwrap()["current_operation"], "Watchdog");
        m.log(warn("x".into(), "e", None));
        assert_eq!(m.logs.len(), 1);
        assert_eq!(raised(ControlError::Python("odd".into())), "RuntimeError: odd");
    }
}
