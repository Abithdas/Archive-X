//! `ax_telegram::transfer` times and paces a transfer as Python's `transfer_timing.py` and `transfer_progress.py` do: every case of
//! `transfer_cases.json`, recorded from Python by `tools/parity/gen_transfer_vectors.py` with given clock readings, gives the same
//! steps, totals, texts, summaries, speeds and estimates.

use ax_telegram::transfer::{format_eta, format_size, ItemClock, RollingTransferProgress, TransferTimer};
use serde_json::{json, Value};

fn cases() -> Value {
    serde_json::from_str(include_str!("transfer_cases.json")).unwrap()
}

fn f(v: &Value) -> f64 {
    v.as_f64().unwrap()
}

fn clock_state(c: &ItemClock) -> Value {
    json!({"steps": c.steps.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(), "total": c.total(), "text": c.text()})
}

/// Numbers equal as Python's floats, whether written as integers or not.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same(p, q)),
        (Value::Object(x), Value::Object(y)) => x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w))),
        _ => a == b,
    }
}

#[test]
fn every_recorded_clock_gives_the_same_steps_and_text() {
    for case in cases()["clocks"].as_array().unwrap() {
        let mut clock: Option<ItemClock> = None;
        for (i, (op, want)) in case["ops"].as_array().unwrap().iter().zip(case["results"].as_array().unwrap()).enumerate() {
            let c = clock.get_or_insert_with(|| ItemClock::new(0.0));
            match op[0].as_str().unwrap() {
                "start" => *c = ItemClock::new(f(&op[1])),
                "mark" => c.mark(op[1].as_str().unwrap(), f(&op[2])),
                "add" => c.add(op[1].as_str().unwrap(), f(&op[2])),
                "pause" => c.pause(),
                "resume" => c.resume(f(&op[1])),
                other => panic!("{other}"),
            }
            let got = clock_state(c);
            assert!(same(&got, want), "{} step {i}: {got} != {want}", case["name"]);
        }
    }
}

#[test]
fn every_recorded_timer_gives_the_same_summary_and_text() {
    for case in cases()["timers"].as_array().unwrap() {
        let mut timer = TransferTimer::new();
        let mut clock = ItemClock::new(0.0);
        for (i, (op, want)) in case["ops"].as_array().unwrap().iter().zip(case["results"].as_array().unwrap()).enumerate() {
            match op[0].as_str().unwrap() {
                "start" => clock = ItemClock::new(f(&op[1])),
                "mark" => clock.mark(op[1].as_str().unwrap(), f(&op[2])),
                "finish" => timer.finish(&clock, op[1].as_bool().unwrap()),
                "flood" => timer.flood(f(&op[1])),
                "batch" => timer.batch(op[1].as_i64().unwrap()),
                "reuse" => timer.reuse(op[1].as_bool().unwrap()),
                "reset" => timer.reset(),
                "text" => {}
                other => panic!("{other}"),
            }
            let summary = timer.summary();
            let order: Vec<&str> = summary.steps.iter().map(|s| s.step.as_str()).collect();
            let got = json!({"summary": summary.to_json(), "step_order": order, "text": timer.text()});
            assert!(same(&got, want), "{} step {i}: {got} != {want}", case["name"]);
        }
    }
}

#[test]
fn every_recorded_progress_gives_the_same_speed_and_estimate() {
    for case in cases()["progress"].as_array().unwrap() {
        let mut progress = RollingTransferProgress::new(f(&case["window"]), f(&case["minimum"]), f(&case["start"]));
        for (i, (sample, want)) in case["samples"].as_array().unwrap().iter().zip(case["results"].as_array().unwrap()).enumerate() {
            let got = if sample[0] == "finish" {
                progress.finish(sample[1].as_i64(), sample[2].as_i64(), f(&sample[3]))
            } else {
                progress.update(sample[0].as_i64().unwrap(), sample[1].as_i64().unwrap(), f(&sample[2]))
            }
            .to_json();
            assert!(same(&got, want), "{} sample {i}: {got} != {want}", case["name"]);
        }
    }
}

#[test]
fn estimates_and_sizes_read_as_python_wrote_them() {
    let all = cases();
    for pair in all["etas"].as_array().unwrap() {
        assert_eq!(format_eta(pair[0].as_f64()), pair[1].as_str().unwrap(), "{}", pair[0]);
    }
    for pair in all["sizes"].as_array().unwrap() {
        assert_eq!(format_size(f(&pair[0])), pair[1].as_str().unwrap(), "{}", pair[0]);
    }
}
