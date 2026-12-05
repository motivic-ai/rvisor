//! Per-sandbox control handle (`SandboxControl`) for lease renewals, terminate, snapshot, and resize.

use std::io;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use rvisor_protocol::{
    BlobId, ExitReason, ExitRecord, PROTOCOL_VERSION, RuntimeMaintenanceNotice,
    is_supported_version,
};
use rvisor_warden_control::{
    RuntimeControlMessage, RuntimeSnapshot, RuntimeSnapshotCommitted, RuntimeTerminate,
};

use crate::wire::write_warden_frame_with_version;

use super::{
    FENCE_NOTIFY_WRITE_TIMEOUT, RENEW_WRITE_TIMEOUT, RESIZE_WRITE_TIMEOUT,
    TERMINATE_HARD_KILL_SLACK, WARDEN_WRITE_TIMEOUT,
};

/// Result of routing a `TerminateRequest` to a sandbox's [`SandboxControl`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum TerminateDelivery {
    Delivered,
    AlreadyGone,
}

/// Result of routing a [`RuntimeMaintenanceNotice`] to a sandbox's [`SandboxControl`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum MaintenanceDelivery {
    Delivered,
    AlreadyGone,
    Failed,
}

#[derive(Copy, Clone, Debug)]
struct PendingLeaseRenew {
    /// Monotonic lease fence deadline, or `None` only when `Instant + duration` overflowed.
    deadline: Option<Instant>,
    /// Fallback duration in milliseconds used exclusively when `deadline` is `None`.
    fallback_ms: u64,
}

impl PendingLeaseRenew {
    fn remaining_ms(&self, now: Instant) -> u64 {
        match self.deadline {
            Some(dl) => {
                u64::try_from(dl.saturating_duration_since(now).as_millis()).unwrap_or(u64::MAX)
            }
            None => self.fallback_ms,
        }
    }
}

type SnapshotReply = Result<RuntimeSnapshotCommitted, String>;

#[derive(Default)]
struct SandboxControlInner {
    write_stream: Option<UnixStream>,
    pending_snapshot: Option<(u64, mpsc::SyncSender<SnapshotReply>)>,
    pending_terminate: Option<u32>,
    pending_renew: Option<PendingLeaseRenew>,
    terminate_deadline: Option<Instant>,
    terminated: bool,
    closed: bool,
    stop_manifest: Option<BlobId>,
    stop_publishing: bool,
    stop_voided: bool,
    exit_finalized: bool,
    exit_reason: Option<ExitReason>,
}

impl SandboxControlInner {
    /// Give up a committed stop whose exit is not recorded yet: that exit is terminal,
    /// also when the warden ended the stopped sandbox by itself and reports `Moved`.
    fn void_stop(&mut self) {
        if !self.exit_finalized {
            self.stop_voided |= self.stop_manifest.take().is_some();
        }
    }
}

/// Shared handle allowing `TerminateRequest`, `LeaseRenewResponse`, and
/// self-fencing handlers to signal a supervised warden concurrently without
/// blocking the worker's control-plane read loop.
pub struct SandboxControl {
    warden_protocol_version: AtomicU16,
    max_negotiable_version: AtomicU16,
    inner: Mutex<SandboxControlInner>,
    changed: Condvar,
    renew_acks: AtomicU64,
    maintenance_acks: AtomicU64,
    force_fence_killed: AtomicBool,
    ready: AtomicBool,
    guest_ready: AtomicBool,
    next_corr_id: AtomicU64,
    /// Latest pending non-zero `(rows, cols)` console resize packed as `(rows << 16) | cols`,
    /// or `0` when none is pending. Written lock-free from the console thread and flushed
    /// on the sandbox's own supervisor thread once the warden session negotiates >= v3.
    pending_resize: AtomicU32,
    in_flight_execs: AtomicUsize,
}

impl Default for SandboxControl {
    fn default() -> Self {
        Self::new_with_version(PROTOCOL_VERSION)
    }
}

impl SandboxControl {
    pub fn new() -> Self {
        Self::new_with_version(PROTOCOL_VERSION)
    }

    pub fn new_with_version(warden_protocol_version: u16) -> Self {
        Self {
            warden_protocol_version: AtomicU16::new(warden_protocol_version),
            max_negotiable_version: AtomicU16::new(warden_protocol_version),
            inner: Mutex::new(SandboxControlInner::default()),
            changed: Condvar::new(),
            renew_acks: AtomicU64::new(0),
            maintenance_acks: AtomicU64::new(0),
            force_fence_killed: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            guest_ready: AtomicBool::new(false),
            next_corr_id: AtomicU64::new(10),
            pending_resize: AtomicU32::new(0),
            in_flight_execs: AtomicUsize::new(0),
        }
    }

