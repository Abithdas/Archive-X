//! The waiting half of Python's `TransferGovernor` (`core/governor.py`): the decisions are `ax_core::governor_policy::Governor`, recorded
//! from Python and replayed; this module is its `telegram_*_slot` context managers, each a future that resolves to a guard which gives
//! everything back when dropped, a cancelled wait included.
//!
//! Python waits three ways and each is kept: a condition looked at again on a timeout and woken by a change (the wait for playback to
//! clear, 0.25 s; the RPC permit, 0.25 s; the upload lane, 0.1 s or up to 0.5 s while it is paused), a plain sleep between looks (the
//! file slot 0.05 s, the global range slot 0.02 s, the playback lanes 0.02 s, the transfer permit 0.05 s, the background pause 0.1 s),
//! and a sleep for a known time (a FloodWait or network cooldown in steps of at most 1 s or 0.5 s, a paused download lane in steps of at
//! most 0.5 s, the spacing between requests). Recorded scenarios in `tools/parity/gen_governor_runtime_vectors.py` check the time each
//! slot took on the same clock.
//!
//! The governor's lock is a `std::sync::Mutex` never held across an await. The resource manager's stall probe, which the governor calls
//! under that lock, reads published values and takes no lock of its own.

use crate::resource_runtime::GovernorLink;
use ax_core::governor_policy::{Governor, PlaybackRangeLease, Spacing};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::Notify;

fn secs(s: f64) -> Duration {
    Duration::from_secs_f64(s.max(0.0))
}

pub struct GovernorRuntime {
    governor: Mutex<Governor>,
    /// Python's `_playback_cond`, `_rpc_cond` and `_upload_cond` in one: woken on every change a condition waiter could be waiting for.
    changed: Notify,
}

impl GovernorRuntime {
    pub fn new(governor: Governor) -> Arc<Self> {
        Arc::new(GovernorRuntime { governor: Mutex::new(governor), changed: Notify::new() })
    }

    /// Read or change the governor directly (FloodWaits, outcomes, limits, the snapshot). Wakes the condition waiters afterwards.
    pub fn with<R>(&self, f: impl FnOnce(&mut Governor) -> R) -> R {
        let out = f(&mut self.lock());
        self.changed.notify_waiters();
        out
    }

