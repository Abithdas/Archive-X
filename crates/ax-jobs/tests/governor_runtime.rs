//! Replays `governor_runtime_cases.json` (recorded by `tools/parity/gen_governor_runtime_vectors.py` from Python's real slot context
//! managers on a virtual clock) on `ax_jobs::governor_runtime`, with tokio's paused clock as the governor's clock: each slot must take the
//! time Python's took and leave the same snapshot, inside the slot and after it. Tokio's timers fire on whole milliseconds, so times are
//! compared to within a few of them.

use ax_core::governor_policy::{Governor, GovernorConfig};
use ax_jobs::governor_runtime::GovernorRuntime;
use serde_json::Value;
use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::time::Instant;

fn cases() -> Value {
    serde_json::from_str(include_str!("governor_runtime_cases.json")).unwrap()
}

/// Equal, numbers to within `tol`.
fn close(a: &Value, b: &Value, tol: f64, at: &str) {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            let (x, y) = (x.as_f64().unwrap(), y.as_f64().unwrap());
            assert!((x - y).abs() <= tol, "{at}: {x} != {y}");
        }
        (Value::Object(x), Value::Object(y)) => {
            let keys = |m: &serde_json::Map<String, Value>| m.keys().cloned().collect::<std::collections::BTreeSet<_>>();
            assert_eq!(keys(x), keys(y), "{at}: keys");
            for (k, v) in x {
                close(v, &y[k], tol, &format!("{at}.{k}"));
            }
        }
        (Value::Array(x), Value::Array(y)) => {
            assert_eq!(x.len(), y.len(), "{at}: length");
            for (i, (v, w)) in x.iter().zip(y).enumerate() {
                close(v, w, tol, &format!("{at}[{i}]"));
            }
        }
        _ => assert_eq!(a, b, "{at}"),
    }
}

async fn enter(rt: &Arc<GovernorRuntime>, spec: &Value) -> Box<dyn Any> {
    let size = || spec["size"].as_i64();
    let allow = || spec["allow"].as_bool().unwrap();
    match spec["slot"].as_str().unwrap() {
        "rpc" => Box::new(rt.rpc_slot(spec["playback"].as_bool().unwrap()).await),
        "range" => Box::new(rt.range_slot(size(), allow()).await),
        "playback_range" => Box::new(rt.playback_range_slot(spec["deadline"].as_f64()).await),
        "file" => Box::new(rt.file_slot(size(), spec["dc"].as_i64(), allow()).await),
        "fingerprint" => Box::new(rt.fingerprint_slot().await),
        "transfer" => Box::new(rt.transfer_slot().await),
        "upload" => Box::new(rt.upload_slot().await),
        other => panic!("{other}"),
    }
}

#[test]
fn the_config_is_the_one_python_ran_with() {
    let c = cases();
    let d = GovernorConfig::default();
    assert_eq!(c["config"]["PLAYBACK_FOREGROUND_RANGE_INTERVAL_SECONDS"].as_f64().unwrap(), d.playback_range_interval);
    assert_eq!(c["config"]["PLAYBACK_FOREGROUND_RPC_INTERVAL_SECONDS"].as_f64().unwrap(), d.playback_rpc_interval);
    assert_eq!(c["config"]["TELEGRAM_FINGERPRINT_CONCURRENCY"], d.fingerprint_concurrency);
    assert_eq!(c["config"]["TRANSFER_GOVERNOR_PLAYBACK_DEADLINE_SECONDS"].as_f64().unwrap(), d.playback_deadline_seconds);
}

