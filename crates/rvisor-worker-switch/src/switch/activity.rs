//! Lock-free per-sandbox dataplane activity counters and telemetry handles.
//!
//! Each registered [`super::state::LocalSandbox`] owns an `Arc<SandboxActivityCounters>` updated
//! inline on the switch dataplane hot path (under the existing `Switch::state` lock, with zero
//! extra lock acquisitions). Callers such as `rvisor-worker` telemetry heartbeats can hold a
//! [`SandboxActivityHandle`] and poll `last_active_ms`, `idle_ms`, `tx_frames`, and `rx_frames`
//! completely lock-free without ever contending on `Switch::state`.
//!
//! # Activity Accounting Rules
//!
//! - **TX** is recorded only for valid, non-control-prefix, non-lease-fenced, non-rate-limited
//!   frames emitted by a registered sandbox.
//! - **RX** is recorded only for authenticated, tenant/mesh-authorized, non-stale-epoch,
//!   non-lease-fenced, non-rate-limited user traffic delivered to a registered sandbox (local
//!   sandbox-to-sandbox forwarding, tunnel data / edge-ingress / dedicated-ingress / egress-return
//!   delivery, `deliver_egress_return`, and non-control buffered move-in frames).
//! - **`TunnelFlags::CONTROL_ENDPOINT` frames do NOT count as user activity** so control-plane
//!   health/management probes cannot reset a sandbox's idle timer.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use rvisor_protocol::JobId;

use super::Switch;

/// Point-in-time dataplane activity snapshot for one registered sandbox.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SandboxActivity {
    /// Sandbox job identifier.
    pub job_id: JobId,
    /// Monotonic switch-clock timestamp (ms) of registration or last accepted TX/RX activity.
    pub last_active_ms: u64,
    /// Total accepted TX frames sent by this sandbox on this switch registration.
    pub tx_frames: u64,
    /// Total accepted user RX frames delivered to this sandbox on this switch registration.
    pub rx_frames: u64,
}

/// Internal lock-free atomic activity counters shared between `LocalSandbox` and any
/// [`SandboxActivityHandle`] held by telemetry callers.
#[derive(Debug)]
pub(super) struct SandboxActivityCounters {
    last_active_ms: AtomicU64,
    tx_frames: AtomicU64,
    rx_frames: AtomicU64,
    registered: AtomicBool,
}

impl SandboxActivityCounters {
    /// Create counters initialized at `registered_at_ms` with zero frames and `registered = true`.
    #[inline]
    pub(super) fn new(registered_at_ms: u64) -> Self {
        Self {
            last_active_ms: AtomicU64::new(registered_at_ms),
            tx_frames: AtomicU64::new(0),
            rx_frames: AtomicU64::new(0),
            registered: AtomicBool::new(true),
        }
    }

    #[inline]
    fn bump_last_active(&self, now_ms: u64) {
        // Avoid dirtying the cache line on every packet within the same millisecond; when the
        // clock advances, use `fetch_max` so monotonic progression holds even if an uplink thread
        // calls `deliver_egress_return` concurrently with dataplane TX/RX.
        if self.last_active_ms.load(Ordering::Relaxed) < now_ms {
            self.last_active_ms.fetch_max(now_ms, Ordering::Relaxed);
        }
    }

    /// Record `frames` accepted TX frames at switch-clock timestamp `now_ms`.
    #[inline]
    pub(super) fn record_tx(&self, now_ms: u64, frames: u64) {
        self.bump_last_active(now_ms);
        self.tx_frames.fetch_add(frames, Ordering::Relaxed);
    }

    /// Record `frames` accepted user RX frames at switch-clock timestamp `now_ms`.
    #[inline]
    pub(super) fn record_rx(&self, now_ms: u64, frames: u64) {
        self.bump_last_active(now_ms);
        self.rx_frames.fetch_add(frames, Ordering::Relaxed);
    }

    /// Mark this sandbox registration as removed (unregistered or moved out) so any held
    /// [`SandboxActivityHandle`] can observe that the sandbox is no longer active here.
    #[inline]
    pub(super) fn mark_unregistered(&self) {
        self.registered.store(false, Ordering::Release);
    }
}

/// Lock-free telemetry handle to a sandbox's dataplane activity counters.
///
/// Obtained via [`Switch::sandbox_activity_handle`]. Reading any method on this handle performs
/// only atomic loads and never acquires `Switch::state`.
#[derive(Clone, Debug)]
pub struct SandboxActivityHandle {
    job_id: JobId,
    counters: Arc<SandboxActivityCounters>,
}