    fn lock(&self) -> MutexGuard<'_, Governor> {
        self.governor.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Looks until `ready` answers true, on every change and at least every `every`.
    async fn wait_condition(&self, every: impl Fn(&mut Governor) -> f64, mut ready: impl FnMut(&mut Governor) -> bool) {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let wait = {
                let mut g = self.lock();
                if ready(&mut g) {
                    return;
                }
                every(&mut g)
            };
            let _ = tokio::time::timeout(secs(wait), notified).await;
        }
    }

    /// Looks until `ready` answers true, sleeping `every` between looks.
    async fn poll(&self, every: f64, mut ready: impl FnMut(&mut Governor) -> bool) {
        while !ready(&mut self.lock()) {
            tokio::time::sleep(secs(every)).await;
        }
    }

    /// `wait_for_background_resume_async`.
    pub async fn wait_for_background_resume(&self) {
        self.poll(0.1, |g| !g.background_paused()).await;
    }

    /// `wait_for_playback_clear`: until playback no longer holds background traffic back (or its stream has stalled).
    pub async fn wait_for_playback_clear(&self) {
        self.wait_condition(|_| 0.25, |g| !g.playback_clear_must_wait()).await;
    }

    /// Sleeps out a Telegram-wide FloodWait or network cooldown in steps of at most `step` seconds, running `between` after each.
    async fn sleep_out_cooldown(&self, step: f64, between_playback_clear: bool) {
        loop {
            let remaining = self.lock().cooldown_remaining();
            if remaining <= 0.0 {
                return;
            }
            tokio::time::sleep(secs(remaining.min(step))).await;
            if between_playback_clear {
                self.wait_for_playback_clear().await;
            }
        }
    }

    async fn spacing(&self, spacing: Spacing) {
        let wait = self.lock().schedule(spacing);
        if wait > 0.0 {
            tokio::time::sleep(secs(wait)).await;
        }
    }

    /// `wait_download_lane_async`: until a FloodWait on this download lane is over.
    pub async fn wait_download_lane(&self, lane: &str) {
        loop {
            let remaining = self.lock().download_lane_wait_remaining(lane);
            if remaining <= 0.0 {
                return;
            }
            tokio::time::sleep(secs(remaining.min(0.5))).await;
        }
    }

    /// `telegram_rpc_slot`: the global API request gate. Background calls wait for playback to clear; playback calls use their own
    /// bounded lane. Both wait out a FloodWait or cooldown and keep the spacing between requests.
    pub async fn rpc_slot(self: &Arc<Self>, playback: bool) -> RpcSlot {
        if playback {
            self.sleep_out_cooldown(0.5, false).await;
            self.poll(0.02, |g| g.try_playback_rpc_permit()).await;
        } else {
            self.wait_for_playback_clear().await;
            self.sleep_out_cooldown(1.0, true).await;
            self.wait_condition(|_| 0.25, |g| g.try_rpc_permit()).await;
        }
        let slot = RpcSlot { runtime: self.clone(), playback };
        self.spacing(if playback { Spacing::PlaybackRpc } else { Spacing::Rpc }).await;
        self.lock().note_rpc_request();
        slot
    }

    /// `telegram_upload_slot`: the upload part lane; playback reduces it but never blocks it.
    pub async fn upload_slot(self: &Arc<Self>) -> UploadSlot {
        self.wait_condition(
            |g| {
                let paused = g.upload_pause_remaining();
                if paused > 0.0 {
                    paused.min(0.5)
                } else {
                    0.1
                }
            },
            |g| g.try_upload_permit(),
        )
        .await;
        UploadSlot { runtime: self.clone() }
    }

    /// `telegram_file_slot`: Telegram's per-DC file-operation quota.
    pub async fn file_slot(self: &Arc<Self>, file_size: Option<i64>, dc_id: Option<i64>, allow_during_playback: bool) -> FileSlot {
        loop {
            self.wait_for_background_resume().await;
            if !allow_during_playback {
                self.wait_for_playback_clear().await;
            }
            if let Some(key) = self.lock().try_file_operation_slot(file_size, dc_id, allow_during_playback) {
                return FileSlot { runtime: self.clone(), key };
            }
            tokio::time::sleep(secs(0.05)).await;
        }
    }

    /// `telegram_range_slot`: scans and previews into the shared byte budget. Only live-seek previews pass `allow_during_playback`;
    /// they still yield whenever a playback request is waiting.
    pub async fn range_slot(self: &Arc<Self>, file_size: Option<i64>, allow_during_playback: bool) -> RangeSlot {
        self.wait_for_background_resume().await;
        if !allow_during_playback {
            self.wait_for_playback_clear().await;
        }
        let mut size_class = None;
        self.poll(0.02, |g| {
            size_class = g.try_global_range_slot(file_size, false, allow_during_playback);
            size_class.is_some()
        })
        .await;
        let slot = RangeSlot { runtime: self.clone(), size_class: size_class.unwrap_or("large") };
        self.lock().count_range_slot();
        self.spacing(Spacing::Range).await;
        slot
    }

    /// `telegram_playback_range_slot`: a foreground media range. It announces itself first, so background ranges yield to it while
    /// it waits.
    pub async fn playback_range_slot(self: &Arc<Self>, deadline_seconds: Option<f64>) -> PlaybackRangeSlot {
        let started = self.lock().playback_range_begin();
        let mut pending = PendingPlaybackRange { runtime: self.clone(), admitted: false };
        self.sleep_out_cooldown(0.5, false).await;
        self.poll(0.02, |g| g.try_playback_range_permit()).await;
        let lease = self.lock().playback_range_admitted(started, deadline_seconds);
        pending.admitted = true;
        drop(pending);
        self.changed.notify_waiters();
        let slot = PlaybackRangeSlot { runtime: self.clone(), lease: Some(lease) };
        self.spacing(Spacing::PlaybackRange).await;
        slot
    }

    /// `telegram_fingerprint_slot`: small OSHASH reads, behind the background pause, playback and a FloodWait on their own lane.
    pub async fn fingerprint_slot(self: &Arc<Self>) -> FingerprintSlot {
        self.wait_for_background_resume().await;
        self.wait_for_playback_clear().await;
        loop {
            self.wait_download_lane("fingerprint").await;
            self.wait_condition(|_| 0.25, |g| g.try_fingerprint_permit()).await;
            let slot = FingerprintSlot { runtime: self.clone() };
            if self.lock().playback_clear_must_wait() {
                drop(slot);
                self.wait_for_playback_clear().await;
                continue;
            }
            return slot;
        }
    }

    /// `telegram_transfer_slot`: one of three Telegram transfer lanes, never starting a new unit over playback.
    pub async fn transfer_slot(self: &Arc<Self>) -> TransferSlot {
        self.wait_for_background_resume().await;
        self.wait_for_playback_clear().await;
        self.poll(0.05, |g| g.try_transfer_permit()).await;
        let mut slot = TransferSlot { runtime: self.clone(), active: false };
        self.wait_for_playback_clear().await;
        self.lock().transfer_slot_active(true);
        slot.active = true;
        slot
    }

    fn release(&self, f: impl FnOnce(&mut Governor)) {
        f(&mut self.lock());
        self.changed.notify_waiters();
    }
}