#[tokio::test(start_paused = true)]
async fn every_recorded_slot_takes_the_recorded_time_and_leaves_the_recorded_state() {
    let c = cases();
    let (wall0, mono0) = (c["wall0"].as_f64().unwrap(), c["mono0"].as_f64().unwrap());
    let mut total = 0;
    for (name, steps) in c["scenarios"].as_object().unwrap() {
        let start = Instant::now();
        // advances the recording makes without anyone waiting are added to tokio's own clock
        let now = move || (Instant::now() - start).as_secs_f64();
        let rt = GovernorRuntime::new(Governor::new(GovernorConfig::default(), Arc::new(move || (wall0 + now(), mono0 + now()))));
        let mut held: HashMap<String, Box<dyn Any>> = HashMap::new();
        for (i, step) in steps.as_array().unwrap().iter().enumerate() {
            total += 1;
            let at = format!("{name} step {i} {}", step["op"]);
            let logs_before = rt.with(|g| g.logs.len());
            let s = |k: &str| step[k].as_str();
            let f = |k: &str| step[k].as_f64().unwrap();
            match step["op"].as_str().unwrap() {
                "advance" => tokio::time::advance(std::time::Duration::from_secs_f64(f("seconds"))).await,
                "p_enter" => rt.with(|g| g.playback_enter()),
                "p_exit" => rt.with(|g| g.playback_exit()),
                "policy" => rt.with(|g| g.set_playback_policy(step["blocks"].as_bool().unwrap())),
                "pause" => rt.with(|g| g.set_background_paused(step["paused"].as_bool().unwrap())),
                "stall_after" => {
                    let until = now() + f("seconds");
                    rt.with(|g| g.stall_probe = Some(Arc::new(move || now() > until)));
                }
                "floodwait" => rt.with(|g| g.note_floodwait(f("seconds"), s("kind"), s("request"))),
                "dl_flood" => rt.with(|g| g.note_download_floodwait(f("seconds"), s("lane").unwrap(), None, 0, 0)),
                "upload_flood" => rt.with(|g| g.note_upload_floodwait(f("seconds"), s("request"))),
                "neterr" => rt.with(|g| g.note_network_error(s("message").unwrap())),
                "rpc_ok" => rt.with(|g| g.note_rpc_success(f("elapsed"))),
                op @ ("slot" | "hold") => {
                    let spec = if op == "slot" { step } else { &step["slot"] };
                    let entered = Instant::now();
                    let guard = enter(&rt, spec).await;
                    let elapsed = (Instant::now() - entered).as_secs_f64();
                    assert!((elapsed - f("elapsed")).abs() <= 0.003, "{at}: took {elapsed}, Python {}", f("elapsed"));
                    close(&rt.with(|g| g.snapshot()), &step["inside"], 0.01, &format!("{at} inside"));
                    if op == "hold" {
                        held.insert(s("id").unwrap().to_string(), guard);
                    }
                }
                "drop" => drop(held.remove(s("id").unwrap()).expect("held")),
                other => panic!("{at}: {other}"),
            }
            let logs: Vec<Value> = rt.with(|g| g.logs[logs_before..].iter().map(|(level, msg)| serde_json::json!([level, msg])).collect());
            assert_eq!(Value::Array(logs), step["logs"], "{at}: logs");
            assert!((now() - f("at")).abs() <= 0.01, "{at}: at {}, Python {}", now(), f("at"));
            close(&rt.with(|g| g.snapshot()), &step["snapshot"], 0.01, &at);
        }
        assert!(held.is_empty());
    }
    assert!(total >= 100, "{total} steps");
}

// ---- what a recording cannot show: waits that another holder ends ------------------------------------------------------------------

mod held {
    use super::*;
    use ax_jobs::resource_runtime::{GovernorLink, ResourceRuntime};
    use serde_json::json;
    use std::time::Duration;
    use tokio::time::timeout;

    fn runtime() -> (Arc<GovernorRuntime>, impl Fn() -> f64 + Send + Sync + Clone + 'static) {
        let start = Instant::now();
        let now = move || (Instant::now() - start).as_secs_f64();
        let rt = GovernorRuntime::new(Governor::new(GovernorConfig::default(), Arc::new(move || (1_930_713_967.0 + now(), 5_000.0 + now()))));
        (rt, now)
    }

    fn snap(rt: &GovernorRuntime, key: &str) -> Value {
        rt.with(|g| g.snapshot())[key].clone()
    }