impl SandboxActivityHandle {
    pub(super) fn new(job_id: JobId, counters: Arc<SandboxActivityCounters>) -> Self {
        Self { job_id, counters }
    }

    /// Sandbox job identifier for this handle.
    #[inline]
    pub fn job_id(&self) -> JobId {
        self.job_id
    }

    /// Monotonic switch-clock timestamp (ms) of registration or last accepted TX/RX activity.
    #[inline]
    pub fn last_active_ms(&self) -> u64 {
        self.counters.last_active_ms.load(Ordering::Relaxed)
    }

    /// Elapsed milliseconds since `last_active_ms`, saturating at `0`.
    #[inline]
    pub fn idle_ms(&self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(self.last_active_ms())
    }

    /// Total accepted TX frames sent by this sandbox on this switch registration.
    #[inline]
    pub fn tx_frames(&self) -> u64 {
        self.counters.tx_frames.load(Ordering::Relaxed)
    }

    /// Total accepted user RX frames delivered to this sandbox on this switch registration.
    #[inline]
    pub fn rx_frames(&self) -> u64 {
        self.counters.rx_frames.load(Ordering::Relaxed)
    }

    /// Whether this sandbox registration is still present on the switch.
    #[inline]
    pub fn is_registered(&self) -> bool {
        self.counters.registered.load(Ordering::Acquire)
    }

    /// Capture a point-in-time [`SandboxActivity`] snapshot without acquiring any switch lock.
    #[inline]
    pub fn snapshot(&self) -> SandboxActivity {
        SandboxActivity {
            job_id: self.job_id,
            last_active_ms: self.last_active_ms(),
            tx_frames: self.tx_frames(),
            rx_frames: self.rx_frames(),
        }
    }
}

impl Switch {
    /// Current monotonic switch-clock timestamp (ms) used for activity tracking.
    pub fn activity_clock_now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    /// Obtain a lock-free [`SandboxActivityHandle`] for a currently registered local sandbox.
    pub fn sandbox_activity_handle(&self, job_id: JobId) -> Option<SandboxActivityHandle> {
        let st = self.state.lock().unwrap();
        let sb = st.sandboxes.get(&job_id)?;
        Some(SandboxActivityHandle::new(job_id, Arc::clone(&sb.activity)))
    }

    /// Return a point-in-time [`SandboxActivity`] snapshot for a currently registered local
    /// sandbox, or `None` if it is not registered.
    pub fn sandbox_activity(&self, job_id: JobId) -> Option<SandboxActivity> {
        let st = self.state.lock().unwrap();
        let sb = st.sandboxes.get(&job_id)?;
        Some(SandboxActivity {
            job_id,
            last_active_ms: sb.activity.last_active_ms.load(Ordering::Relaxed),
            tx_frames: sb.activity.tx_frames.load(Ordering::Relaxed),
            rx_frames: sb.activity.rx_frames.load(Ordering::Relaxed),
        })
    }

    /// Return `last_active_ms` for a currently registered local sandbox, or `None` if absent.
    pub fn sandbox_last_active_ms(&self, job_id: JobId) -> Option<u64> {
        let st = self.state.lock().unwrap();
        let sb = st.sandboxes.get(&job_id)?;
        Some(sb.activity.last_active_ms.load(Ordering::Relaxed))
    }

    /// Return elapsed idle milliseconds for a currently registered local sandbox on this switch's
    /// clock, or `None` if absent.
    pub fn sandbox_idle_ms(&self, job_id: JobId) -> Option<u64> {
        let last_active = self.sandbox_last_active_ms(job_id)?;
        Some(self.clock.now_ms().saturating_sub(last_active))
    }

    /// Return point-in-time [`SandboxActivity`] snapshots for every currently registered local
    /// sandbox, sorted deterministically by `(job_id.shard, job_id.sequence)`.
    pub fn sandbox_activity_snapshot(&self) -> Vec<SandboxActivity> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<SandboxActivity> = st
            .sandboxes
            .values()
            .map(|sb| SandboxActivity {
                job_id: sb.job_id,
                last_active_ms: sb.activity.last_active_ms.load(Ordering::Relaxed),
                tx_frames: sb.activity.tx_frames.load(Ordering::Relaxed),
                rx_frames: sb.activity.rx_frames.load(Ordering::Relaxed),
            })
            .collect();
        out.sort_by_key(|a| (a.job_id.shard, a.job_id.sequence));
        out
    }
}

#[cfg(test)]
#[path = "activity_test.rs"]
mod tests;
