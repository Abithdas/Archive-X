//! The waiting half of the resource manager, on tokio's paused clock: the policy's clock is tied to it, so a wait of N seconds is
//! N seconds on both. While every task waits, tokio moves its clock straight to the next timer, so the times asserted here are the
//! exact moments a waiter looked again.

use ax_core::governor_policy::{Governor, GovernorConfig};
use ax_core::resource_policy::Clock;
use ax_jobs::resource_runtime::{GovernorLink, ResourceRuntime};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::{advance, timeout, Instant};

const WALL0: f64 = 1_700_000_000.0;
const MONO0: f64 = 1000.0;

fn clock() -> Clock {
    let start = Instant::now();
    Arc::new(move || {
        let t = (Instant::now() - start).as_secs_f64();
        (WALL0 + t, MONO0 + t)
    })
}

fn mid() -> Value {
    json!({"background_capacity": 3, "media_workers": 2, "hardware_acceleration": {"encoder": "none"}})
}

#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<String>>,
    probe: Mutex<Option<Arc<dyn Fn() -> bool + Send + Sync>>>,
}

impl Recorder {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    fn push(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }
    fn probe(&self) -> bool {
        (self.probe.lock().unwrap().as_ref().unwrap())()
    }
}

impl GovernorLink for Recorder {
    fn set_background_paused(&self, paused: bool) {
        self.push(format!("paused {paused}"));
    }
    fn set_playback_policy(&self, blocks_background: bool) {
        self.push(format!("policy {blocks_background}"));
    }
    fn set_stall_probe(&self, probe: Arc<dyn Fn() -> bool + Send + Sync>) {
        *self.probe.lock().unwrap() = Some(probe);
        self.push("probe".into());
    }
    fn playback_enter(&self) {
        self.push("enter".into());
    }
    fn playback_exit(&self) {
        self.push("exit".into());
    }
}

fn runtime() -> (Arc<ResourceRuntime>, Arc<Recorder>) {
    let recorder = Arc::new(Recorder::default());
    let link: Arc<dyn GovernorLink> = recorder.clone();
    (ResourceRuntime::new(mid(), 4, clock(), Some(link)), recorder)
}

fn waiting(rt: &ResourceRuntime) -> (Value, Value) {
    let snap = rt.snapshot();
    (snap["background_waiting"].clone(), snap["background_waiting_by_category"].clone())
}

