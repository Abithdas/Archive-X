//! The waiting half of Python's `InteractiveResourceManager` (`core/resource_manager.py`): the decisions are
//! `ax_core::resource_policy::ResourcePolicy`, recorded from Python and replayed; this module adds the condition the callers wait
//! on, the five-second second look while a stream may stall, the interactive heartbeat's expiry watch and the calls into the
//! governor.
//!
//! Python waits on one `asyncio.Condition` and wakes every waiter on each change (`notify_all`), and each waiter looks at the state
//! again. Here the state sits behind a `std::sync::Mutex` that is never held across an await, and one `tokio::sync::Notify`
//! plays the condition: a waiter registers for the next wake-up *before* it looks, so no change is missed between the look and the
//! wait.
//!
//! Lock order: the policy, then the governor. The governor calls the stall probe while it holds its own lock, so the probe must not
//! take the policy's: it reads [`StallInputs`], which the runtime publishes after each change, as Python's probe reads plain
//! attributes.

use ax_core::governor_policy::Governor;
use ax_core::resource_policy::{Clock, ConfigError, InteractiveExpiry, ResourcePolicy};
use serde_json::{Map, Value};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// A waiter that may be held back by a stream looks again this often, to see whether the stream has stalled (Python's
/// `wait_for(self._condition.wait(), 5.0)`).
pub const STALL_RECHECK: Duration = Duration::from_secs(5);
/// How often the interactive expiry watch looks (`asyncio.sleep(8.0)`).
pub const INTERACTIVE_EXPIRY_LOOK: Duration = Duration::from_secs(8);

/// What the resource manager tells the governor. Implemented for `Mutex<Governor>`; tests record the calls.
pub trait GovernorLink: Send + Sync {
    fn set_background_paused(&self, paused: bool);
    fn set_playback_policy(&self, blocks_background: bool);
    /// `governor.stall_probe = self.playback_stalled`, set on every `playback_enter`.
    fn set_stall_probe(&self, probe: Arc<dyn Fn() -> bool + Send + Sync>);
    fn playback_enter(&self);
    fn playback_exit(&self);
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl GovernorLink for Mutex<Governor> {
    fn set_background_paused(&self, paused: bool) {
        lock(self).set_background_paused(paused);
    }
    fn set_playback_policy(&self, blocks_background: bool) {
        lock(self).set_playback_policy(blocks_background);
    }
    fn set_stall_probe(&self, probe: Arc<dyn Fn() -> bool + Send + Sync>) {
        lock(self).stall_probe = Some(probe);
    }
    fn playback_enter(&self) {
        lock(self).playback_enter();
    }
    fn playback_exit(&self) {
        lock(self).playback_exit();
    }
}

/// What `playback_stalled` reads, published without a lock for the governor's probe.
pub struct StallInputs {
    streams: AtomicI64,
    last_stream_activity: AtomicU64,
    clock: Clock,
}

impl StallInputs {
    fn publish(&self, policy: &ResourcePolicy) {
        let (streams, last) = policy.stall_inputs();
        self.last_stream_activity.store(last.to_bits(), Ordering::SeqCst);
        self.streams.store(streams, Ordering::SeqCst);
    }

    pub fn stalled(&self) -> bool {
        let streams = self.streams.load(Ordering::SeqCst);
        let last = f64::from_bits(self.last_stream_activity.load(Ordering::SeqCst));
        ResourcePolicy::stalled_from(streams, last, (self.clock)().1)
    }
}

pub struct ResourceRuntime {
    policy: Mutex<ResourcePolicy>,
    changed: Notify,
    governor: Option<Arc<dyn GovernorLink>>,
    stall: Arc<StallInputs>,
    expiry_watch: Mutex<Option<JoinHandle<()>>>,
}

/// Counts a caller of `acquire_background` as waiting for as long as it waits, a cancelled caller included (Python's `finally`).
struct Waiting<'a> {
    runtime: &'a ResourceRuntime,
    category: &'a str,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        lock(&self.runtime.policy).end_waiting(self.category);
    }
}

impl ResourceRuntime {
    /// `InteractiveResourceManager(governor=..., hardware_profile=...)`; `clock` gives (wall, monotonic) seconds.
    pub fn new(hardware_profile: Value, cpu_count: i64, clock: Clock, governor: Option<Arc<dyn GovernorLink>>) -> Arc<Self> {
        let policy = ResourcePolicy::new(hardware_profile, cpu_count, clock.clone());
        let stall = Arc::new(StallInputs { streams: AtomicI64::new(0), last_stream_activity: AtomicU64::new(0f64.to_bits()), clock });
        Arc::new(ResourceRuntime { policy: Mutex::new(policy), changed: Notify::new(), governor, stall, expiry_watch: Mutex::new(None) })
    }

