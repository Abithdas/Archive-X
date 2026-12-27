//! The job controls must answer, change the rows and ask the manager for the same things as Python's. Recorded by
//! `tools/parity/gen_controls_vectors.py`: a starting database, then for each call the answer or error, what was done to the Telegram
//! runner, the live tasks and the queue, the log lines, the in-memory control state and the rows.

use std::collections::BTreeSet;

use ax_db::jobs;
use ax_db::rusqlite::Connection;
use ax_jobs::controls::{self, ControlError, ControlState, Effect};
use serde_json::{json, Value};

mod common;
use common::{load, rows, state};

fn strings(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().map(|x| x.as_str().unwrap().to_string()).collect()).unwrap_or_default()
}

#[test]
fn controls_like_python() {
    let cases: Value = serde_json::from_str(include_str!("controls_cases.json")).unwrap();
    let (base, launch, mono) = (cases["base"].as_i64().unwrap(), cases["launch_id"].as_str().unwrap(), cases["monotonic"].as_f64().unwrap());
    let mut steps_seen = 0;
    for (name, case) in cases["cases"].as_object().unwrap() {
        let c = Connection::open_in_memory().unwrap();
        ax_db::schema::create_fresh(&c).unwrap();
        load(&c, &case["start"]);
        jobs::set_clock_for_tests(Some(base));
        let mut st = ControlState { queue_started: case["queue"].as_bool().unwrap(), ..Default::default() };
        let mut live: BTreeSet<String> = strings(&case["live"]).into_iter().collect();
        let runner = case["runner"].as_str().map(str::to_string);
        for step in case["steps"].as_array().unwrap() {
            let args = strings(&step["step"]);
            let (kind, jid) = (args[0].as_str(), args[1].as_str());
            let at = format!("{name}: {args:?}");
            let journal_before = rows(&c, "SELECT * FROM job_journal").len();
            let is_live = live.contains(jid);
            let result: Result<(Value, Vec<Effect>), ControlError> = match kind {
                "pause" => controls::pause_job(&c, &mut st, jid).map(|(s, e)| (json!(s), e)),
                "resume" => controls::resume_job(&c, &mut st, jid, is_live).map(|(s, e)| (json!(s), e)),
                "cancel" => controls::cancel(&c, &mut st, jid, is_live, mono).map(|(s, e)| (json!(s), e)),
                "recover" => controls::recover_job(&c, &mut st, jid, is_live, launch),
                "watchdog" => controls::watchdog_stop_unrecovered(&c, &mut st, jid, &args[2], is_live, mono).map(|(b, e)| (json!(b), e)),
                "skip" => {
                    st.skip_current(jid);
                    Ok((Value::Null, Vec::new()))
                }
                other => panic!("unknown step {other}"),
            };
            let effects = match result {
                Ok((answer, effects)) => {
                    assert_eq!(answer, step["ok"], "{at}: answer");
                    effects
                }
                Err(e) => {
                    let kind = match &e {
                        ControlError::Refused(_) => "ValueError",
                        ControlError::Python(_) => "TypeError",
                        ControlError::Db(e) => panic!("{at}: database error {e}"),
                    };
                    assert_eq!((json!(kind), json!(e.to_string())), (step["error"].clone(), step["message"].clone()), "{at}: error");
                    Vec::new()
                }
            };
            let mut runner_calls = Vec::new();
            let (mut cancels, mut enqueued, mut logs) = (Vec::new(), Vec::new(), Vec::new());
            for e in &effects {
                match e {
                    Effect::PauseTransferRunner(j) | Effect::ResumeTransferRunner(j) | Effect::StopTransferRunner(j) if runner.as_deref() == Some(j.as_str()) => {
                        runner_calls.push(match e {
                            Effect::PauseTransferRunner(_) => "pause",
                            Effect::ResumeTransferRunner(_) => "resume",
                            _ => "stop",
                        });
                    }
                    Effect::CancelTask { job_id, .. } => {
                        cancels.push(job_id.clone());
                        live.remove(job_id);
                    }
                    Effect::DropTask(j) => {
                        live.remove(j);
                    }
                    Effect::Enqueue(j) => enqueued.push(j.clone()),
                    Effect::Log(l) => logs.push(json!({"message": l.message, "level": l.level, "event": l.event, "job_id": l.job_id, "details": l.details})),
                    _ => {}
                }
            }
            assert_eq!(json!(runner_calls), step["runner"], "{at}: Telegram runner");
            assert_eq!(json!(cancels), step["cancels"], "{at}: task cancels");
            assert_eq!(json!(enqueued), step["enqueued"], "{at}: queued");
            assert_eq!(json!(logs), step["logs"], "{at}: log lines");
            assert_eq!(json!(live), step["live"], "{at}: live tasks");
            let control = json!({
                "cancelled": st.cancelled, "paused_jobs": st.paused_jobs, "skip_current": st.skip_current,
                "cancel_requested_at": st.cancel_requested_at, "cancel_escalated": st.cancel_escalated,
                "pending_before_start": st.pending_before_start,
            });
            assert_eq!(control, step["control"], "{at}: control state");
            let now = state(&c);
            let row = now["jobs"].as_array().unwrap().iter().find(|r| r["id"] == json!(jid)).cloned().unwrap_or(Value::Null);
            assert_eq!(row, step["job"], "{at}: the job's row");
            assert_eq!(json!(now["job_journal"].as_array().unwrap()[journal_before..]), step["journal_added"], "{at}: journal");
            assert_eq!(now["settings"], step["settings"], "{at}: settings");
            steps_seen += 1;
        }
        let now = state(&c);
        for t in ["jobs", "job_journal", "settings"] {
            assert_eq!(now[t], case["end"][t], "{name}: table {t} at the end");
        }
        jobs::set_clock_for_tests(None);
    }
    assert!(steps_seen >= 45, "every recorded step replayed ({steps_seen})");
}