#[tokio::test(start_paused = true)]
async fn a_stalled_stream_frees_a_waiting_slot_at_the_first_look_after_45_seconds() {
    let (rt, gov) = runtime();
    let start = Instant::now();
    rt.playback_enter();
    assert_eq!(gov.calls(), ["probe", "enter"]);
    assert!(!gov.probe());
    rt.acquire_background("metadata").await;
    // looks at 5, 10 ... 45 (45 s is not more than 45), then 50
    assert_eq!(Instant::now() - start, Duration::from_secs(50));
    assert!(gov.probe());
    assert_eq!(rt.snapshot()["background_active"], json!(1));
    assert_eq!(waiting(&rt), (json!(0), json!({})));
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_wait_takes_nothing_and_bytes_put_the_stall_off() {
    let (rt, _gov) = runtime();
    let start = Instant::now();
    rt.playback_enter();
    {
        let wait = rt.acquire_background("Metadata");
        tokio::pin!(wait);
        assert!(timeout(Duration::from_secs(44), &mut wait).await.is_err());
        assert_eq!(waiting(&rt), (json!(1), json!({"metadata": 1})));
    }
    assert_eq!(waiting(&rt), (json!(0), json!({})));
    assert_eq!(rt.snapshot()["background_active"], json!(0));
    rt.note_playback_activity();
    rt.acquire_background("metadata").await;
    // the stream delivered at 44 s; the waiter, started then, looks every 5 s: 89 is not more than 45 after, 94 is
    assert_eq!(Instant::now() - start, Duration::from_secs(94));
}

#[tokio::test(start_paused = true)]
async fn the_end_of_playback_wakes_a_waiter_at_once() {
    let (rt, gov) = runtime();
    rt.playback_enter();
    let start = Instant::now();
    let waiter = tokio::spawn({
        let rt = rt.clone();
        async move { rt.acquire_background("metadata").await }
    });
    let mut waiter = waiter;
    assert!(timeout(Duration::from_millis(1500), &mut waiter).await.is_err());
    // a second stream opens and closes: playback stays active, so the governor hears nothing and the waiter stays
    rt.playback_enter();
    rt.playback_exit();
    assert!(timeout(Duration::from_millis(1), &mut waiter).await.is_err());
    rt.playback_exit();
    waiter.await.unwrap();
    assert_eq!(Instant::now() - start, Duration::from_millis(1501));
    assert_eq!(gov.calls(), ["probe", "enter", "probe", "exit"]);
    assert!(!gov.probe(), "no stream is open, so nothing has stalled");
}

#[tokio::test(start_paused = true)]
async fn the_probe_hears_of_closed_and_reconciled_streams() {
    let (rt, gov) = runtime();
    rt.playback_enter();
    tokio::time::sleep(Duration::from_secs(46)).await;
    assert!(gov.probe());
    rt.playback_exit();
    assert!(!gov.probe());
    for _ in 0..3 {
        rt.playback_enter();
    }
    tokio::time::sleep(Duration::from_secs(46)).await;
    assert!(gov.probe());
    assert_eq!(rt.reconcile_playback(0), 3);
    assert!(!gov.probe());
}

#[tokio::test(start_paused = true)]
async fn a_full_house_waits_for_a_release() {
    let (rt, _gov) = runtime();
    for category in ["metadata", "conversion", "preview"] {
        rt.acquire_background(category).await;
    }
    let start = Instant::now();
    let waiter = tokio::spawn({
        let rt = rt.clone();
        async move { rt.acquire_background("upload").await }
    });
    let mut waiter = waiter;
    assert!(timeout(Duration::from_millis(12_500), &mut waiter).await.is_err());
    assert_eq!(waiting(&rt), (json!(1), json!({"upload": 1})));
    rt.release_background("conversion");
    waiter.await.unwrap();
    assert_eq!(Instant::now() - start, Duration::from_millis(12_500));
    assert_eq!(rt.release_leaked_slots(), 3);
    assert_eq!(rt.snapshot()["background_active"], json!(0));
    // the leaked-slot release wakes a waiter too
    for category in ["metadata", "conversion", "preview"] {
        rt.acquire_background(category).await;
    }
    let mut waiter = tokio::spawn({
        let rt = rt.clone();
        async move { rt.acquire_background("upload").await }
    });
    assert!(timeout(Duration::from_millis(2500), &mut waiter).await.is_err());
    assert_eq!(rt.release_leaked_slots(), 3);
    waiter.await.unwrap();
    assert_eq!(Instant::now() - start, Duration::from_secs(15));
}

#[tokio::test(start_paused = true)]
async fn the_ui_heartbeat_expires_after_8_seconds_without_one() {
    let (rt, gov) = runtime();
    let start = Instant::now();
    rt.interactive_playback_enter();
    tokio::time::sleep(Duration::from_secs(9)).await;
    rt.interactive_playback_heartbeat();
    // the watch looks at 8 s (8 s is not more than 8) and at 16 s (7 s after the heartbeat), then at 24 s it is 15 s
    tokio::time::sleep_until(start + Duration::from_millis(23_900)).await;
    assert_eq!(rt.snapshot()["interactive_playback"], json!(true));
    rt.wait_for_interactive_clear().await;
    assert_eq!(Instant::now() - start, Duration::from_secs(24));
    assert_eq!(gov.calls(), ["enter", "exit"]);
}

#[tokio::test(start_paused = true)]
async fn a_new_session_gets_a_new_watch_timed_from_its_start() {
    let (rt, _gov) = runtime();
    let start = Instant::now();
    rt.interactive_playback_enter();
    advance(Duration::from_secs(5)).await;
    rt.interactive_playback_exit();
    advance(Duration::from_secs(1)).await;
    rt.interactive_playback_enter();
    // the new watch looks at 14 s (8 s after the start, not more than 8) and at 22 s; the old one would have ended it at 16 s
    rt.wait_for_interactive_clear().await;
    assert_eq!(Instant::now() - start, Duration::from_secs(22));
}

#[tokio::test(start_paused = true)]
async fn an_expiry_with_a_stream_open_leaves_the_governor_playing_and_an_exit_stops_the_watch() {
    let (rt, gov) = runtime();
    rt.interactive_playback_enter();
    rt.playback_enter();
    tokio::time::sleep(Duration::from_secs(17)).await;
    assert_eq!(rt.snapshot()["interactive_playback"], json!(false));
    assert_eq!(gov.calls(), ["enter", "probe"]);
    rt.playback_exit();
    rt.interactive_playback_enter();
    rt.interactive_playback_exit();
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(gov.calls(), ["enter", "probe", "exit", "enter", "exit"]);
}

#[tokio::test(start_paused = true)]
async fn a_pause_holds_the_checkpoint_until_the_resume() {
    let (rt, gov) = runtime();
    rt.pause_background("stop");
    let start = Instant::now();
    let waiter = tokio::spawn({
        let rt = rt.clone();
        async move { rt.checkpoint("metadata").await }
    });
    let mut waiter = waiter;
    assert!(timeout(Duration::from_secs(600), &mut waiter).await.is_err());
    rt.resume_background();
    waiter.await.unwrap();
    assert_eq!(Instant::now() - start, Duration::from_secs(600));
    assert_eq!(gov.calls(), ["paused true", "policy true", "paused false"]);
    rt.configure(Some("background"), None, None, None, "").unwrap();
    assert!(rt.configure(Some("nonsense"), None, None, None, "").is_err());
    assert_eq!(gov.calls(), ["paused true", "policy true", "paused false", "policy false"]);
}

#[tokio::test(start_paused = true)]
async fn the_service_slot_and_the_checkpoint_wait_for_a_stream_until_it_stalls() {
    let (rt, _gov) = runtime();
    rt.playback_enter();
    let start = Instant::now();
    rt.acquire_service(false).await;
    assert_eq!(Instant::now() - start, Duration::ZERO);
    rt.release_service();
    rt.acquire_service(true).await;
    assert_eq!(Instant::now() - start, Duration::from_secs(50));
    rt.release_service();
    rt.note_playback_activity();
    rt.checkpoint("metadata").await;
    assert_eq!(Instant::now() - start, Duration::from_secs(100));
    // conversion, which playback never holds back, passes at once
    rt.note_playback_activity();
    rt.checkpoint("conversion").await;
    assert_eq!(Instant::now() - start, Duration::from_secs(100));
}

#[tokio::test(start_paused = true)]
async fn a_reconcile_tells_the_governor_once_per_stale_lease() {
    let (rt, gov) = runtime();
    for _ in 0..3 {
        rt.playback_enter();
    }
    assert_eq!(rt.reconcile_playback(1), 2);
    assert_eq!(rt.reconcile_playback(1), 0);
    // Python's own behaviour: one stream is still open, yet the governor heard two exits after its one enter
    assert_eq!(gov.calls(), ["probe", "enter", "probe", "probe", "exit", "exit"]);
}

#[tokio::test(start_paused = true)]
async fn the_real_governor_lets_its_slots_through_once_the_stream_stalls() {
    let governor = Arc::new(Mutex::new(Governor::new(GovernorConfig::default(), clock())));
    let link: Arc<dyn GovernorLink> = governor.clone();
    let rt = ResourceRuntime::new(mid(), 4, clock(), Some(link));
    rt.playback_enter();
    assert!(governor.lock().unwrap().playback_clear_must_wait());
    tokio::time::sleep(Duration::from_secs(46)).await;
    // the probe runs under the governor's lock and reads the published inputs, not the policy's lock
    let policy_held = rt.with_policy(|_| governor.lock().unwrap().playback_clear_must_wait());
    assert!(!policy_held);
    rt.note_playback_activity();
    assert!(governor.lock().unwrap().playback_clear_must_wait());
    rt.playback_exit();
    assert!(!governor.lock().unwrap().playback_clear_must_wait());
}