    /// Read or change the policy directly (status, snapshot, media policy). A change made here wakes no one.
    pub fn with_policy<R>(&self, f: impl FnOnce(&mut ResourcePolicy) -> R) -> R {
        f(&mut lock(&self.policy))
    }

    /// `playback_stalled`, as the governor's probe sees it.
    pub fn playback_stalled(&self) -> bool {
        self.stall.stalled()
    }

    fn wake(&self) {
        self.changed.notify_waiters();
    }

    fn governor(&self, f: impl FnOnce(&dyn GovernorLink)) {
        if let Some(g) = &self.governor {
            f(g.as_ref());
        }
    }

    /// Waits until `ready` answers true, looking again on every change and, with `recheck`, at least that often.
    async fn wait_until(&self, recheck: Option<Duration>, mut ready: impl FnMut(&mut ResourcePolicy) -> bool) {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if ready(&mut lock(&self.policy)) {
                return;
            }
            match recheck {
                Some(every) => {
                    let _ = tokio::time::timeout(every, notified).await;
                }
                None => notified.await,
            }
        }
    }

    // ---- configuration and pause --------------------------------------------------------------------------------------------------

    /// `configure`. On success the governor learns whether playback now holds background traffic back. Wakes no one, as in Python.
    pub fn configure(
        &self,
        mode: Option<&str>,
        limits: Option<&Map<String, Value>>,
        playback_gate: Option<bool>,
        expires_seconds: Option<&Value>,
        label: &str,
    ) -> Result<(), ConfigError> {
        let mut p = lock(&self.policy);
        p.configure(mode, limits, playback_gate, expires_seconds, label)?;
        let blocks = p.playback_blocks_background();
        self.governor(|g| g.set_playback_policy(blocks));
        Ok(())
    }

    pub fn pause_background(&self, reason: &str) {
        let mut p = lock(&self.policy);
        p.pause_background(reason);
        let blocks = p.playback_blocks_background();
        self.governor(|g| {
            g.set_background_paused(true);
            g.set_playback_policy(blocks);
        });
        drop(p);
        self.wake();
    }

    pub fn resume_background(&self) {
        lock(&self.policy).resume_background();
        self.governor(|g| g.set_background_paused(false));
        self.wake();
    }

    // ---- playback ------------------------------------------------------------------------------------------------------------------

    pub fn playback_enter(&self) {
        let mut p = lock(&self.policy);
        let became_active = p.playback_enter();
        self.stall.publish(&p);
        let stall = self.stall.clone();
        self.governor(|g| {
            g.set_stall_probe(Arc::new(move || stall.stalled()));
            if became_active {
                g.playback_enter();
            }
        });
        drop(p);
        self.wake();
    }

    pub fn playback_exit(&self) {
        let mut p = lock(&self.policy);
        let ended = p.playback_exit();
        self.stall.publish(&p);
        if ended {
            self.governor(|g| g.playback_exit());
        }
        drop(p);
        self.wake();
    }

    /// The UI says a video is playing; its heartbeat must come at least every 8 s, or the watch switches it off.
    pub fn interactive_playback_enter(self: &Arc<Self>) {
        let mut p = lock(&self.policy);
        if p.interactive_playback_enter() {
            self.governor(|g| g.playback_enter());
        }
        let mut watch = lock(&self.expiry_watch);
        if watch.as_ref().is_none_or(|w| w.is_finished()) {
            let runtime = Arc::downgrade(self);
            // the first look is timed from now, not from when the task first runs
            let mut look_at = tokio::time::Instant::now() + INTERACTIVE_EXPIRY_LOOK;
            *watch = Some(tokio::spawn(async move {
                loop {
                    tokio::time::sleep_until(look_at).await;
                    look_at = tokio::time::Instant::now() + INTERACTIVE_EXPIRY_LOOK;
                    let Some(runtime) = runtime.upgrade() else { return };
                    if runtime.interactive_expiry_look() {
                        return;
                    }
                }
            }));
        }
        drop(watch);
        drop(p);
        self.wake();
    }

    /// One look of the expiry watch; true when the watch ends.
    fn interactive_expiry_look(&self) -> bool {
        let mut p = lock(&self.policy);
        match p.interactive_expiry_check() {
            InteractiveExpiry::Ended => true,
            InteractiveExpiry::Fresh => false,
            InteractiveExpiry::Expired { playback_ended } => {
                if playback_ended {
                    self.governor(|g| g.playback_exit());
                }
                drop(p);
                self.wake();
                true
            }
        }
    }

    pub fn interactive_playback_heartbeat(&self) {
        let mut p = lock(&self.policy);
        if p.interactive_playback {
            p.interactive_playback_heartbeat();
            drop(p);
            self.wake();
        }
    }

    pub fn interactive_playback_exit(&self) {
        let mut p = lock(&self.policy);
        let ended = p.interactive_playback_exit();
        if let Some(watch) = lock(&self.expiry_watch).take() {
            watch.abort();
        }
        if ended {
            self.governor(|g| g.playback_exit());
        }
        drop(p);
        self.wake();
    }

    /// `reconcile_playback`: leases held beyond what the app reports are released; returns how many. Like Python, the governor is
    /// told playback ended once for every stale lease, even when a stream is still open.
    pub fn reconcile_playback(&self, expected_streams: i64) -> i64 {
        let mut p = lock(&self.policy);
        let stale = p.reconcile_playback(expected_streams);
        if stale > 0 {
            self.stall.publish(&p);
            self.governor(|g| (0..stale).for_each(|_| g.playback_exit()));
            drop(p);
            self.wake();
        }
        stale
    }

    /// A playback stream delivered bytes. Wakes no one, as in Python: a waiter held back by a stall that just ended is already free
    /// to go, and one that was not held back loses nothing.
    pub fn note_playback_activity(&self) {
        let mut p = lock(&self.policy);
        p.note_playback_activity();
        self.stall.publish(&p);
    }

    // ---- background admission ------------------------------------------------------------------------------------------------------

    /// `cooperative_background_checkpoint`: a background job's safe point. It waits while background work is paused and, when
    /// playback holds its category back, while a stream is open and has not stalled.
    pub async fn checkpoint(&self, category: &str) {
        let held_by_playback = {
            let mut p = lock(&self.policy);
            p.playback_active() && p.playback_blocks_category(category)
        };
        if held_by_playback {
            self.wait_until(Some(STALL_RECHECK), |p| !p.checkpoint_must_wait(category)).await;
        } else {
            self.wait_until(None, |p| !p.background_paused).await;
        }
        tokio::task::yield_now().await;
    }

    /// `wait_for_interactive_clear`: waits until no playback of any kind is active.
    pub async fn wait_for_interactive_clear(&self) {
        self.wait_until(None, |p| !p.playback_active()).await;
    }

    pub async fn acquire_service(&self, block_playback: bool) {
        self.wait_until(Some(STALL_RECHECK), |p| {
            if p.service_must_wait(block_playback) {
                return false;
            }
            p.acquire_service();
            true
        })
        .await;
        self.wake();
    }

    pub fn release_service(&self) {
        lock(&self.policy).release_service();
        self.wake();
    }

    /// `acquire_background`: waits for a background slot of `category`. Cancelling the wait leaves nothing taken and the waiting
    /// counts as they were. Give the slot back with [`Self::release_background`].
    pub async fn acquire_background(&self, category: &str) {
        lock(&self.policy).begin_waiting(category);
        let _waiting = Waiting { runtime: self, category };
        self.wait_until(Some(STALL_RECHECK), |p| p.try_take_background(category)).await;
    }

    /// `release_background`. Nothing is awaited, so a caller that is being cancelled cannot lose the release (Python lowers the counts
    /// before its first await for the same reason).
    pub fn release_background(&self, category: &str) {
        lock(&self.policy).release_background(category);
        self.wake();
    }

    /// `release_leaked_slots`: every background slot is given back; returns how many the counts said were taken.
    pub fn release_leaked_slots(&self) -> i64 {
        let leaked = lock(&self.policy).release_leaked_slots();
        self.wake();
        leaked
    }

    pub fn snapshot(&self) -> Value {
        lock(&self.policy).snapshot()
    }

    pub fn status(&self) -> Value {
        lock(&self.policy).status()
    }

    pub fn media_policy(&self) -> Value {
        lock(&self.policy).media_policy()
    }
}

impl Drop for ResourceRuntime {
    fn drop(&mut self) {
        if let Some(watch) = lock(&self.expiry_watch).take() {
            watch.abort();
        }
    }
}