    #[tokio::test(start_paused = true)]
    async fn background_ranges_yield_to_a_waiting_playback_range() {
        let (rt, now) = runtime();
        rt.with(|g| g.note_floodwait(3.0, Some("rpc"), None));
        let mut playback = tokio::spawn({
            let rt = rt.clone();
            async move { rt.playback_range_slot(None).await }
        });
        assert!(timeout(Duration::from_millis(10), &mut playback).await.is_err());
        assert_eq!(snap(&rt, "telegram_playback_waiters_global"), json!(1));
        // a live-seek preview may run during playback but not ahead of a waiting playback request: it goes once playback is in
        let preview = rt.range_slot(Some(5), true).await;
        assert!((now() - 3.0).abs() < 0.03, "{}", now());
        assert!(playback.is_finished());
        drop(preview);
        let slot = playback.await.unwrap();
        assert_eq!(snap(&rt, "playback_range_active"), json!(1));
        drop(slot);
        assert_eq!(snap(&rt, "playback_range_active"), json!(0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_playback_range_gives_its_announcement_back() {
        let (rt, _) = runtime();
        rt.with(|g| g.note_floodwait(30.0, Some("rpc"), None));
        assert!(timeout(Duration::from_secs(2), rt.playback_range_slot(None)).await.is_err());
        for key in ["telegram_playback_waiters_global", "playback_range_waiting", "playback_range_reservations", "playback_range_active"] {
            assert_eq!(snap(&rt, key), json!(0), "{key}");
        }
        assert_eq!(snap(&rt, "playback_range_requests"), json!(1));
    }

    #[tokio::test(start_paused = true)]
    async fn the_rpc_permit_passes_to_the_next_caller_at_its_release() {
        let (rt, now) = runtime();
        let first = rt.rpc_slot(false).await;
        let mut second = tokio::spawn({
            let rt = rt.clone();
            async move { rt.rpc_slot(false).await }
        });
        assert!(timeout(Duration::from_millis(1100), &mut second).await.is_err());
        drop(first);
        let second = second.await.unwrap();
        // woken by the release, not by its next 0.25 s look; the spacing (0.12 s) is long past
        assert!((now() - 1.1).abs() < 0.002, "{}", now());
        assert_eq!(snap(&rt, "rpc_active"), json!(1));
        drop(second);
        assert_eq!(snap(&rt, "rpc_active"), json!(0));
    }

    #[tokio::test(start_paused = true)]
    async fn transfers_fingerprints_and_file_operations_have_their_limits() {
        let (rt, _) = runtime();
        let transfers: Vec<_> = futures_join(3, || rt.transfer_slot()).await;
        assert_eq!(snap(&rt, "transfer_active"), json!(3));
        assert!(timeout(Duration::from_secs(5), rt.transfer_slot()).await.is_err());
        assert_eq!(snap(&rt, "transfer_active"), json!(3));
        drop(transfers);
        assert_eq!(snap(&rt, "transfer_active"), json!(0));

        let prints: Vec<_> = futures_join(4, || rt.fingerprint_slot()).await;
        assert!(timeout(Duration::from_secs(5), rt.fingerprint_slot()).await.is_err());
        drop(prints);
        let _print = rt.fingerprint_slot().await;

        rt.with(|g| g.set_telegram_download_limits(Some(&json!(2)), Some(&json!(1))));
        let small: Vec<_> = futures_join(2, || rt.file_slot(Some(5), Some(4), false)).await;
        assert!(timeout(Duration::from_secs(5), rt.file_slot(Some(5), Some(4), false)).await.is_err());
        let _other_dc = rt.file_slot(Some(5), Some(5), false).await;
        let _large = rt.file_slot(Some(30 << 20), Some(4), false).await;
        assert_eq!(snap(&rt, "telegram_file_active_by_dc"), json!({"4:large": 1, "4:small": 2, "5:small": 1}));
        drop(small);
        let _again = rt.file_slot(Some(5), Some(4), false).await;
    }

    async fn futures_join<T, F: std::future::Future<Output = T>>(n: usize, make: impl Fn() -> F) -> Vec<T> {
        let mut out = Vec::new();
        for _ in 0..n {
            out.push(make().await);
        }
        out
    }

    #[tokio::test(start_paused = true)]
    async fn the_resource_manager_drives_the_governor_and_its_stall_probe() {
        let (rt, now) = runtime();
        let link: Arc<dyn GovernorLink> = rt.clone();
        let start = Instant::now();
        let resources = ResourceRuntime::new(
            json!({"background_capacity": 3}),
            4,
            Arc::new(move || {
                let t = (Instant::now() - start).as_secs_f64();
                (1_930_713_967.0 + t, 5_000.0 + t)
            }),
            Some(link),
        );
        resources.playback_enter();
        assert_eq!(snap(&rt, "playback_active"), json!(true));
        // a background request waits for the stream; with no bytes for 45 s it has stalled, and the next look (every 0.25 s) lets it go
        let _call = rt.rpc_slot(false).await;
        assert!((now() - 45.25).abs() < 0.01, "{}", now());
        resources.note_playback_activity();
        assert!(rt.with(|g| g.playback_clear_must_wait()));
        let mut transfer = tokio::spawn({
            let rt = rt.clone();
            async move { rt.transfer_slot().await }
        });
        assert!(timeout(Duration::from_millis(3100), &mut transfer).await.is_err());
        resources.playback_exit();
        let _transfer = transfer.await.unwrap();
        // woken by the end of playback at once, not at its next 0.25 s look
        assert!((now() - 48.35).abs() < 0.002, "{}", now());
        resources.pause_background("stop");
        assert!(timeout(Duration::from_secs(3), rt.range_slot(Some(5), false)).await.is_err());
        resources.resume_background();
        let _range = rt.range_slot(Some(5), false).await;
    }
}

mod races {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn runtime() -> (Arc<GovernorRuntime>, impl Fn() -> f64 + Clone) {
        let start = Instant::now();
        let now = move || (Instant::now() - start).as_secs_f64();
        let rt = GovernorRuntime::new(Governor::new(GovernorConfig::default(), Arc::new(move || (1_930_713_967.0 + now(), 5_000.0 + now()))));
        (rt, now)
    }

    async fn pause(ms: u64) {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn playback_that_starts_during_a_cooldown_is_still_waited_for() {
        let (rt, now) = runtime();
        rt.with(|g| g.note_floodwait(3.0, Some("rpc"), None));
        let call = tokio::spawn({
            let rt = rt.clone();
            async move { rt.rpc_slot(false).await }
        });
        pause(500).await;
        rt.with(|g| g.playback_enter());
        pause(4000).await;
        assert!(!call.is_finished());
        rt.with(|g| g.playback_exit());
        let _call = call.await.unwrap();
        assert!((now() - 4.5).abs() < 0.002, "{}", now());
    }

    #[tokio::test(start_paused = true)]
    async fn a_released_file_operation_lets_the_next_in_at_its_next_look() {
        let (rt, now) = runtime();
        rt.with(|g| g.set_telegram_download_limits(Some(&json!(1)), Some(&json!(1))));
        let first = rt.file_slot(Some(5), Some(2), false).await;
        let next = tokio::spawn({
            let rt = rt.clone();
            async move { rt.file_slot(Some(5), Some(2), false).await }
        });
        pause(1010).await;
        drop(first);
        let _next = next.await.unwrap();
        // the waiter looks every 0.05 s: 1.00, then 1.05
        assert!((now() - 1.05).abs() < 0.002, "{}", now());
    }

    #[tokio::test(start_paused = true)]
    async fn a_fingerprint_or_transfer_that_gets_its_permit_during_playback_waits_for_it() {
        let (rt, now) = runtime();
        let mut prints = Vec::new();
        for _ in 0..4 {
            prints.push(rt.fingerprint_slot().await);
        }
        let print = tokio::spawn({
            let rt = rt.clone();
            async move { rt.fingerprint_slot().await }
        });
        let mut transfers = Vec::new();
        for _ in 0..3 {
            transfers.push(rt.transfer_slot().await);
        }
        let transfer = tokio::spawn({
            let rt = rt.clone();
            async move { rt.transfer_slot().await }
        });
        pause(100).await;
        rt.with(|g| g.playback_enter());
        prints.pop();
        transfers.pop();
        pause(2000).await;
        assert!(!print.is_finished() && !transfer.is_finished());
        assert_eq!(rt.with(|g| g.snapshot())["transfer_active"], json!(2), "the waiting transfer holds a permit but has not started");
        rt.with(|g| g.playback_exit());
        let _print = print.await.unwrap();
        let _transfer = transfer.await.unwrap();
        assert!((now() - 2.1).abs() < 0.002, "{}", now());
        assert_eq!(rt.with(|g| g.snapshot())["transfer_active"], json!(3));
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_holds_a_new_transfer_back() {
        let (rt, now) = runtime();
        rt.with(|g| g.set_background_paused(true));
        let transfer = tokio::spawn({
            let rt = rt.clone();
            async move { rt.transfer_slot().await }
        });
        pause(1050).await;
        assert!(!transfer.is_finished());
        rt.with(|g| g.set_background_paused(false));
        let _transfer = transfer.await.unwrap();
        // the pause is looked at every 0.1 s
        assert!((now() - 1.1).abs() < 0.002, "{}", now());
    }
}