    pub fn with_stream(stream: UnixStream) -> Self {
        Self::with_stream_and_version(stream, PROTOCOL_VERSION)
    }

    pub fn with_stream_and_version(stream: UnixStream, warden_protocol_version: u16) -> Self {
        Self {
            warden_protocol_version: AtomicU16::new(warden_protocol_version),
            max_negotiable_version: AtomicU16::new(warden_protocol_version),
            inner: Mutex::new(SandboxControlInner {
                write_stream: Some(stream),
                ..SandboxControlInner::default()
            }),
            changed: Condvar::new(),
            renew_acks: AtomicU64::new(0),
            maintenance_acks: AtomicU64::new(0),
            force_fence_killed: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            guest_ready: AtomicBool::new(false),
            next_corr_id: AtomicU64::new(10),
            pending_resize: AtomicU32::new(0),
            in_flight_execs: AtomicUsize::new(0),
        }
    }

    /// Initiate `Hello` protocol-version negotiation on a warden control session
    /// (framed at [`PROTOCOL_VERSION`]).
    pub fn send_hello_negotiate(&self, max_version: u16) -> bool {
        let clamped_max = max_version.clamp(PROTOCOL_VERSION, PROTOCOL_VERSION);
        self.max_negotiable_version
            .store(clamped_max, Ordering::Release);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed || guard.terminated {
            return false;
        }
        let Some(ref mut stream) = guard.write_stream else {
            return false;
        };
        let _ = stream.set_write_timeout(Some(RENEW_WRITE_TIMEOUT));
        let corr = self.next_corr_id.fetch_add(1, Ordering::Relaxed);
        let msg = RuntimeControlMessage::Hello {
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: clamped_max,
        };
        write_warden_frame_with_version(stream, PROTOCOL_VERSION, &msg, corr).is_ok()
    }

    /// Apply a warden-confirmed negotiated protocol version received via `HelloAck`.
    pub fn apply_negotiated_version(&self, negotiated: u16) {
        let cap = self.max_negotiable_version.load(Ordering::Acquire);
        if is_supported_version(negotiated) && negotiated <= cap {
            self.warden_protocol_version
                .store(negotiated, Ordering::Release);
        }
    }

    /// Currently active warden control protocol version.
    pub fn protocol_version(&self) -> u16 {
        self.warden_protocol_version.load(Ordering::Acquire)
    }