/// The resource manager tells the governor about pauses and playback through this, and every waiter here hears of it.
impl GovernorLink for GovernorRuntime {
    fn set_background_paused(&self, paused: bool) {
        self.with(|g| g.set_background_paused(paused));
    }
    fn set_playback_policy(&self, blocks_background: bool) {
        self.with(|g| g.set_playback_policy(blocks_background));
    }
    fn set_stall_probe(&self, probe: Arc<dyn Fn() -> bool + Send + Sync>) {
        self.lock().stall_probe = Some(probe);
    }
    fn playback_enter(&self) {
        self.with(|g| g.playback_enter());
    }
    fn playback_exit(&self) {
        self.with(|g| g.playback_exit());
    }
}

pub struct RpcSlot {
    runtime: Arc<GovernorRuntime>,
    playback: bool,
}

impl Drop for RpcSlot {
    fn drop(&mut self) {
        let playback = self.playback;
        self.runtime.release(|g| if playback { g.release_playback_rpc_permit() } else { g.release_rpc_permit() });
    }
}

pub struct UploadSlot {
    runtime: Arc<GovernorRuntime>,
}

impl Drop for UploadSlot {
    fn drop(&mut self) {
        self.runtime.release(|g| g.release_upload_permit());
    }
}

pub struct FileSlot {
    runtime: Arc<GovernorRuntime>,
    key: (i64, String),
}

impl Drop for FileSlot {
    fn drop(&mut self) {
        let key = self.key.clone();
        self.runtime.release(|g| g.release_file_operation_slot(&key));
    }
}

pub struct RangeSlot {
    runtime: Arc<GovernorRuntime>,
    size_class: &'static str,
}

impl Drop for RangeSlot {
    fn drop(&mut self) {
        let size_class = self.size_class;
        self.runtime.release(|g| {
            g.release_range_permit();
            g.release_global_range_slot(size_class);
        });
    }
}

/// A playback range between its announcement and its admission: dropped un-admitted (cancelled), it is abandoned.
struct PendingPlaybackRange {
    runtime: Arc<GovernorRuntime>,
    admitted: bool,
}

impl Drop for PendingPlaybackRange {
    fn drop(&mut self) {
        if !self.admitted {
            self.runtime.release(|g| g.playback_range_abandon());
        }
    }
}

pub struct PlaybackRangeSlot {
    runtime: Arc<GovernorRuntime>,
    lease: Option<PlaybackRangeLease>,
}

impl Drop for PlaybackRangeSlot {
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take() {
            self.runtime.release(|g| g.playback_range_exit(lease));
        }
    }
}

pub struct FingerprintSlot {
    runtime: Arc<GovernorRuntime>,
}

impl Drop for FingerprintSlot {
    fn drop(&mut self) {
        self.runtime.release(|g| g.release_fingerprint_permit());
    }
}

pub struct TransferSlot {
    runtime: Arc<GovernorRuntime>,
    active: bool,
}

impl Drop for TransferSlot {
    fn drop(&mut self) {
        let active = self.active;
        self.runtime.release(|g| {
            if active {
                g.transfer_slot_active(false);
            }
            g.release_transfer_permit();
        });
    }
}