    /// Attach the connected control socket write half and flush any queued
    /// termination or lease-renewal frame that arrived while starting.
    pub fn attach_stream(&self, mut stream: UnixStream) -> io::Result<()> {
        let ver = self.protocol_version();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(grace_ms) = guard.pending_terminate.take() {
            let msg = RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms });
            write_warden_frame_with_version(&mut stream, ver, &msg, 2)?;
        } else if let Some(pending) = guard.pending_renew.take() {
            let remaining_ms = pending.remaining_ms(Instant::now());
            if remaining_ms > 0 {
                let corr = self.next_corr_id.fetch_add(1, Ordering::Relaxed);
                let msg = RuntimeControlMessage::RenewLease {
                    lease_deadline_ms: remaining_ms,
                };
                write_warden_frame_with_version(&mut stream, ver, &msg, corr)?;
            }
        }
        guard.write_stream = Some(stream);
        Ok(())
    }

    /// Deliver `RuntimeControlMessage::Terminate` (or queue it if the warden is
    /// still starting) and arm the hard-kill grace deadline.
    pub fn request_terminate(&self, grace_ms: u32) -> TerminateDelivery {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.void_stop();
        self.changed.notify_all();
        if guard.closed || guard.exit_finalized {
            return TerminateDelivery::AlreadyGone;
        }
        self.terminate_locked(&mut guard, grace_ms)
    }

    fn terminate_locked(
        &self,
        guard: &mut SandboxControlInner,
        grace_ms: u32,
    ) -> TerminateDelivery {
        let ver = self.protocol_version();
        let grace =
            Duration::from_millis(u64::from(grace_ms)).saturating_add(TERMINATE_HARD_KILL_SLACK);
        if let Some(deadline) = Instant::now().checked_add(grace) {
            guard.terminate_deadline = Some(match guard.terminate_deadline {
                Some(existing) => existing.min(deadline),
                None => deadline,
            });
        }
        guard.terminated = true;
        self.changed.notify_all();

        if let Some(ref mut stream) = guard.write_stream {
            let _ = stream.set_write_timeout(Some(WARDEN_WRITE_TIMEOUT));
            let msg = RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms });
            match write_warden_frame_with_version(stream, ver, &msg, 2) {
                Ok(()) => TerminateDelivery::Delivered,
                Err(_) => {
                    guard.closed = true;
                    TerminateDelivery::AlreadyGone
                }
            }
        } else {
            guard.pending_terminate = Some(grace_ms);
            TerminateDelivery::Delivered
        }
    }

    /// Phase 1 of self-fencing (zero blocking I/O): atomically mark this sandbox
    /// as fence-killed and arm a zero-slack hard-kill deadline so its supervisor
    /// thread immediately `SIGKILL`s the warden in parallel with all other sandboxes.
    pub fn mark_force_fence_killed(&self) {
        self.force_fence_killed.store(true, Ordering::Release);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.void_stop();
        self.changed.notify_all();
        if guard.closed || guard.exit_finalized {
            return;
        }
        let now = Instant::now();
        guard.terminate_deadline = Some(match guard.terminate_deadline {
            Some(existing) => existing.min(now),
            None => now,
        });
        guard.terminated = true;
        guard.pending_renew = None;
        if guard.write_stream.is_none() {
            guard.pending_terminate = Some(0);
        }
    }

    /// Phase 2 of self-fencing: best-effort short-timeout `Terminate(grace_ms=0)`
    /// notification over the control socket (handles re-attached wardens where
    /// the worker does not own the child PID handle). Returns whether it was written.
    pub fn notify_fence_terminate(&self) -> bool {
        let ver = self.protocol_version();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return false;
        }
        let Some(ref mut stream) = guard.write_stream else {
            return false;
        };
        let _ = stream.set_write_timeout(Some(FENCE_NOTIFY_WRITE_TIMEOUT));
        let msg = RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 });
        write_warden_frame_with_version(stream, ver, &msg, 2).is_ok()
    }

    /// Convenience wrapper invoking both phases of self-fencing.
    pub fn force_fence_kill(&self) {
        self.mark_force_fence_killed();
        self.notify_fence_terminate();
    }

    /// Forward `RuntimeControlMessage::RenewLease` computing remaining monotonic
    /// milliseconds from `deadline` right before writing to the warden socket.
    pub fn send_renew_lease_deadline(&self, deadline: Option<Instant>, fallback_ms: u64) -> bool {
        let ver = self.protocol_version();
        let pending = PendingLeaseRenew {
            deadline,
            fallback_ms,
        };
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed || guard.terminated {
            return false;
        }
        if let Some(ref mut stream) = guard.write_stream {
            let remaining_ms = pending.remaining_ms(Instant::now());
            if remaining_ms == 0 {
                return false;
            }
            let _ = stream.set_write_timeout(Some(RENEW_WRITE_TIMEOUT));
            let corr = self.next_corr_id.fetch_add(1, Ordering::Relaxed);
            let msg = RuntimeControlMessage::RenewLease {
                lease_deadline_ms: remaining_ms,
            };
            write_warden_frame_with_version(stream, ver, &msg, corr).is_ok()
        } else {
            guard.pending_renew = Some(pending);
            true
        }
    }

    /// Deliver a graceful maintenance notice (`RuntimeControlMessage::NotifyMaintenance`)
    /// over the warden's control socket.
    pub fn notify_maintenance(&self, notice: RuntimeMaintenanceNotice) -> MaintenanceDelivery {
        if notice.validate().is_err() {
            return MaintenanceDelivery::Failed;
        }
        let ver = self.protocol_version();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed || guard.exit_finalized || guard.terminated {
            return MaintenanceDelivery::AlreadyGone;
        }
        let Some(ref mut stream) = guard.write_stream else {
            return MaintenanceDelivery::Failed;
        };
        let _ = stream.set_write_timeout(Some(WARDEN_WRITE_TIMEOUT));
        let corr = self.next_corr_id.fetch_add(1, Ordering::Relaxed);
        let msg = RuntimeControlMessage::NotifyMaintenance(notice);
        match write_warden_frame_with_version(stream, ver, &msg, corr) {
            Ok(()) => MaintenanceDelivery::Delivered,
            Err(_) => MaintenanceDelivery::Failed,
        }
    }

    /// Record the latest non-zero console window size for delivery to the warden on
    /// its supervisor thread. Lock-free and non-blocking so the console event loop
    /// never stalls on a busy or closed warden control socket.
    pub fn notify_console_resize(&self, rows: u16, cols: u16) {
        if rows == 0 || cols == 0 {
            return;
        }
        let packed = (u32::from(rows) << 16) | u32::from(cols);
        self.pending_resize.store(packed, Ordering::Release);
    }

    /// Deliver any pending console resize to the warden.
    pub fn flush_pending_resize(&self) -> bool {
        let ver = self.protocol_version();
        let packed = self.pending_resize.swap(0, Ordering::AcqRel);
        if packed == 0 {
            return false;
        }
        let rows = (packed >> 16) as u16;
        let cols = (packed & 0xffff) as u16;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed || guard.terminated {
            return false;
        }
        let Some(ref mut stream) = guard.write_stream else {
            return false;
        };
        let _ = stream.set_write_timeout(Some(RESIZE_WRITE_TIMEOUT));
        let corr = self.next_corr_id.fetch_add(1, Ordering::Relaxed);
        let msg = RuntimeControlMessage::ConsoleResize { rows, cols };
        write_warden_frame_with_version(stream, ver, &msg, corr).is_ok()
    }

    /// Detach the current control socket write half without closing the control
    /// handle (used before retrying a failed GPU warden launch).
    pub(crate) fn detach_stream(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.write_stream = None;
    }

    pub fn mark_closed(&self) {
        self.pending_resize.store(0, Ordering::Release);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        guard.write_stream = None;
        guard.pending_snapshot = None;
        self.changed.notify_all();
    }

    /// A `Stop`/`Move` snapshot committed: attach `manifest` to the sandbox's coming exit,
    /// which is then recorded as [`ExitReason::Moved`] (the job continues from the
    /// manifest), and hold that record back until [`Self::finish_stop`]. The warden ends a
    /// stopped sandbox by itself after its hold, which can be before the commit is published.
    /// Returns `false`, changing nothing, if the sandbox is already being terminated
    /// or is gone: that exit is someone else's and must not be rewritten.
    pub fn begin_stop(&self, manifest: BlobId) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed || guard.terminated {
            return false;
        }
        guard.stop_manifest = Some(manifest);
        guard.stop_publishing = true;
        true
    }

    /// The commit of a stop begun with [`Self::begin_stop`] is published: let its exit be
    /// recorded, and kill the sandbox (grace 0) unless the warden has already ended it.
    /// Returns `false` if a terminate or a fence took the exit meanwhile.
    pub fn finish_stop(&self) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.stop_publishing = false;
        self.changed.notify_all();
        if guard.stop_manifest.is_none() {
            return false;
        }
        if !guard.closed {
            self.terminate_locked(&mut guard, 0);
        }
        true
    }

    /// Wait while a committed stop is being published, so its exit is not recorded first.
    /// A terminate or a fence that takes the exit ends the wait.
    pub(crate) fn wait_stop_published(&self) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = self
            .changed
            .wait_while(guard, |g| g.stop_publishing && g.stop_manifest.is_some())
            .unwrap_or_else(|e| e.into_inner());
    }

    /// Give up on a stop whose exit did not arrive in time: unless the exit is
    /// already being recorded, drop the `Moved` rewrite so the late exit is terminal.
    /// Returns the exit reason if it was already being recorded.
    pub fn abandon_stop(&self, finish_wait: Duration) -> Option<ExitReason> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.exit_finalized {
            guard.void_stop();
            return None;
        }
        let (guard, _) = self
            .changed
            .wait_timeout_while(guard, finish_wait, |g| g.exit_reason.is_none())
            .unwrap_or_else(|e| e.into_inner());
        guard.exit_reason
    }

    /// Apply the snapshot-stop rewrite to the final exit record, returning the
    /// committed stop/move snapshot manifest when this exit is rewritten to (or
    /// already is) [`ExitReason::Moved`] with a non-zero manifest attached.
    pub(crate) fn finalize_exit(&self, record: &mut ExitRecord) -> Option<BlobId> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.exit_finalized = true;
        if let Some(manifest) = guard.stop_manifest
            && matches!(
                record.reason,
                ExitReason::Killed | ExitReason::Signaled | ExitReason::Moved
            )
        {
            record.reason = ExitReason::Moved;
            return (!manifest.is_zero()).then_some(manifest);
        }
        if guard.stop_voided && record.reason == ExitReason::Moved {
            record.reason = ExitReason::Killed;
        }
        None
    }

    pub(crate) fn mark_exited(&self, reason: ExitReason) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.exit_reason = Some(reason);
        self.changed.notify_all();
    }

    /// Wait up to `timeout` for the supervisor to record this sandbox's exit.
    pub fn wait_exited(&self, timeout: Duration) -> Option<ExitReason> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = self
            .changed
            .wait_timeout_while(guard, timeout, |g| g.exit_reason.is_none())
            .unwrap_or_else(|e| e.into_inner());
        guard.exit_reason
    }

    pub(crate) fn can_exec(&self) -> bool {
        self.ready.load(Ordering::Acquire) && self.is_alive()
    }

    pub(crate) fn in_flight_execs(&self) -> &AtomicUsize {
        &self.in_flight_execs
    }

    /// Record that the warden reported (or was re-attached in) `Running`.
    pub fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
    }

    /// Record that the guest inside the sandbox signaled readiness (`GuestReady`).
    pub fn mark_guest_ready(&self) {
        self.guest_ready.store(true, Ordering::Release);
    }

    /// Whether the guest has signaled `GuestReady` on this control session.
    pub fn is_guest_ready(&self) -> bool {
        self.guest_ready.load(Ordering::Acquire)
    }

    /// Ask the running warden for a live snapshot and wait up to `timeout` for the
    /// committed manifest. Runs on the caller's thread; the reply is routed here by
    /// the sandbox's supervisor thread, which owns the read half.
    pub fn request_snapshot(
        &self,
        request: RuntimeSnapshot,
        timeout: Duration,
    ) -> Result<RuntimeSnapshotCommitted, String> {
        let ver = self.protocol_version();
        let corr = self.next_corr_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let (mut guard, _) = self
                .changed
                .wait_timeout_while(guard, timeout, |g| {
                    g.pending_snapshot.is_some() && !g.closed && !g.terminated
                })
                .unwrap_or_else(|e| e.into_inner());
            if guard.closed || guard.terminated || !self.ready.load(Ordering::Acquire) {
                return Err("sandbox is not running".into());
            }
            if guard.pending_snapshot.is_some() {
                return Err("timed out waiting for the snapshot already in flight".into());
            }
            let Some(ref mut stream) = guard.write_stream else {
                return Err("warden control stream is not attached".into());
            };
            let _ = stream.set_write_timeout(Some(WARDEN_WRITE_TIMEOUT));
            write_warden_frame_with_version(
                stream,
                ver,
                &RuntimeControlMessage::Snapshot(request),
                corr,
            )
            .map_err(|err| format!("failed to send Snapshot to warden: {err}"))?;
            guard.pending_snapshot = Some((corr, tx));
        }
        match rx.recv_timeout(timeout) {
            Ok(reply) => reply,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if guard
                    .pending_snapshot
                    .as_ref()
                    .is_some_and(|(c, _)| *c == corr)
                {
                    guard.pending_snapshot = None;
                    self.changed.notify_all();
                }
                Err(format!("warden snapshot timed out after {timeout:?}"))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("sandbox exited while snapshot was in flight".into())
            }
        }
    }

    /// Deliver a warden reply to the in-flight snapshot with `correlation_id`.
    /// Returns `false` if no snapshot was waiting on it.
    pub(super) fn complete_snapshot(&self, correlation_id: u64, reply: SnapshotReply) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match guard.pending_snapshot.take() {
            Some((corr, tx)) if corr == correlation_id => {
                let _ = tx.send(reply);
                self.changed.notify_all();
                true
            }
            other => {
                guard.pending_snapshot = other;
                false
            }
        }
    }

    pub fn is_alive(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        !guard.closed && !guard.terminated
    }

    pub fn record_renew_ack(&self) {
        self.renew_acks.fetch_add(1, Ordering::Relaxed);
    }

    pub fn renew_acks(&self) -> u64 {
        self.renew_acks.load(Ordering::Relaxed)
    }

    pub fn note_maintenance_ack(&self) {
        self.maintenance_acks.fetch_add(1, Ordering::Relaxed);
    }

    pub fn maintenance_acks(&self) -> u64 {
        self.maintenance_acks.load(Ordering::Relaxed)
    }

    pub fn was_force_fence_killed(&self) -> bool {
        self.force_fence_killed.load(Ordering::Acquire)
    }

    pub fn terminate_deadline(&self) -> Option<Instant> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .terminate_deadline
    }

    pub fn was_terminated(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .terminated
    }
}
