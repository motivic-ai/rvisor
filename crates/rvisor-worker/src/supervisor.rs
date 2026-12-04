#![forbid(unsafe_code)]

//! Per-sandbox `rvisor-warden` process supervision, Unix control-socket
//! management, and restart re-attach recovery.

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobClass, ColdBootOptions, ColdBootSpec, format_key, hash_index};
use rvisor_protocol::{
    BlobId, CONSOLE_PROTOCOL_VERSION, DEFAULT_FRAME_VERSION, ExitReason, ExitRecord, JobRuntime,
    MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION, RECORD_VERSION, ReadyOutcome, SpawnItem,
    SpawnReadyEvent, SpawnSource, WorkerId, WorkerMessage, is_supported_version,
};
use rvisor_warden_control::{
    WardenControlMessage, WardenSnapshot, WardenSnapshotCommitted, WardenStartColdBoot,
    WardenStartFromManifest, WardenStatus, WardenTerminate,
};

use crate::console::{self, Console};
use crate::hooks::{JobSpawnContext, current_process_uid};
use crate::journal::{ActiveSandboxRecord, now_unix_ms, read_exit_journal};

fn exit_record_matches_active(rec: &ExitRecord, active: &ActiveSandboxRecord) -> bool {
    rec.job_id == active.job_id && rec.attempt == active.attempt && rec.epoch == active.epoch
}

fn read_exit_journal_for_active(active: &ActiveSandboxRecord) -> Option<ExitRecord> {
    let rec = read_exit_journal(&active.exit_journal_path)?;
    if exit_record_matches_active(&rec, active) {
        Some(rec)
    } else {
        eprintln!(
            "rvisor-worker: ignoring mismatched exit journal at {} (expected {}/{:?}/{:?}, found {}/{:?}/{:?})",
            active.exit_journal_path.display(),
            active.job_id,
            active.attempt,
            active.epoch,
            rec.job_id,
            rec.attempt,
            rec.epoch
        );
        None
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn process_start_ticks(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat.rfind(')')?;
    let mut fields = stat.get(rparen + 1..)?.split_whitespace();
    let state = fields.next()?;
    if matches!(state, "Z" | "X" | "x") {
        return None;
    }
    // Field 3 is `state` (already consumed); field 22 (`starttime`) is 19 fields later.
    fields.nth(18)?.parse::<u64>().ok()
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn process_start_ticks(_pid: u32) -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
fn peer_pid_of_unix_stream(stream: &UnixStream) -> u32 {
    rustix::net::sockopt::socket_peercred(stream)
        .ok()
        .and_then(|cred| u32::try_from(cred.pid.as_raw_nonzero().get()).ok())
        .unwrap_or(0)
}

#[cfg(not(target_os = "linux"))]
fn peer_pid_of_unix_stream(_stream: &UnixStream) -> u32 {
    0
}

#[cfg(target_os = "linux")]
fn kill_verified_process(pid: u32, expected_start_ticks: u64) {
    if pid == 0 || pid == std::process::id() {
        return;
    }
    let Some(observed_ticks) = process_start_ticks(pid) else {
        return;
    };
    if expected_start_ticks != 0 && observed_ticks != expected_start_ticks {
        return;
    }
    let Some(raw_pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return;
    };
    let _ = rustix::process::kill_process(raw_pid, rustix::process::Signal::KILL);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match process_start_ticks(pid) {
            None => return,
            Some(ticks) if ticks != observed_ticks => return,
            Some(_) => thread::sleep(Duration::from_millis(10)),
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn kill_verified_process(_pid: u32, _expected_start_ticks: u64) {}

fn ensure_unresponsive_process_terminated(active: &ActiveSandboxRecord, connected_peer_pid: u32) {
    if active.process_pid != 0 {
        kill_verified_process(active.process_pid, active.process_start_ticks);
    }
    if connected_peer_pid != 0 && connected_peer_pid != active.process_pid {
        kill_verified_process(connected_peer_pid, 0);
    }
}
use crate::net;
use crate::pool::PrestartedWarden;
use crate::stage_trace;
use crate::wire::{FrameRead, FrameWriter, WardenFrameReader, write_warden_frame_with_version};
use crate::worker::WorkerShared;

const WARDEN_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const WARDEN_WRITE_TIMEOUT: Duration = Duration::from_millis(500);
const FENCE_NOTIFY_WRITE_TIMEOUT: Duration = Duration::from_millis(25);
const RENEW_WRITE_TIMEOUT: Duration = Duration::from_millis(100);
const RESIZE_WRITE_TIMEOUT: Duration = Duration::from_millis(100);
const REATTACH_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const EXITED_FOLLOWUP_TIMEOUT: Duration = Duration::from_millis(200);
pub(crate) const EXIT_JOURNAL_GRACE_WAIT: Duration = Duration::from_millis(200);
const EXIT_JOURNAL_POLL_STEP: Duration = Duration::from_millis(10);
const MONITOR_IDLE_POLL: Duration = Duration::from_millis(25);
const MONITOR_TERMINATING_POLL: Duration = Duration::from_millis(20);
const CREATE_DEADLINE_PASSED: &str = "warden did not become ready before the create deadline";
const CHILD_EXIT_GRACE_AFTER_MSG: Duration = Duration::from_millis(500);
const TERMINATE_HARD_KILL_SLACK: Duration = Duration::from_millis(100);
/// `rvisor-warden`'s code for a spec it cannot load.
const SPEC_LOAD_FAILED: i32 = -10;
const BARE_GROUP_KILL_WAIT: Duration = Duration::from_millis(100);
/// Maximum encoded byte length accepted when the worker reads a cold-boot spec index blob
/// for job options (such as `net_policy`).
///
/// Every bounded field of a cold-boot spec with its single image ref sums to well under
/// 1 MiB (~136 KiB across the envelope header, ref, `cwd`, `user`, `net_policy`, and up to
/// 16 `volume_mounts`), and the API's 64 KiB inline `argv`/`env` cap keeps API-built specs
/// well under this limit too. Because `rvisor-blob` leaves `argv`/`env` unbounded, a
/// pre-stored spec whose `argv`/`env` pushes the blob past 1 MiB is refused by the worker.
pub const MAX_COLD_BOOT_SPEC_BYTES: u64 = 1024 * 1024;

/// Result of routing a `TerminateRequest` to a sandbox's [`SandboxControl`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum TerminateDelivery {
    Delivered,
    AlreadyGone,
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

type SnapshotReply = Result<WardenSnapshotCommitted, String>;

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
    force_fence_killed: AtomicBool,
    ready: AtomicBool,
    next_corr_id: AtomicU64,
    /// Latest pending non-zero `(rows, cols)` console resize packed as `(rows << 16) | cols`,
    /// or `0` when none is pending. Written lock-free from the console thread and flushed
    /// on the sandbox's own supervisor thread once the warden session negotiates >= v3.
    pending_resize: AtomicU32,
    in_flight_execs: AtomicUsize,
}

impl Default for SandboxControl {
    fn default() -> Self {
        Self::new_with_version(DEFAULT_FRAME_VERSION)
    }
}

impl SandboxControl {
    pub fn new() -> Self {
        Self::new_with_version(DEFAULT_FRAME_VERSION)
    }

    pub fn new_with_version(warden_protocol_version: u16) -> Self {
        Self {
            warden_protocol_version: AtomicU16::new(warden_protocol_version),
            max_negotiable_version: AtomicU16::new(warden_protocol_version),
            inner: Mutex::new(SandboxControlInner::default()),
            changed: Condvar::new(),
            renew_acks: AtomicU64::new(0),
            force_fence_killed: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            next_corr_id: AtomicU64::new(10),
            pending_resize: AtomicU32::new(0),
            in_flight_execs: AtomicUsize::new(0),
        }
    }

    pub fn with_stream(stream: UnixStream) -> Self {
        Self::with_stream_and_version(stream, DEFAULT_FRAME_VERSION)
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
            force_fence_killed: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            next_corr_id: AtomicU64::new(10),
            pending_resize: AtomicU32::new(0),
            in_flight_execs: AtomicUsize::new(0),
        }
    }

    /// Initiate `Hello` protocol-version negotiation on a warden control session
    /// (framed at [`MIN_SUPPORTED_PROTOCOL_VERSION`]).
    pub fn send_hello_negotiate(&self, max_version: u16) -> bool {
        let clamped_max = max_version.clamp(MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION);
        self.max_negotiable_version
            .store(clamped_max, Ordering::Release);
        if clamped_max < 2 {
            return false;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed || guard.terminated {
            return false;
        }
        let Some(ref mut stream) = guard.write_stream else {
            return false;
        };
        let _ = stream.set_write_timeout(Some(RENEW_WRITE_TIMEOUT));
        let corr = self.next_corr_id.fetch_add(1, Ordering::Relaxed);
        let msg = WardenControlMessage::Hello {
            min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
            max_protocol_version: clamped_max,
        };
        write_warden_frame_with_version(stream, MIN_SUPPORTED_PROTOCOL_VERSION, &msg, corr).is_ok()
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
            let msg = WardenControlMessage::Terminate(WardenTerminate { grace_ms });
            write_warden_frame_with_version(&mut stream, ver, &msg, 2)?;
        } else if ver >= 2
            && let Some(pending) = guard.pending_renew.take()
        {
            let remaining_ms = pending.remaining_ms(Instant::now());
            if remaining_ms > 0 {
                let corr = self.next_corr_id.fetch_add(1, Ordering::Relaxed);
                let msg = WardenControlMessage::RenewLease {
                    lease_deadline_ms: remaining_ms,
                };
                write_warden_frame_with_version(&mut stream, ver, &msg, corr)?;
            }
        }
        guard.write_stream = Some(stream);
        Ok(())
    }

    /// Deliver `WardenControlMessage::Terminate` (or queue it if the warden is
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
            let msg = WardenControlMessage::Terminate(WardenTerminate { grace_ms });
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
        let msg = WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 });
        write_warden_frame_with_version(stream, ver, &msg, 2).is_ok()
    }

    /// Convenience wrapper invoking both phases of self-fencing.
    pub fn force_fence_kill(&self) {
        self.mark_force_fence_killed();
        self.notify_fence_terminate();
    }

    /// Forward `WardenControlMessage::RenewLease` computing remaining monotonic
    /// milliseconds from `deadline` right before writing to the warden socket.
    /// Never emits v2 frames on v1 sessions.
    pub fn send_renew_lease_deadline(&self, deadline: Option<Instant>, fallback_ms: u64) -> bool {
        let ver = self.protocol_version();
        if ver < 2 {
            return false;
        }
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
            let msg = WardenControlMessage::RenewLease {
                lease_deadline_ms: remaining_ms,
            };
            write_warden_frame_with_version(stream, ver, &msg, corr).is_ok()
        } else {
            guard.pending_renew = Some(pending);
            true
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

    /// Deliver any pending console resize to the warden once the control session
    /// has negotiated wire protocol >= [`CONSOLE_PROTOCOL_VERSION`].
    pub fn flush_pending_resize(&self) -> bool {
        let ver = self.protocol_version();
        if ver < CONSOLE_PROTOCOL_VERSION {
            return false;
        }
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
        let msg = WardenControlMessage::ConsoleResize { rows, cols };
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

    /// Ask the running warden for a live snapshot and wait up to `timeout` for the
    /// committed manifest. Runs on the caller's thread; the reply is routed here by
    /// the sandbox's supervisor thread, which owns the read half.
    pub fn request_snapshot(
        &self,
        request: WardenSnapshot,
        timeout: Duration,
    ) -> Result<WardenSnapshotCommitted, String> {
        let ver = self.protocol_version();
        if ver < 2 {
            return Err("warden control session is wire v1; live snapshot needs v2".into());
        }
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
                &WardenControlMessage::Snapshot(request),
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
    fn complete_snapshot(&self, correlation_id: u64, reply: SnapshotReply) -> bool {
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

/// Live warden recovered across a worker process restart.
pub struct ReattachedWarden {
    pub record: ActiveSandboxRecord,
    pub read_stream: UnixStream,
    pub reader: WardenFrameReader,
    pub control: Arc<SandboxControl>,
}

/// Outcome of probing a previously active sandbox during worker startup recovery.
pub enum RecoveryOutcome {
    StillAlive(ReattachedWarden),
    RecoveredExit {
        record: ExitRecord,
        consume_exit_journal: bool,
    },
}

/// Inspect a persisted active sandbox after a worker restart.
///
/// Prefers any atomic warden exit journal already written while the worker was
/// down; otherwise probes the warden's listening Unix control socket with
/// `QueryStatus` and either re-attaches (`Running`), terminates/cleans up an
/// unstarted `Idle` warden, reads the follow-up `Exited(ExitRecord)` frame /
/// exit journal on `Exited`, or synthesizes a terminal failure/kill `ExitRecord`.
pub fn probe_and_reattach(active: &ActiveSandboxRecord) -> RecoveryOutcome {
    probe_and_reattach_with_version(active, DEFAULT_FRAME_VERSION)
}

/// Inspect a persisted active sandbox after a worker restart using an explicit
/// negotiated warden control-socket protocol version (`N` or `N - 1`).
pub fn probe_and_reattach_with_version(
    active: &ActiveSandboxRecord,
    warden_protocol_version: u16,
) -> RecoveryOutcome {
    if let Some(rec) = read_exit_journal_for_active(active) {
        return RecoveryOutcome::RecoveredExit {
            record: rec,
            consume_exit_journal: true,
        };
    }

    let mut saw_socket_eof = false;
    let mut connected_peer_pid = 0u32;
    if let Ok(mut stream) = UnixStream::connect(&active.control_socket_path) {
        connected_peer_pid = peer_pid_of_unix_stream(&stream);
        let _ = stream.set_read_timeout(Some(REATTACH_PROBE_TIMEOUT));
        let _ = stream.set_write_timeout(Some(REATTACH_PROBE_TIMEOUT));
        let mut reader = WardenFrameReader::new();
        if write_warden_frame_with_version(
            &mut stream,
            warden_protocol_version,
            &WardenControlMessage::QueryStatus,
            1,
        )
        .is_ok()
        {
            let probe_deadline = Instant::now() + REATTACH_PROBE_TIMEOUT;
            loop {
                let rem = probe_deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let _ = stream.set_read_timeout(Some(rem));
                match reader.read_next(&mut stream) {
                    Ok(FrameRead::Frame(_, WardenControlMessage::GuestReady)) => continue,
                    Ok(FrameRead::Frame(
                        _,
                        WardenControlMessage::Status(WardenStatus::Running),
                    )) => {
                        if let Ok(write_stream) = stream.try_clone() {
                            let _ = write_stream.set_write_timeout(Some(WARDEN_WRITE_TIMEOUT));
                            let control = Arc::new(SandboxControl::with_stream_and_version(
                                write_stream,
                                warden_protocol_version,
                            ));
                            control.mark_ready();
                            let mut record = active.clone();
                            if record.process_pid == 0 && connected_peer_pid != 0 {
                                record.process_pid = connected_peer_pid;
                                record.process_start_ticks =
                                    process_start_ticks(connected_peer_pid).unwrap_or(0);
                            }
                            return RecoveryOutcome::StillAlive(ReattachedWarden {
                                record,
                                read_stream: stream,
                                reader,
                                control,
                            });
                        }
                        break;
                    }
                    Ok(FrameRead::Frame(_, WardenControlMessage::Status(WardenStatus::Idle))) => {
                        // A warden reporting `Idle` either never started or reset to `Idle`
                        // after a failed cold boot. Never mark it `Running`; ask it to
                        // terminate cleanly and recover any exit record or synthesize `Failed`.
                        let _ = write_warden_frame_with_version(
                            &mut stream,
                            warden_protocol_version,
                            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
                            2,
                        );
                        if let Some(rec) = try_read_followup_exited_for_active(
                            &mut stream,
                            &mut reader,
                            active,
                            EXITED_FOLLOWUP_TIMEOUT,
                        ) {
                            return RecoveryOutcome::RecoveredExit {
                                record: rec,
                                consume_exit_journal: true,
                            };
                        }
                        if let Some(rec) =
                            wait_for_exit_journal_for_active(active, EXIT_JOURNAL_GRACE_WAIT)
                        {
                            return RecoveryOutcome::RecoveredExit {
                                record: rec,
                                consume_exit_journal: true,
                            };
                        }
                        drop(stream);
                        ensure_unresponsive_process_terminated(active, connected_peer_pid);
                        if let Some(rec) = read_exit_journal_for_active(active) {
                            return RecoveryOutcome::RecoveredExit {
                                record: rec,
                                consume_exit_journal: true,
                            };
                        }
                        return RecoveryOutcome::RecoveredExit {
                            record: synthesized_exit(active, ExitReason::Failed, -1),
                            consume_exit_journal: false,
                        };
                    }
                    Ok(FrameRead::Frame(_, WardenControlMessage::Exited(rec)))
                        if exit_record_matches_active(&rec, active) =>
                    {
                        return RecoveryOutcome::RecoveredExit {
                            record: rec,
                            consume_exit_journal: true,
                        };
                    }
                    Ok(FrameRead::Frame(_, WardenControlMessage::Status(WardenStatus::Exited))) => {
                        // Real `rvisor-warden-control` immediately sends a follow-up
                        // `Exited(ExitRecord)` frame right after `Status(Exited)`.
                        if let Some(rec) = try_read_followup_exited_for_active(
                            &mut stream,
                            &mut reader,
                            active,
                            EXITED_FOLLOWUP_TIMEOUT,
                        ) {
                            return RecoveryOutcome::RecoveredExit {
                                record: rec,
                                consume_exit_journal: true,
                            };
                        }
                        // Fall back to waiting briefly for the warden's atomic exit-journal rename.
                        if let Some(rec) =
                            wait_for_exit_journal_for_active(active, EXIT_JOURNAL_GRACE_WAIT)
                        {
                            return RecoveryOutcome::RecoveredExit {
                                record: rec,
                                consume_exit_journal: true,
                            };
                        }
                        drop(stream);
                        ensure_unresponsive_process_terminated(active, connected_peer_pid);
                        if let Some(rec) = read_exit_journal_for_active(active) {
                            return RecoveryOutcome::RecoveredExit {
                                record: rec,
                                consume_exit_journal: true,
                            };
                        }
                        // Never fabricate a clean `ExitReason::Exited, exit_code: 0` when no
                        // real `ExitRecord` was obtained.
                        return RecoveryOutcome::RecoveredExit {
                            record: synthesized_exit(active, ExitReason::Failed, -1),
                            consume_exit_journal: false,
                        };
                    }
                    Ok(FrameRead::Eof) => {
                        saw_socket_eof = true;
                        break;
                    }
                    _ => break,
                }
            }
        }
    }

    // Re-check exit journal (with a brief grace wait on EOF for the atomic rename race).
    let recovered = if saw_socket_eof {
        wait_for_exit_journal_for_active(active, EXIT_JOURNAL_GRACE_WAIT)
    } else {
        read_exit_journal_for_active(active)
    };
    if let Some(rec) = recovered {
        return RecoveryOutcome::RecoveredExit {
            record: rec,
            consume_exit_journal: true,
        };
    }

    // Never report a silent placement as `Killed` (or remove its files) while its
    // supervised process may still be alive (#2551).
    ensure_unresponsive_process_terminated(active, connected_peer_pid);
    if let Some(rec) = read_exit_journal_for_active(active) {
        return RecoveryOutcome::RecoveredExit {
            record: rec,
            consume_exit_journal: true,
        };
    }

    RecoveryOutcome::RecoveredExit {
        record: synthesized_exit(active, ExitReason::Killed, -1),
        consume_exit_journal: false,
    }
}

/// Parameters required to launch and supervise a newly admitted sandbox.
pub struct FreshLaunchSpec {
    /// Spawn item; its `source` and `mode` pick `StartColdBoot` or `StartFromManifest`.
    pub item: SpawnItem,
    pub worker_id: WorkerId,
    pub warden_protocol_version: u16,
    /// Upper bound for optional post-`Ready` `Hello` negotiation with the warden.
    pub max_warden_protocol_version: u16,
    pub socket_path: PathBuf,
    pub exit_journal_path: PathBuf,
    /// What supervises the job: `Bare` for a self-supervised job (`bare` or `image-build`),
    /// where `warden_bin` is this binary run under `--personality`; `Vivid` for a monitor,
    /// where `warden_bin` is the monitor.
    pub runtime: JobRuntime,
    pub warden_bin: PathBuf,
    /// Job directory of a self-supervised job, or of a Vivid job once its supervisor has made
    /// it; removed when the job ends.
    pub job_dir: Option<PathBuf>,
    pub inherit_warden_stdout: bool,
    pub blob_dir: PathBuf,
    pub correlation_id: u64,
    pub reply_writer: Arc<FrameWriter>,
    pub control: Arc<SandboxControl>,
    /// Optional pre-started idle warden acquired from [`crate::pool::WardenPool`].
    pub prestarted: Option<PrestartedWarden>,
    /// The job's console, already bound to the pipes of `prestarted` if there is one.
    pub console: Option<Arc<Console>>,
}

/// Spawn a dedicated supervisor thread for a newly admitted sandbox.
///
/// On thread-spawn failure, rolls back in-memory capacity and `active_jobs`,
/// marks the request failed, and emits `SpawnReadyEvent(ReadyOutcome::Failed)`
/// so capacity never leaks and callers never hang.
pub fn spawn_fresh_supervisor(
    shared: Arc<WorkerShared>,
    spec: FreshLaunchSpec,
) -> io::Result<thread::JoinHandle<()>> {
    let job_id = spec.item.job_id;
    let request_id = spec.item.request_id;
    let attempt = spec.item.attempt;
    let epoch = spec.item.epoch;
    let deadline_unix_ms = spec.item.deadline_unix_ms;
    let correlation_id = spec.correlation_id;
    let reply_writer = Arc::clone(&spec.reply_writer);
    let control = Arc::clone(&spec.control);
    let shared_rollback = Arc::clone(&shared);

    let name = format!("warden-{}-{}", job_id.shard, job_id.sequence);
    let supervisor_guard = shared.enter_active_supervisor();
    match thread::Builder::new().name(name).spawn(move || {
        let _supervisor_guard = supervisor_guard;
        run_fresh_supervisor(shared, spec);
    }) {
        Ok(handle) => Ok(handle),
        Err(err) => {
            rollback_fresh_supervisor_spawn_failure(
                &shared_rollback,
                &control,
                &reply_writer,
                correlation_id,
                job_id,
                request_id,
                attempt,
                epoch,
                deadline_unix_ms,
                format!("failed to spawn supervisor thread: {err}"),
            );
            Err(err)
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn rollback_fresh_supervisor_spawn_failure(
    shared: &WorkerShared,
    control: &SandboxControl,
    reply_writer: &FrameWriter,
    correlation_id: u64,
    job_id: rvisor_protocol::JobId,
    request_id: rvisor_protocol::RequestId,
    attempt: rvisor_protocol::Attempt,
    epoch: rvisor_protocol::PlacementEpoch,
    deadline_unix_ms: u64,
    message: String,
) {
    control.mark_closed();
    shared.record_startup_failure(
        reply_writer,
        correlation_id,
        job_id,
        request_id,
        attempt,
        epoch,
        deadline_unix_ms,
        -1,
        message,
    );
}

/// Spawn a dedicated supervisor thread for a live warden re-attached on restart.
///
/// On thread-spawn failure, rolls back in-memory capacity and `sandboxes` entry
/// cleanly before returning the error.
pub fn spawn_reattached_supervisor(
    shared: Arc<WorkerShared>,
    reattached: ReattachedWarden,
) -> io::Result<thread::JoinHandle<()>> {
    let job_id = reattached.record.job_id;
    let attempt = reattached.record.attempt;
    let control = Arc::clone(&reattached.control);
    let shared_rollback = Arc::clone(&shared);
    let name = format!("reattach-{}-{}", job_id.shard, job_id.sequence);
    shared.register_reattached_job_series(&reattached.record);
    let supervisor_guard = shared.enter_active_supervisor();
    match thread::Builder::new().name(name).spawn(move || {
        let _supervisor_guard = supervisor_guard;
        monitor_warden_until_exit(
            shared,
            reattached.record,
            None,
            reattached.read_stream,
            reattached.reader,
            reattached.control,
        );
    }) {
        Ok(handle) => Ok(handle),
        Err(err) => {
            control.mark_closed();
            shared_rollback.rollback_reattached_in_memory(job_id);
            shared_rollback.discard_job_series(job_id, attempt);
            Err(err)
        }
    }
}

enum LaunchAttemptOutcome {
    Ready {
        child: Child,
        stream: UnixStream,
        reader: WardenFrameReader,
    },
    RetryableFailure {
        child: Option<Child>,
        code: i32,
        message: String,
        after_spawn_ran: bool,
    },
    TerminalFailure {
        child: Option<Child>,
        code: i32,
        message: String,
    },
    ExitedBeforeReady {
        child: Child,
        record: ExitRecord,
    },
}

fn run_fresh_supervisor(shared: Arc<WorkerShared>, mut spec: FreshLaunchSpec) {
    // The create deadline, read once and kept on the monotonic clock: it bounds start-up.
    let start_deadline = Instant::now()
        + Duration::from_millis(spec.item.deadline_unix_ms.saturating_sub(now_unix_ms()));
    let runtime = spec.runtime;
    let data_warden_args: Vec<String> = if runtime == JobRuntime::Rvisor {
        shared.warden_data_args(spec.item.tenant_id)
    } else {
        Vec::new()
    };
    // GPU jobs and data-scoped jobs must never use a pre-started warden from the idle pool.
    if spec.item.gpu_count > 0 || !data_warden_args.is_empty() {
        drop(spec.prestarted.take());
    }
    // Fence check #1: abort immediately before launching or handing off a pre-started warden
    // if the worker self-fenced while this supervisor thread was being scheduled.
    if spec.control.was_force_fence_killed() {
        drop(spec.prestarted.take());
        fail_startup(
            &shared,
            &spec,
            None,
            -1,
            "worker self-fenced before warden launch".into(),
        );
        return;
    }
    if runtime == JobRuntime::Rvisor
        && matches!(spec.item.source, SpawnSource::ColdBoot { spec: s } if s.is_zero())
    {
        drop(spec.prestarted.take());
        fail_startup(
            &shared,
            &spec,
            None,
            SPEC_LOAD_FAILED,
            "cold boot needs a spec: the create carried no `spec_digest`".into(),
        );
        return;
    }

    // Read cold-boot options once per launch attempt sequence for `rvisor` jobs, before
    // spawning or attaching a NIC. Bare jobs leave spec reading to their own supervisor.
    let net_policy = if runtime == JobRuntime::Rvisor {
        match load_job_net_policy(
            &spec.blob_dir,
            spec.item.source,
            job_net(&shared, &spec).is_some(),
        ) {
            Ok(policy) => policy,
            Err(message) => {
                drop(spec.prestarted.take());
                fail_startup(&shared, &spec, None, SPEC_LOAD_FAILED, message);
                return;
            }
        }
    } else {
        None
    };

    // For GPU sandboxes with a configured `GpuBrokerManager`, acquire clean GPU slot(s),
    // spawn the confined `gpuio` broker, propagate checkpointability and initial GPU
    // exposure, and prepare the exact warden CLI GPU flags.
    let mut gpu_slots = None;
    let mut gpu_warden_args: Vec<String> = Vec::new();
    if spec.item.gpu_count > 0
        && runtime == JobRuntime::Rvisor
        && let Some(broker_mgr) = shared.gpu_broker()
    {
        let slots = match shared.hooks().gpu_cleanup.acquire_clean_slots(
            spec.item.job_id,
            spec.item.gpu_count,
            spec.item.gpu_kind,
        ) {
            Ok(slots) => slots,
            Err(msg) => {
                fail_startup(
                    &shared,
                    &spec,
                    None,
                    -1,
                    format!("failed to acquire clean GPU slots: {msg}"),
                );
                return;
            }
        };
        let handle = match broker_mgr.spawn_for_job(spec.item.job_id, &slots) {
            Ok(handle) => handle,
            Err(err) => {
                fail_startup(
                    &shared,
                    &spec,
                    None,
                    -1,
                    format!("failed to spawn confined gpuio broker: {err}"),
                );
                return;
            }
        };
        shared
            .hooks()
            .gpu_cleanup
            .register_gpuio_broker(spec.item.job_id, handle.socket_path.clone());
        shared.set_job_checkpointable(spec.item.job_id, handle.is_checkpointable);
        shared.set_job_gpu_vram_mib(spec.item.job_id, handle.total_gpu_vram_mib);
        shared.update_job_gpu_bytes(spec.item.job_id, handle.initial_gpu_bytes);
        gpu_warden_args = handle.warden_flags.to_args();
        gpu_slots = Some(slots);
    }

    let mut gpu_retries_left: u8 = u8::from(gpu_slots.is_some());
    let (child, stream, reader) = loop {
        match try_launch_warden_until_ready(
            &shared,
            &mut spec,
            runtime,
            net_policy.as_deref(),
            &gpu_warden_args,
            &data_warden_args,
            start_deadline,
            gpu_retries_left > 0,
        ) {
            LaunchAttemptOutcome::Ready {
                child,
                stream,
                reader,
            } => break (child, stream, reader),
            LaunchAttemptOutcome::RetryableFailure {
                child,
                code,
                message,
                after_spawn_ran,
            } => {
                if gpu_retries_left > 0
                    && let Some(ref slots) = gpu_slots
                    && let Some(broker_mgr) = shared.gpu_broker()
                    && !spec.control.was_force_fence_killed()
                    && !spec.control.was_terminated()
                    && Instant::now() < start_deadline
                {
                    gpu_retries_left -= 1;
                    kill_supervised(&spec.control, runtime, child);
                    spec.control.detach_stream();
                    shared.detach_net(spec.item.job_id);
                    let _ = fs::remove_file(&spec.socket_path);
                    let _ = fs::remove_file(net::nic_socket_path(&spec.socket_path));
                    let _ = fs::remove_file(&spec.exit_journal_path);
                    if after_spawn_ran {
                        shared.discard_job_series(spec.item.job_id, spec.item.attempt);
                        shared.run_on_exit_committed_hooks(
                            spec.item.job_id,
                            spec.item.attempt.0,
                            spec.item.epoch,
                        );
                    }
                    match broker_mgr.restart_for_job(spec.item.job_id, slots) {
                        Ok(new_handle) => {
                            shared.hooks().gpu_cleanup.register_gpuio_broker(
                                spec.item.job_id,
                                new_handle.socket_path.clone(),
                            );
                            shared.set_job_checkpointable(
                                spec.item.job_id,
                                new_handle.is_checkpointable,
                            );
                            shared.set_job_gpu_vram_mib(
                                spec.item.job_id,
                                new_handle.total_gpu_vram_mib,
                            );
                            shared.update_job_gpu_bytes(
                                spec.item.job_id,
                                new_handle.initial_gpu_bytes,
                            );
                            gpu_warden_args = new_handle.warden_flags.to_args();
                            continue;
                        }
                        Err(err) => {
                            fail_startup(
                                &shared,
                                &spec,
                                None,
                                -1,
                                format!(
                                    "failed to restart confined gpuio broker before warden retry: {err}"
                                ),
                            );
                            return;
                        }
                    }
                }
                fail_startup(&shared, &spec, child, code, message);
                return;
            }
            LaunchAttemptOutcome::TerminalFailure {
                child,
                code,
                message,
            } => {
                fail_startup(&shared, &spec, child, code, message);
                return;
            }
            LaunchAttemptOutcome::ExitedBeforeReady { child, record } => {
                let _ = wait_child_with_grace(Some(child), CHILD_EXIT_GRACE_AFTER_MSG);
                spec.control.mark_closed();
                let failed_event = WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
                    request_id: spec.item.request_id,
                    job_id: spec.item.job_id,
                    attempt: spec.item.attempt,
                    epoch: spec.item.epoch,
                    outcome: ReadyOutcome::Failed {
                        code: record.exit_code,
                        message: format!("warden exited before ready ({:?})", record.reason),
                    },
                });
                let _ = spec.reply_writer.send(&failed_event, spec.correlation_id);
                shared.record_sandbox_exit(
                    &spec.control,
                    record,
                    &spec.socket_path,
                    &spec.exit_journal_path,
                );
                return;
            }
        }
    };

    let child_pid = child.id();
    let child_start_ticks = process_start_ticks(child_pid).unwrap_or(0);
    let active_rec = ActiveSandboxRecord {
        job_id: spec.item.job_id,
        request_id: spec.item.request_id,
        attempt: spec.item.attempt,
        epoch: spec.item.epoch,
        worker_id: spec.worker_id,
        limits: spec.item.limits,
        deadline_unix_ms: spec.item.deadline_unix_ms,
        control_socket_path: spec.socket_path,
        exit_journal_path: spec.exit_journal_path,
        runtime,
        is_image_build: matches!(spec.item.source, SpawnSource::ImageBuild { .. }),
        process_pid: child_pid,
        process_start_ticks: child_start_ticks,
    };

    // Negotiate up to max_warden_protocol_version via Hello when above the initial
    // session frame version.
    if active_rec.runtime == JobRuntime::Rvisor
        && spec.max_warden_protocol_version > spec.warden_protocol_version
    {
        spec.control
            .send_hello_negotiate(spec.max_warden_protocol_version);
    }

    monitor_warden_until_exit(
        shared,
        active_rec,
        Some(child),
        stream,
        reader,
        spec.control,
    );
}

#[allow(clippy::too_many_arguments)]
fn try_launch_warden_until_ready(
    shared: &WorkerShared,
    spec: &mut FreshLaunchSpec,
    runtime: JobRuntime,
    net_policy: Option<&[u8]>,
    gpu_warden_args: &[String],
    data_warden_args: &[String],
    start_deadline: Instant,
    can_retry_gpu: bool,
) -> LaunchAttemptOutcome {
    let (mut child, mut stream, is_prestarted_pool) =
        if let Some(prestarted) = spec.prestarted.take() {
            let (child, stream, _sock, _ej) = prestarted.into_parts();
            let child_pid = child.id();
            shared.record_sandbox_process_identity(
                spec.item.job_id,
                spec.item.attempt,
                spec.item.epoch,
                child_pid,
                process_start_ticks(child_pid).unwrap_or(0),
            );
            (child, stream, true)
        } else {
            let _ = fs::remove_file(&spec.socket_path);
            let _ = fs::remove_file(&spec.exit_journal_path);

            let mut cmd = Command::new(&spec.warden_bin);
            match (runtime, shared.vivid()) {
                (JobRuntime::Vivid, Some(vivid)) => {
                    let dir = crate::bare::job_dir(&spec.exit_journal_path);
                    if let Err(err) = fs::create_dir(&dir) {
                        let message =
                            format!("failed to create job directory {}: {err}", dir.display());
                        return LaunchAttemptOutcome::TerminalFailure {
                            child: None,
                            code: -1,
                            message,
                        };
                    }
                    // Made by this launch, and from here its to remove.
                    let dir = &*spec.job_dir.insert(dir);
                    let disks = match vivid.prepare_disks(spec.item.source, &spec.blob_dir, dir) {
                        Ok(disks) => disks,
                        Err(message) => {
                            return LaunchAttemptOutcome::TerminalFailure {
                                child: None,
                                code: -1,
                                message,
                            };
                        }
                    };
                    if disks.is_some() && Instant::now() >= start_deadline {
                        return LaunchAttemptOutcome::TerminalFailure {
                            child: None,
                            code: -1,
                            message: CREATE_DEADLINE_PASSED.into(),
                        };
                    }
                    cmd.args(crate::vivid::monitor_args(
                        vivid,
                        dir,
                        &spec.socket_path,
                        &spec.exit_journal_path,
                        disks,
                    ));
                }
                (JobRuntime::Vivid, None) => {
                    return LaunchAttemptOutcome::TerminalFailure {
                        child: None,
                        code: -1,
                        message: "this worker has no vivid monitor".into(),
                    };
                }
                (JobRuntime::Bare | JobRuntime::Rvisor, _) => {
                    if let Some(ref dir) = spec.job_dir {
                        let personality =
                            if matches!(spec.item.source, SpawnSource::ImageBuild { .. }) {
                                "image-build"
                            } else {
                                "bare"
                            };
                        cmd.args(["--personality", personality, "--job-dir"])
                            .arg(dir);
                    }
                    cmd.args(net::warden_nic_args(
                        job_net(shared, spec).is_some(),
                        &spec.socket_path,
                    ))
                    .args(gpu_warden_args)
                    .args(data_warden_args)
                    .arg("--control-socket")
                    .arg(&spec.socket_path)
                    .arg("--blob-dir")
                    .arg(&spec.blob_dir)
                    .arg("--exit-journal")
                    .arg(&spec.exit_journal_path);
                }
            }
            let console_hub = shared.consoles().filter(|_| spec.console.is_some());
            let mut child = match cmd
                .stdin(console::warden_stdin(console_hub))
                .stdout(console::warden_stdout(
                    console_hub,
                    spec.inherit_warden_stdout,
                ))
                .stderr(Stdio::inherit())
                .spawn()
            {
                Ok(mut c) => {
                    if let (Some(hub), Some(console)) = (console_hub, &spec.console) {
                        hub.adopt(&mut c, console);
                    }
                    let child_pid = c.id();
                    shared.record_sandbox_process_identity(
                        spec.item.job_id,
                        spec.item.attempt,
                        spec.item.epoch,
                        child_pid,
                        process_start_ticks(child_pid).unwrap_or(0),
                    );
                    c
                }
                Err(err) => {
                    return LaunchAttemptOutcome::RetryableFailure {
                        child: None,
                        code: -1,
                        message: format!(
                            "failed to spawn warden `{}`: {err}",
                            spec.warden_bin.display()
                        ),
                        after_spawn_ran: false,
                    };
                }
            };

            let stream = match connect_warden_socket(&spec.socket_path, &mut child, &spec.control) {
                Ok(s) => s,
                Err((code, msg)) => {
                    return LaunchAttemptOutcome::RetryableFailure {
                        child: Some(child),
                        code,
                        message: msg,
                        after_spawn_ran: false,
                    };
                }
            };
            (child, stream, false)
        };
    let _ = stream.set_write_timeout(Some(WARDEN_WRITE_TIMEOUT));

    // Fence check #2: abort before sending the start message, and read the worker's lease
    // as it stands now: a renewal since admission counts, startup delay never inflates it.
    if spec.control.was_force_fence_killed() {
        return LaunchAttemptOutcome::TerminalFailure {
            child: Some(child),
            code: -1,
            message: "worker self-fenced before StartColdBoot".into(),
        };
    }
    let effective_lease_ms = shared.remaining_fenced_lease_ms();
    if effective_lease_ms == 0 {
        return LaunchAttemptOutcome::TerminalFailure {
            child: Some(child),
            code: -1,
            message: "lease fence expired before StartColdBoot".into(),
        };
    }
    if let Some(net) = job_net(shared, spec) {
        let lease = Instant::now() + Duration::from_millis(effective_lease_ms);
        let nic_socket = net::nic_socket_path(&spec.socket_path);
        stage_trace::emit("nic_attach", spec.item.job_id);
        if let Err(msg) = net.attach(
            spec.item.job_id,
            shared.pushed_tenant(&spec.item),
            spec.item.environment_id,
            spec.item.mesh_ids,
            spec.item.epoch,
            lease,
            &nic_socket,
            child.id(),
            net_policy,
        ) {
            return LaunchAttemptOutcome::TerminalFailure {
                child: Some(child),
                code: -1,
                message: msg,
            };
        }
        stage_trace::emit("nic_attached", spec.item.job_id);
    }

    // Run composable per-job lifecycle hooks (cgroup v2, pager registration, gpuio)
    // strictly after the process exists with a known PID/UID and BEFORE sending
    // `StartColdBoot` / `StartFromManifest`. Any hook error aborts startup cleanly so
    // an uncapped or unregistered warden never starts guest code.
    let spawn_ctx = JobSpawnContext {
        job_id: spec.item.job_id,
        tenant_id: spec.item.tenant_id,
        attempt: spec.item.attempt,
        epoch: spec.item.epoch,
        pid: child.id(),
        uid: current_process_uid(),
        cpu_millis: spec.item.limits.cpu_millis,
        memory_mib: spec.item.limits.memory_mib,
        runtime,
        is_prestarted_pool,
    };
    if let Err(err) = shared.run_after_spawn_hooks(&spawn_ctx) {
        return LaunchAttemptOutcome::TerminalFailure {
            child: Some(child),
            code: -1,
            message: format!("job lifecycle hook after_spawn failed: {err}"),
        };
    }

    let start_msg = match spec.item.source {
        SpawnSource::ColdBoot { spec: spec_blob }
        | SpawnSource::Bare { spec: spec_blob }
        | SpawnSource::ImageBuild { spec: spec_blob } => {
            WardenControlMessage::StartColdBoot(WardenStartColdBoot {
                job_id: spec.item.job_id,
                worker_id: spec.worker_id,
                attempt: spec.item.attempt,
                epoch: spec.item.epoch,
                spec_blob,
                lease_deadline_ms: effective_lease_ms,
            })
        }
        SpawnSource::Manifest {
            manifest,
            spec: spec_blob,
        } => WardenControlMessage::StartFromManifest(WardenStartFromManifest {
            job_id: spec.item.job_id,
            worker_id: spec.worker_id,
            attempt: spec.item.attempt,
            epoch: spec.item.epoch,
            manifest,
            spec_blob,
            mode: spec.item.mode,
            lease_deadline_ms: effective_lease_ms,
        }),
    };
    if let Err(err) =
        write_warden_frame_with_version(&mut stream, spec.warden_protocol_version, &start_msg, 1)
    {
        return LaunchAttemptOutcome::RetryableFailure {
            child: Some(child),
            code: -1,
            message: format!("failed to send start to warden: {err}"),
            after_spawn_ran: true,
        };
    }
    stage_trace::emit("boot_sent", spec.item.job_id);

    let write_half = match stream.try_clone() {
        Ok(s) => s,
        Err(err) => {
            return LaunchAttemptOutcome::RetryableFailure {
                child: Some(child),
                code: -1,
                message: format!("failed to clone warden socket: {err}"),
                after_spawn_ran: true,
            };
        }
    };
    let _ = write_half.set_write_timeout(Some(WARDEN_WRITE_TIMEOUT));
    if let Err(err) = spec.control.attach_stream(write_half) {
        return LaunchAttemptOutcome::RetryableFailure {
            child: Some(child),
            code: -1,
            message: format!("failed to attach warden control stream: {err}"),
            after_spawn_ran: true,
        };
    }

    let _ = stream.set_read_timeout(Some(MONITOR_TERMINATING_POLL));
    let mut reader = WardenFrameReader::new();

    // Wait for `Ready` (or `Error` / premature exit / termination / self-fence).
    loop {
        if spec.control.was_force_fence_killed() {
            return LaunchAttemptOutcome::TerminalFailure {
                child: Some(child),
                code: -1,
                message: "worker self-fenced before warden became Ready".into(),
            };
        }
        // Checked on every pass, not only when the socket is quiet: a warden that keeps
        // answering lease renewals has not become ready.
        let now = Instant::now();
        if spec.control.terminate_deadline().is_some_and(|d| now >= d) {
            return LaunchAttemptOutcome::TerminalFailure {
                child: Some(child),
                code: -1,
                message: "terminated before warden became ready".into(),
            };
        }
        if now >= start_deadline {
            return LaunchAttemptOutcome::TerminalFailure {
                child: Some(child),
                code: -1,
                message: CREATE_DEADLINE_PASSED.into(),
            };
        }
        match reader.read_once(&mut stream) {
            Ok(FrameRead::Frame(_, WardenControlMessage::Ready)) => {
                stage_trace::emit("warden_ready", spec.item.job_id);
                let now = Instant::now();
                if spec.control.terminate_deadline().is_some_and(|d| now >= d) {
                    return LaunchAttemptOutcome::TerminalFailure {
                        child: Some(child),
                        code: -1,
                        message: "terminated before warden became ready".into(),
                    };
                }
                if now >= start_deadline {
                    return LaunchAttemptOutcome::TerminalFailure {
                        child: Some(child),
                        code: -1,
                        message: CREATE_DEADLINE_PASSED.into(),
                    };
                }
                // Fence check #3: never emit `Ready` if self-fenced concurrently!
                if spec.control.was_force_fence_killed() {
                    return LaunchAttemptOutcome::TerminalFailure {
                        child: Some(child),
                        code: -1,
                        message: "worker self-fenced before emitting Ready".into(),
                    };
                }
                let endpoint = spec.socket_path.to_string_lossy().into_owned();
                spec.control.mark_ready();
                if !shared.mark_sandbox_running_if_unfenced(
                    spec.item.job_id,
                    spec.item.request_id,
                    spec.item.attempt,
                    spec.item.epoch,
                    endpoint.clone(),
                ) {
                    return LaunchAttemptOutcome::TerminalFailure {
                        child: Some(child),
                        code: -1,
                        message: "worker self-fenced while marking sandbox Running".into(),
                    };
                }
                let ready_event = WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
                    request_id: spec.item.request_id,
                    job_id: spec.item.job_id,
                    attempt: spec.item.attempt,
                    epoch: spec.item.epoch,
                    outcome: ReadyOutcome::Ready {
                        control_endpoint: endpoint,
                    },
                });
                let _ = spec.reply_writer.send(&ready_event, spec.correlation_id);
                return LaunchAttemptOutcome::Ready {
                    child,
                    stream,
                    reader,
                };
            }
            Ok(FrameRead::Frame(_, WardenControlMessage::Error { code, message })) => {
                return LaunchAttemptOutcome::RetryableFailure {
                    child: Some(child),
                    code,
                    message,
                    after_spawn_ran: true,
                };
            }
            Ok(FrameRead::Frame(_, WardenControlMessage::Exited(rec)))
                if rec.job_id == spec.item.job_id
                    && rec.attempt == spec.item.attempt
                    && rec.epoch == spec.item.epoch =>
            {
                if can_retry_gpu {
                    return LaunchAttemptOutcome::RetryableFailure {
                        child: Some(child),
                        code: rec.exit_code,
                        message: format!("warden exited before ready ({:?})", rec.reason),
                        after_spawn_ran: true,
                    };
                }
                return LaunchAttemptOutcome::ExitedBeforeReady { child, record: rec };
            }
            Ok(FrameRead::Frame(_, WardenControlMessage::Exited(_))) => {
                return LaunchAttemptOutcome::RetryableFailure {
                    child: Some(child),
                    code: -1,
                    message: "warden reported Exited for mismatched placement before Ready".into(),
                    after_spawn_ran: true,
                };
            }
            Ok(FrameRead::Frame(_, WardenControlMessage::RenewLeaseAck)) => {
                spec.control.record_renew_ack();
                continue;
            }
            Ok(FrameRead::Frame(_, _)) => continue,
            Ok(FrameRead::Timeout) => {
                if let Ok(Some(status)) = child.try_wait() {
                    let (code, msg) = format_premature_exit(status);
                    return LaunchAttemptOutcome::RetryableFailure {
                        child: None,
                        code,
                        message: msg,
                        after_spawn_ran: true,
                    };
                }
            }
            Ok(FrameRead::Eof) => {
                return LaunchAttemptOutcome::RetryableFailure {
                    child: Some(child),
                    code: -1,
                    message: "warden closed control socket before Ready".into(),
                    after_spawn_ran: true,
                };
            }
            Err(err) => {
                return LaunchAttemptOutcome::RetryableFailure {
                    child: Some(child),
                    code: -1,
                    message: format!("warden control socket read error before Ready: {err}"),
                    after_spawn_ran: true,
                };
            }
        }
    }
}

fn connect_warden_socket(
    socket_path: &Path,
    child: &mut Child,
    control: &SandboxControl,
) -> Result<UnixStream, (i32, String)> {
    let start = Instant::now();
    let mut backoff = Duration::from_millis(1);
    loop {
        match UnixStream::connect(socket_path) {
            Ok(stream) => return Ok(stream),
            Err(err) => {
                if let Ok(Some(status)) = child.try_wait() {
                    return Err(format_premature_exit(status));
                }
                if control.was_force_fence_killed() {
                    return Err((
                        -1,
                        "worker self-fenced before warden bound control socket".into(),
                    ));
                }
                if let Some(term_deadline) = control.terminate_deadline()
                    && Instant::now() >= term_deadline
                {
                    return Err((-1, "terminated before warden bound control socket".into()));
                }
                if start.elapsed() >= WARDEN_CONNECT_TIMEOUT {
                    return Err((
                        -1,
                        format!(
                            "timed out connecting to warden socket {}: {err}",
                            socket_path.display()
                        ),
                    ));
                }
                thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_millis(20));
            }
        }
    }
}

enum SpecReadError {
    Missing(String),
    Other(String),
}

/// Read and verify a cold-boot spec blob from `blob_dir` with a strict size bound before reading.
fn read_cold_boot_options(
    blob_dir: &Path,
    spec_id: BlobId,
) -> Result<ColdBootOptions, SpecReadError> {
    if spec_id.tag.algorithm().is_err() {
        return Err(SpecReadError::Other(format!(
            "spec blob {spec_id:?} has unknown hash algorithm"
        )));
    }
    let key = format_key(&spec_id)
        .map_err(|err| SpecReadError::Other(format!("invalid spec blob id {spec_id:?}: {err}")))?;
    let path = blob_dir.join(&key);
    // Stat before opening so a FIFO (or symlink to one) is rejected without blocking
    // `File::open` (no `O_NONBLOCK` constant is reachable without adding a dependency);
    // `fs::metadata` follows symlinks to match `ReadOnlyLocalDirSpecValidator`, and the
    // opened handle's metadata is checked again below.
    let pre_meta = match fs::metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if spec_id.tag.class() != BlobClass::Index {
                return Err(SpecReadError::Missing(format!(
                    "spec blob {key} is not an index blob and not found in blob store"
                )));
            }
            return Err(SpecReadError::Missing(format!(
                "spec blob {key} not found in blob store"
            )));
        }
        Err(err) => {
            return Err(SpecReadError::Other(format!(
                "failed to stat spec blob {key}: {err}"
            )));
        }
    };
    if !pre_meta.is_file() {
        return Err(SpecReadError::Other(format!(
            "spec blob {key} is not a regular file"
        )));
    }
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if spec_id.tag.class() != BlobClass::Index {
                return Err(SpecReadError::Missing(format!(
                    "spec blob {key} is not an index blob and not found in blob store"
                )));
            }
            return Err(SpecReadError::Missing(format!(
                "spec blob {key} not found in blob store"
            )));
        }
        Err(err) => {
            return Err(SpecReadError::Other(format!(
                "failed to open spec blob {key}: {err}"
            )));
        }
    };
    if spec_id.tag.class() != BlobClass::Index {
        return Err(SpecReadError::Other(format!(
            "spec blob {key} is not an index blob"
        )));
    }
    let meta = file
        .metadata()
        .map_err(|err| SpecReadError::Other(format!("failed to stat spec blob {key}: {err}")))?;
    if !meta.is_file() {
        return Err(SpecReadError::Other(format!(
            "spec blob {key} is not a regular file"
        )));
    }
    if meta.len() > MAX_COLD_BOOT_SPEC_BYTES {
        return Err(SpecReadError::Other(format!(
            "spec blob {key} size {} exceeds maximum {} bytes",
            meta.len(),
            MAX_COLD_BOOT_SPEC_BYTES
        )));
    }
    let cap = usize::try_from(meta.len()).unwrap_or(0);
    let mut bytes = Vec::with_capacity(cap);
    file.take(MAX_COLD_BOOT_SPEC_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| SpecReadError::Other(format!("failed to read spec blob {key}: {err}")))?;
    if bytes.len() as u64 > MAX_COLD_BOOT_SPEC_BYTES {
        return Err(SpecReadError::Other(format!(
            "spec blob {key} exceeds maximum {} bytes",
            MAX_COLD_BOOT_SPEC_BYTES
        )));
    }
    let actual = hash_index(&bytes);
    if actual != spec_id {
        return Err(SpecReadError::Other(format!(
            "spec blob {key} digest mismatch (computed {actual:?})"
        )));
    }
    let spec = ColdBootSpec::decode(&bytes)
        .map_err(|err| SpecReadError::Other(format!("failed to decode spec blob {key}: {err}")))?;
    Ok(spec.options)
}

/// Extract the job's optional network policy bytes from its spec blob, if the spawn names one.
fn load_job_net_policy(
    blob_dir: &Path,
    source: SpawnSource,
    has_net: bool,
) -> Result<Option<Vec<u8>>, String> {
    let spec_blob = match source {
        SpawnSource::ColdBoot { spec } => spec,
        SpawnSource::Manifest { spec, .. } if !spec.is_zero() => spec,
        SpawnSource::Manifest { .. }
        | SpawnSource::Bare { .. }
        | SpawnSource::ImageBuild { .. } => return Ok(None),
    };
    match read_cold_boot_options(blob_dir, spec_blob) {
        Ok(options) => {
            if !has_net && options.net_policy.is_some() {
                return Err(
                    "cold-boot spec sets net_policy, but this worker has no network switch (--net)"
                        .into(),
                );
            }
            Ok(options.net_policy)
        }
        Err(SpecReadError::Missing(msg)) => {
            if has_net {
                Err(msg)
            } else {
                Ok(None)
            }
        }
        Err(SpecReadError::Other(msg)) => Err(msg),
    }
}

/// The worker's switch, for a job that gets a NIC: every warden job and no other.
fn job_net<'a>(shared: &'a WorkerShared, spec: &FreshLaunchSpec) -> Option<&'a net::WorkerNet> {
    shared.net().filter(|_| spec.runtime == JobRuntime::Rvisor)
}

fn fail_startup(
    shared: &WorkerShared,
    spec: &FreshLaunchSpec,
    child: Option<Child>,
    code: i32,
    message: String,
) {
    kill_supervised(&spec.control, spec.runtime, child);
    spec.control.mark_closed();
    let _ = fs::remove_file(&spec.socket_path);
    let _ = fs::remove_file(net::nic_socket_path(&spec.socket_path));
    let _ = fs::remove_file(&spec.exit_journal_path);
    if let Some(ref dir) = spec.job_dir {
        crate::worker::remove_job_dir(dir);
    }

    shared.record_startup_failure(
        &spec.reply_writer,
        spec.correlation_id,
        spec.item.job_id,
        spec.item.request_id,
        spec.item.attempt,
        spec.item.epoch,
        spec.item.deadline_unix_ms,
        code,
        message,
    );
}

fn monitor_warden_until_exit(
    shared: Arc<WorkerShared>,
    active: ActiveSandboxRecord,
    mut child: Option<Child>,
    mut read_stream: UnixStream,
    mut reader: WardenFrameReader,
    control: Arc<SandboxControl>,
) {
    let mut socket_exit: Option<ExitRecord> = None;
    let mut child_status: Option<ExitStatus> = None;
    let mut forced_kill = false;

    loop {
        // Order between an already-exited child and an expired terminate grace (#2211):
        // check `child.try_wait()` first so a child that already exited before we signal it
        // keeps its real exit record rather than being overwritten with a forced kill.
        if let Some(c) = child.as_mut()
            && let Ok(Some(status)) = c.try_wait()
        {
            child_status = Some(status);
            child = None;
            // Drain any buffered `Exited` frame sent just before process exit.
            socket_exit = try_read_followup_exited_for_active(
                &mut read_stream,
                &mut reader,
                &active,
                Duration::from_millis(50),
            );
            break;
        }
        if child.is_some()
            && (control.was_force_fence_killed()
                || control
                    .terminate_deadline()
                    .is_some_and(|deadline| Instant::now() >= deadline))
        {
            forced_kill = true;
            child_status = kill_supervised(&control, active.runtime, child.take());
            break;
        }
        control.flush_pending_resize();
        let poll = if control.terminate_deadline().is_some() {
            MONITOR_TERMINATING_POLL
        } else {
            MONITOR_IDLE_POLL
        };
        let _ = read_stream.set_read_timeout(Some(poll));

        match reader.read_once(&mut read_stream) {
            Ok(FrameRead::Frame(_, WardenControlMessage::Exited(rec))) => {
                if exit_record_matches_active(&rec, &active) {
                    stage_trace::emit("warden_exited", rec.job_id);
                    socket_exit = Some(rec);
                }
                break;
            }
            Ok(FrameRead::Frame(_, WardenControlMessage::Status(WardenStatus::Exited))) => {
                // Real `rvisor-warden-control` immediately sends a follow-up
                // `Exited(ExitRecord)` frame right after `Status(Exited)`.
                socket_exit = try_read_followup_exited_for_active(
                    &mut read_stream,
                    &mut reader,
                    &active,
                    EXITED_FOLLOWUP_TIMEOUT,
                );
                break;
            }
            Ok(FrameRead::Frame(
                _,
                WardenControlMessage::HelloAck {
                    negotiated_protocol_version,
                },
            )) => {
                control.apply_negotiated_version(negotiated_protocol_version);
                control.flush_pending_resize();
                continue;
            }
            Ok(FrameRead::Frame(_, WardenControlMessage::RenewLeaseAck)) => {
                control.record_renew_ack();
                continue;
            }
            Ok(FrameRead::Frame(hdr, WardenControlMessage::SnapshotCommitted(c))) => {
                control.complete_snapshot(hdr.correlation_id, Ok(c));
                continue;
            }
            Ok(FrameRead::Frame(hdr, WardenControlMessage::Error { code, message })) => {
                control.complete_snapshot(
                    hdr.correlation_id,
                    Err(format!("warden snapshot failed ({code}): {message}")),
                );
                continue;
            }
            Ok(FrameRead::Frame(_, _)) => continue,
            Ok(FrameRead::Eof) | Err(_) => break,
            Ok(FrameRead::Timeout) => {}
        }
    }

    control.mark_closed();
    // The warden lingers until its clients disconnect, so close before waiting on it.
    drop(read_stream);
    if child.is_some() {
        child_status = wait_child_with_grace(child, CHILD_EXIT_GRACE_AFTER_MSG).or(child_status);
    }

    let journal_exit = if socket_exit.is_some() {
        None
    } else if forced_kill {
        read_exit_journal_for_active(&active)
    } else {
        wait_for_exit_journal_for_active(&active, EXIT_JOURNAL_GRACE_WAIT)
    };

    let exit_record = if let Some(rec) = socket_exit {
        rec
    } else if let Some(rec) = journal_exit {
        rec
    } else if forced_kill {
        synthesized_exit(&active, ExitReason::Killed, -9)
    } else if let Some(status) = child_status {
        if let Some(sig) = status.signal() {
            synthesized_exit(&active, ExitReason::Signaled, sig)
        } else if let Some(code) = status.code() {
            // Never fabricate a clean `ExitReason::Exited, exit_code: 0` when no
            // real `ExitRecord` was delivered via control socket or exit journal.
            let err_code = if code == 0 { -1 } else { code };
            synthesized_exit(&active, ExitReason::Failed, err_code)
        } else {
            synthesized_exit(&active, ExitReason::Killed, -1)
        }
    } else if control.was_terminated() {
        synthesized_exit(&active, ExitReason::Killed, -9)
    } else {
        synthesized_exit(&active, ExitReason::Failed, -1)
    };
    let reason = shared.record_sandbox_exit(
        &control,
        exit_record,
        &active.control_socket_path,
        &active.exit_journal_path,
    );
    control.mark_exited(reason);
}

/// SIGKILL the process supervising a job and reap it. A bare job's supervisor is first asked
/// to kill the job's process group and given [`BARE_GROUP_KILL_WAIT`] to do it: killed
/// outright, it takes only the job's leader with it (PDEATHSIG) and leaves the helpers.
fn kill_supervised(
    control: &SandboxControl,
    runtime: JobRuntime,
    child: Option<Child>,
) -> Option<ExitStatus> {
    let grace = match runtime {
        JobRuntime::Bare if control.notify_fence_terminate() => BARE_GROUP_KILL_WAIT,
        JobRuntime::Bare | JobRuntime::Rvisor | JobRuntime::Vivid => Duration::ZERO,
    };
    wait_child_with_grace(child, grace)
}

fn try_read_followup_exited_for_active(
    stream: &mut UnixStream,
    reader: &mut WardenFrameReader,
    active: &ActiveSandboxRecord,
    timeout: Duration,
) -> Option<ExitRecord> {
    let rec = try_read_followup_exited(stream, reader, timeout)?;
    exit_record_matches_active(&rec, active).then_some(rec)
}

fn try_read_followup_exited(
    stream: &mut UnixStream,
    reader: &mut WardenFrameReader,
    timeout: Duration,
) -> Option<ExitRecord> {
    let start = Instant::now();
    loop {
        let rem = timeout.saturating_sub(start.elapsed());
        if rem.is_zero() {
            return None;
        }
        let _ = stream.set_read_timeout(Some(rem));
        match reader.read_next(stream) {
            Ok(FrameRead::Frame(_, WardenControlMessage::Exited(rec))) => return Some(rec),
            Ok(FrameRead::Frame(_, _)) => continue,
            Ok(FrameRead::Timeout | FrameRead::Eof) | Err(_) => return None,
        }
    }
}

fn wait_for_exit_journal_for_active(
    active: &ActiveSandboxRecord,
    grace: Duration,
) -> Option<ExitRecord> {
    if let Some(rec) = read_exit_journal_for_active(active) {
        return Some(rec);
    }
    let start = Instant::now();
    while start.elapsed() < grace {
        thread::sleep(EXIT_JOURNAL_POLL_STEP);
        if let Some(rec) = read_exit_journal_for_active(active) {
            return Some(rec);
        }
    }
    None
}

fn wait_child_with_grace(child: Option<Child>, grace: Duration) -> Option<ExitStatus> {
    let mut c = child?;
    let start = Instant::now();
    loop {
        match c.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if start.elapsed() < grace => thread::sleep(Duration::from_millis(1)),
            _ => {
                let _ = c.kill();
                return c.wait().ok();
            }
        }
    }
}

fn format_premature_exit(status: ExitStatus) -> (i32, String) {
    if let Some(code) = status.code() {
        (
            code,
            format!("warden exited before Ready with status {code}"),
        )
    } else if let Some(sig) = status.signal() {
        (
            -sig,
            format!("warden terminated by signal {sig} before Ready"),
        )
    } else {
        (-1, "warden exited prematurely before Ready".into())
    }
}

fn synthesized_exit(
    active: &ActiveSandboxRecord,
    reason: ExitReason,
    exit_code: i32,
) -> ExitRecord {
    ExitRecord {
        record_version: RECORD_VERSION,
        job_id: active.job_id,
        reason,
        worker_id: active.worker_id,
        epoch: active.epoch,
        attempt: active.attempt,
        exit_code,
        exited_at_unix_ms: now_unix_ms(),
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    use rvisor_protocol::{Attempt, JobId, JobLimits, PlacementEpoch};

    use crate::wire::write_warden_frame;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_active(dir: &Path, seq: u64) -> ActiveSandboxRecord {
        ActiveSandboxRecord {
            job_id: JobId::new(1, seq),
            request_id: [0x5A; 16],
            attempt: Attempt(2),
            epoch: PlacementEpoch(3),
            worker_id: 7,
            limits: JobLimits {
                cpu_millis: 500,
                memory_mib: 128,
            },
            deadline_unix_ms: 4_000_000_000_000,
            control_socket_path: dir.join(format!("s-1-{seq:x}-3.sock")),
            exit_journal_path: dir.join(format!("s-1-{seq:x}-3.exit")),
            runtime: JobRuntime::Rvisor,
            is_image_build: false,
            process_pid: 0,
            process_start_ticks: 0,
        }
    }

    #[test]
    fn probe_reattach_recovers_real_exit_code_after_status_exited() {
        let tmp = TempDir::new("rvisor-sup-exited-followup");
        let active = sample_active(&tmp.0, 1);
        let listener = UnixListener::bind(&active.control_socket_path).unwrap();

        let expected = ExitRecord {
            record_version: RECORD_VERSION,
            job_id: active.job_id,
            reason: ExitReason::Exited,
            worker_id: active.worker_id,
            epoch: active.epoch,
            attempt: active.attempt,
            exit_code: 37,
            exited_at_unix_ms: 1_700_000_123_456,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = WardenFrameReader::new();
            let FrameRead::Frame(hdr, WardenControlMessage::QueryStatus) =
                reader.read_next(&mut stream).unwrap()
            else {
                panic!("expected QueryStatus");
            };
            // Match real rvisor-warden-control: Status(Exited) followed immediately by Exited(rec).
            write_warden_frame(
                &mut stream,
                &WardenControlMessage::Status(WardenStatus::Exited),
                hdr.correlation_id,
            )
            .unwrap();
            write_warden_frame(
                &mut stream,
                &WardenControlMessage::Exited(expected),
                hdr.correlation_id,
            )
            .unwrap();
        });

        let outcome = probe_and_reattach(&active);
        server.join().unwrap();

        match outcome {
            RecoveryOutcome::RecoveredExit { record, .. } => {
                assert_eq!(record, expected);
            }
            RecoveryOutcome::StillAlive(_) => {
                panic!("expected RecoveredExit, got StillAlive");
            }
        }
    }

    #[test]
    fn probe_reattach_status_exited_without_record_never_fabricates_zero() {
        let tmp = TempDir::new("rvisor-sup-exited-norec");
        let active = sample_active(&tmp.0, 2);
        let listener = UnixListener::bind(&active.control_socket_path).unwrap();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = WardenFrameReader::new();
            let FrameRead::Frame(hdr, WardenControlMessage::QueryStatus) =
                reader.read_next(&mut stream).unwrap()
            else {
                panic!("expected QueryStatus");
            };
            write_warden_frame(
                &mut stream,
                &WardenControlMessage::Status(WardenStatus::Exited),
                hdr.correlation_id,
            )
            .unwrap();
            // Close without sending Exited(ExitRecord) and without writing exit journal.
        });

        let outcome = probe_and_reattach(&active);
        server.join().unwrap();

        match outcome {
            RecoveryOutcome::RecoveredExit {
                record,
                consume_exit_journal,
            } => {
                assert_eq!(record.job_id, active.job_id);
                assert_eq!(record.reason, ExitReason::Failed);
                assert_ne!(record.exit_code, 0);
                assert!(!consume_exit_journal);
            }
            RecoveryOutcome::StillAlive(_) => {
                panic!("expected RecoveredExit(Failed), got StillAlive");
            }
        }
    }

    #[test]
    fn probe_reattach_cleans_up_idle_warden_instead_of_marking_running() {
        let tmp = TempDir::new("rvisor-sup-idle");
        let active = sample_active(&tmp.0, 3);
        let listener = UnixListener::bind(&active.control_socket_path).unwrap();
        let saw_terminate = Arc::new(AtomicBool::new(false));
        let saw_terminate_srv = Arc::clone(&saw_terminate);

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut reader = WardenFrameReader::new();
            let FrameRead::Frame(hdr, WardenControlMessage::QueryStatus) =
                reader.read_next(&mut stream).unwrap()
            else {
                panic!("expected QueryStatus");
            };
            write_warden_frame(
                &mut stream,
                &WardenControlMessage::Status(WardenStatus::Idle),
                hdr.correlation_id,
            )
            .unwrap();
            if let Ok(FrameRead::Frame(_, WardenControlMessage::Terminate(term))) =
                reader.read_next(&mut stream)
            {
                assert_eq!(term.grace_ms, 0);
                saw_terminate_srv.store(true, Ordering::Release);
            }
        });

        let outcome = probe_and_reattach(&active);
        server.join().unwrap();

        assert!(
            saw_terminate.load(Ordering::Acquire),
            "probe_and_reattach must send Terminate(grace_ms=0) to an Idle warden"
        );
        match outcome {
            RecoveryOutcome::RecoveredExit { record, .. } => {
                assert_eq!(record.job_id, active.job_id);
                assert_eq!(record.reason, ExitReason::Failed);
                assert_ne!(record.exit_code, 0);
            }
            RecoveryOutcome::StillAlive(_) => {
                panic!("Idle warden must NOT be treated as StillAlive/Running");
            }
        }
    }

    fn killed_record() -> ExitRecord {
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id: JobId::new(1, 1),
            reason: ExitReason::Killed,
            worker_id: 1,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 9,
            exited_at_unix_ms: 0,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        }
    }

    fn stop_after_snapshot(control: &SandboxControl, manifest: BlobId) -> bool {
        control.begin_stop(manifest) && control.finish_stop()
    }

    fn sample_stop_manifest() -> BlobId {
        BlobId::new(
            rvisor_protocol::BlobTag::new(
                rvisor_protocol::HashAlgorithm::Sha256Leaf,
                rvisor_protocol::BlobClass::Index,
            ),
            [0x5A; 32],
        )
    }

    #[test]
    fn stop_after_snapshot_leaves_an_earlier_terminate_alone() {
        let control = SandboxControl::new();
        let _ = control.request_terminate(5_000);
        assert!(!stop_after_snapshot(&control, sample_stop_manifest()));
        let mut rec = killed_record();
        assert_eq!(control.finalize_exit(&mut rec), None);
        assert_eq!(rec.reason, ExitReason::Killed);
    }

    #[test]
    fn terminate_after_stop_after_snapshot_clears_moved_rewrite() {
        let control = SandboxControl::new();
        assert!(stop_after_snapshot(&control, sample_stop_manifest()));
        assert_eq!(
            control.request_terminate(1_000),
            TerminateDelivery::Delivered
        );
        let mut rec = killed_record();
        assert_eq!(control.finalize_exit(&mut rec), None);
        assert_eq!(rec.reason, ExitReason::Killed);
    }

    #[test]
    fn terminate_after_close_before_finalize_clears_moved_rewrite() {
        let control = SandboxControl::new();
        assert!(stop_after_snapshot(&control, sample_stop_manifest()));
        control.mark_closed();
        assert_eq!(
            control.request_terminate(1_000),
            TerminateDelivery::AlreadyGone
        );
        let mut rec = killed_record();
        assert_eq!(control.finalize_exit(&mut rec), None);
        assert_eq!(rec.reason, ExitReason::Killed);
    }

    #[test]
    fn force_fence_kill_after_stop_after_snapshot_clears_moved_rewrite() {
        let control = SandboxControl::new();
        assert!(stop_after_snapshot(&control, sample_stop_manifest()));
        control.mark_force_fence_killed();
        let mut rec = killed_record();
        assert_eq!(control.finalize_exit(&mut rec), None);
        assert_eq!(rec.reason, ExitReason::Killed);

        let control = SandboxControl::new();
        assert!(stop_after_snapshot(&control, sample_stop_manifest()));
        control.mark_closed();
        control.mark_force_fence_killed();
        let mut rec = killed_record();
        assert_eq!(control.finalize_exit(&mut rec), None);
        assert_eq!(rec.reason, ExitReason::Killed);
    }

    #[test]
    fn a_stop_whose_warden_ended_by_itself_while_the_commit_was_published_keeps_its_manifest() {
        let manifest = sample_stop_manifest();
        let control = SandboxControl::new();
        assert!(control.begin_stop(manifest));
        control.mark_closed();
        assert!(control.finish_stop());
        let mut rec = ExitRecord {
            reason: ExitReason::Moved,
            ..killed_record()
        };
        assert_eq!(control.finalize_exit(&mut rec), Some(manifest));
        assert_eq!(rec.reason, ExitReason::Moved);
    }

    #[test]
    fn the_exit_of_a_stop_is_not_recorded_while_its_commit_is_published() {
        let control = Arc::new(SandboxControl::new());
        assert!(control.begin_stop(sample_stop_manifest()));
        control.mark_closed();
        let (tx, rx) = mpsc::channel();
        let waiter = {
            let control = Arc::clone(&control);
            thread::spawn(move || {
                control.wait_stop_published();
                tx.send(()).unwrap();
            })
        };
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(200)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        assert!(control.finish_stop());
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
        waiter.join().unwrap();
    }

    #[test]
    fn a_terminate_or_a_fence_while_the_commit_is_published_takes_the_exit() {
        for (fence, closed) in [(false, false), (false, true), (true, false), (true, true)] {
            let control = Arc::new(SandboxControl::new());
            assert!(control.begin_stop(sample_stop_manifest()));
            if closed {
                control.mark_closed();
            }
            let (tx, rx) = mpsc::channel();
            let waiter = {
                let control = Arc::clone(&control);
                thread::spawn(move || {
                    control.wait_stop_published();
                    tx.send(()).unwrap();
                })
            };
            if fence {
                control.mark_force_fence_killed();
            } else {
                let _ = control.request_terminate(1_000);
            }
            rx.recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("exit still held: fence={fence} closed={closed}"));
            waiter.join().unwrap();
            assert!(!control.finish_stop(), "fence={fence} closed={closed}");
            // The warden's own record of a stopped sandbox it ended says `Moved`.
            for reason in [ExitReason::Moved, ExitReason::Killed] {
                let mut rec = ExitRecord {
                    reason,
                    ..killed_record()
                };
                assert_eq!(control.finalize_exit(&mut rec), None);
                assert_eq!(
                    rec.reason,
                    ExitReason::Killed,
                    "fence={fence} closed={closed}"
                );
            }
        }
    }

    #[test]
    fn terminate_after_finalize_returns_already_gone() {
        let manifest = sample_stop_manifest();
        let control = SandboxControl::new();
        assert!(stop_after_snapshot(&control, manifest));
        let mut rec = killed_record();
        assert_eq!(control.finalize_exit(&mut rec), Some(manifest));
        assert_eq!(rec.reason, ExitReason::Moved);
        assert_eq!(
            control.request_terminate(1_000),
            TerminateDelivery::AlreadyGone
        );
    }

    #[test]
    fn abandoned_stop_records_the_late_exit_as_killed() {
        let manifest = sample_stop_manifest();
        let control = SandboxControl::new();
        assert!(stop_after_snapshot(&control, manifest));
        assert_eq!(control.abandon_stop(Duration::from_millis(1)), None);
        let mut rec = killed_record();
        assert_eq!(control.finalize_exit(&mut rec), None);
        assert_eq!(rec.reason, ExitReason::Killed);

        let control = SandboxControl::new();
        assert!(stop_after_snapshot(&control, manifest));
        let mut rec = killed_record();
        assert_eq!(control.finalize_exit(&mut rec), Some(manifest));
        control.mark_exited(rec.reason);
        assert_eq!(
            control.abandon_stop(Duration::from_millis(1)),
            Some(ExitReason::Moved)
        );
    }

    #[test]
    fn moved_exit_without_committed_stop_carries_no_manifest() {
        let control = SandboxControl::new();
        let mut rec = ExitRecord {
            reason: ExitReason::Moved,
            ..killed_record()
        };
        assert_eq!(control.finalize_exit(&mut rec), None);
        assert_eq!(rec.reason, ExitReason::Moved);

        // Non-kill exit (e.g. guest Exited on its own during stop) does not get manifest.
        let control = SandboxControl::new();
        assert!(stop_after_snapshot(&control, sample_stop_manifest()));
        let mut rec = ExitRecord {
            reason: ExitReason::Exited,
            exit_code: 0,
            ..killed_record()
        };
        assert_eq!(control.finalize_exit(&mut rec), None);
        assert_eq!(rec.reason, ExitReason::Exited);
    }

    #[test]
    fn probe_reattach_rejects_mismatched_exit_journal_for_different_placement() {
        let tmp = TempDir::new("rvisor-2551-mismatch-exit");
        let active = sample_active(&tmp.0, 10);

        // Write an ExitRecord belonging to a different job_id, then wrong attempt, then wrong epoch
        // into `active.exit_journal_path` (#2551). None may be accepted as `active`'s exit.
        for (label, foreign) in [
            (
                "wrong-job",
                ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: JobId::new(1, 999),
                    reason: ExitReason::Exited,
                    worker_id: active.worker_id,
                    epoch: active.epoch,
                    attempt: active.attempt,
                    exit_code: 0,
                    exited_at_unix_ms: 1_700_000_000_000,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
            ),
            (
                "wrong-attempt",
                ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: active.job_id,
                    reason: ExitReason::Exited,
                    worker_id: active.worker_id,
                    epoch: active.epoch,
                    attempt: Attempt(active.attempt.0 + 1),
                    exit_code: 0,
                    exited_at_unix_ms: 1_700_000_000_000,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
            ),
            (
                "wrong-epoch",
                ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: active.job_id,
                    reason: ExitReason::Exited,
                    worker_id: active.worker_id,
                    epoch: PlacementEpoch(active.epoch.0 + 1),
                    attempt: active.attempt,
                    exit_code: 0,
                    exited_at_unix_ms: 1_700_000_000_000,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
            ),
        ] {
            let encoded = foreign.encode().unwrap();
            fs::write(&active.exit_journal_path, encoded).unwrap();
            match probe_and_reattach_with_version(&active, rvisor_protocol::PROTOCOL_VERSION) {
                RecoveryOutcome::RecoveredExit {
                    record,
                    consume_exit_journal,
                } => {
                    assert_eq!(record.job_id, active.job_id, "{label}: wrong job_id");
                    assert_eq!(record.attempt, active.attempt, "{label}: wrong attempt");
                    assert_eq!(record.epoch, active.epoch, "{label}: wrong epoch");
                    assert_eq!(record.reason, ExitReason::Killed, "{label}: wrong reason");
                    assert!(
                        !consume_exit_journal,
                        "{label}: mismatched exit journal must not be consumed"
                    );
                }
                RecoveryOutcome::StillAlive(_) => {
                    panic!("{label}: expected RecoveredExit, got StillAlive");
                }
            }
        }
    }

    struct ChildGuard(Option<Child>);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn silent_peer_helper_for_2551() {
        let Ok(sock_path) = std::env::var("RVISOR_TEST_2551_SILENT_SOCK") else {
            return;
        };
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).expect("bind silent test socket");
        let _accepted = listener.accept();
        thread::sleep(Duration::from_secs(30));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn probe_reattach_kills_unresponsive_child_and_respects_start_ticks_on_pid_reuse() {
        let tmp = TempDir::new("rvisor-2551-kill-unresponsive");

        // 1. Spawn a real child holding no responsive control socket, record its (pid, start_ticks),
        //    and verify recovery SIGKILLs it before returning Killed.
        let mut child = ChildGuard(Some(
            Command::new("sh")
                .args(["-c", "sleep 30"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn sleep child"),
        ));
        let pid = child.0.as_ref().unwrap().id();
        let ticks = process_start_ticks(pid).expect("child start ticks");
        let mut active = sample_active(&tmp.0, 20);
        active.process_pid = pid;
        active.process_start_ticks = ticks;

        let RecoveryOutcome::RecoveredExit {
            record,
            consume_exit_journal,
        } = probe_and_reattach_with_version(&active, rvisor_protocol::PROTOCOL_VERSION)
        else {
            panic!("expected RecoveredExit for unresponsive child");
        };
        assert_eq!(record.job_id, active.job_id);
        assert_eq!(record.reason, ExitReason::Killed);
        assert!(!consume_exit_journal);
        assert!(
            process_start_ticks(pid).is_none(),
            "unresponsive process pid {pid} must be dead before recovery returns Killed"
        );
        let status = child.0.take().unwrap().wait().expect("reap killed child");
        assert_eq!(status.signal(), Some(9), "expected SIGKILL, got {status:?}");

        // 2. PID-reuse safety: if recorded start_ticks does not match the live process at `pid`,
        //    recovery must NOT kill that unrelated process.
        let other = ChildGuard(Some(
            Command::new("sh")
                .args(["-c", "sleep 30"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn unrelated child"),
        ));
        let other_pid = other.0.as_ref().unwrap().id();
        let other_ticks = process_start_ticks(other_pid).expect("unrelated start ticks");
        let mut stale_active = sample_active(&tmp.0, 21);
        stale_active.process_pid = other_pid;
        stale_active.process_start_ticks = other_ticks.wrapping_add(12_345);

        let _ = probe_and_reattach_with_version(&stale_active, rvisor_protocol::PROTOCOL_VERSION);
        let still_alive = process_start_ticks(other_pid) == Some(other_ticks);
        drop(other);
        assert!(
            still_alive,
            "recovery must not signal a reused PID whose /proc/<pid>/stat starttime does not match"
        );

        // 3. SO_PEERCRED fallback: a separate process listening on control_socket_path that
        //    accepts our connection and never answers QueryStatus is killed even when
        //    active.process_pid == 0.
        let silent_active = sample_active(&tmp.0, 22);
        let test_exe = std::env::current_exe().expect("current_exe");
        let mut silent = ChildGuard(Some(
            Command::new(&test_exe)
                .args([
                    "--exact",
                    "supervisor::tests::silent_peer_helper_for_2551",
                    "--nocapture",
                ])
                .env(
                    "RVISOR_TEST_2551_SILENT_SOCK",
                    &silent_active.control_socket_path,
                )
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn silent peer child"),
        ));
        let silent_pid = silent.0.as_ref().unwrap().id();
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while !silent_active.control_socket_path.exists() {
            assert!(
                Instant::now() < wait_deadline,
                "silent peer helper never bound control socket"
            );
            thread::sleep(Duration::from_millis(10));
        }

        let RecoveryOutcome::RecoveredExit {
            record,
            consume_exit_journal,
        } = probe_and_reattach_with_version(&silent_active, rvisor_protocol::PROTOCOL_VERSION)
        else {
            panic!("expected RecoveredExit for silent socket peer");
        };
        assert_eq!(record.job_id, silent_active.job_id);
        assert_eq!(record.reason, ExitReason::Killed);
        assert!(!consume_exit_journal);
        assert!(
            process_start_ticks(silent_pid).is_none(),
            "silent socket peer pid {silent_pid} must be dead before recovery returns Killed"
        );
        let status = silent
            .0
            .take()
            .unwrap()
            .wait()
            .expect("reap killed silent peer");
        assert_eq!(status.signal(), Some(9), "expected SIGKILL, got {status:?}");
    }

    fn make_supervisor_test_shared(dir: &Path) -> Arc<WorkerShared> {
        WorkerShared::new_standalone(
            1,
            dir.join("blobs"),
            dir.join("journal"),
            crate::exposure::ExposureConfig::from_worker_flags(false, 0, None, None),
            Arc::new(crate::exposure::LocalSnapshotBackend),
        )
        .expect("create standalone WorkerShared")
    }

    fn make_test_launch_spec(
        tmp: &Path,
        seq: u64,
        control: Arc<SandboxControl>,
        child: Child,
        worker_stream: UnixStream,
    ) -> (FreshLaunchSpec, std::net::TcpStream) {
        use std::net::{TcpListener, TcpStream};
        let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let cp_client = TcpStream::connect(cp_listener.local_addr().unwrap()).unwrap();
        let (cp_server, _) = cp_listener.accept().unwrap();
        let _ = cp_server.set_read_timeout(Some(Duration::from_secs(5)));
        let reply_writer = Arc::new(FrameWriter::with_protocol_version(
            cp_client,
            PROTOCOL_VERSION,
        ));
        let job_id = JobId::new(1, seq);
        let attempt = Attempt(1);
        let epoch = PlacementEpoch(1);
        let socket_path = tmp.join(format!("s-1-{seq:x}-1.sock"));
        let exit_journal_path = tmp.join(format!("s-1-{seq:x}-1.exit"));
        let item = SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id: [seq as u8; 16],
            job_id,
            tenant_id: 1,
            attempt,
            epoch,
            limits: JobLimits {
                cpu_millis: 500,
                memory_mib: 64,
            },
            mode: rvisor_protocol::SpawnMode::Clone,
            runtime: JobRuntime::Rvisor,
            source: SpawnSource::ColdBoot { spec: BlobId::ZERO },
            deadline_unix_ms: now_unix_ms() + 30_000,
            environment_id: 0,
            mesh_ids: [0; 4],
        };
        let prestarted = PrestartedWarden::for_test(
            child,
            worker_stream,
            socket_path.clone(),
            exit_journal_path.clone(),
        );
        let spec = FreshLaunchSpec {
            item,
            worker_id: 1,
            correlation_id: seq,
            reply_writer,
            control,
            socket_path,
            exit_journal_path,
            blob_dir: tmp.join("blobs"),
            runtime: JobRuntime::Rvisor,
            warden_bin: PathBuf::from("/nonexistent/warden"),
            inherit_warden_stdout: false,
            warden_protocol_version: PROTOCOL_VERSION,
            max_warden_protocol_version: PROTOCOL_VERSION,
            prestarted: Some(prestarted),
            console: None,
            job_dir: None,
        };
        (spec, cp_server)
    }

    fn encode_warden_msg(msg: &WardenControlMessage, corr: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_warden_frame_with_version(&mut bytes, PROTOCOL_VERSION, msg, corr).unwrap();
        bytes
    }

    fn trickle_bytes(stream: &mut UnixStream, bytes: &[u8], step_delay: Duration) {
        use std::io::Write;
        for b in bytes {
            if stream.write_all(&[*b]).is_err() {
                break;
            }
            thread::sleep(step_delay);
        }
    }

    #[test]
    fn try_read_followup_exited_decodes_reply_split_across_two_reads() {
        use std::io::Write;
        let (mut worker_stream, mut peer_stream) = UnixStream::pair().unwrap();
        let expected = ExitRecord {
            record_version: RECORD_VERSION,
            job_id: JobId::new(2, 19),
            reason: ExitReason::Exited,
            worker_id: 1,
            epoch: PlacementEpoch(4),
            attempt: Attempt(2),
            exit_code: 17,
            exited_at_unix_ms: 1_700_000_000_000,
            cpu_usec_total: 100,
            mem_byte_ms_total: 200,
        };
        let frame = encode_warden_msg(&WardenControlMessage::Exited(expected), 9);
        let split = frame.len() / 2;

        let sender = thread::spawn(move || {
            peer_stream.write_all(&frame[..split]).unwrap();
            thread::sleep(Duration::from_millis(15));
            peer_stream.write_all(&frame[split..]).unwrap();
        });

        let mut reader = WardenFrameReader::new();
        let got =
            try_read_followup_exited(&mut worker_stream, &mut reader, Duration::from_millis(500));
        sender.join().unwrap();
        assert_eq!(got, Some(expected));
    }

    #[test]
    fn split_error_and_ready_frames_across_create_deadline_fail_at_deadline() {
        let tmp = TempDir::new("rvisor-2211-split-create");
        let shared = make_supervisor_test_shared(&tmp.0);

        // 1. Error frame (~120 bytes -> ~480 ms at 1 byte / 4 ms) trickled across a 60 ms deadline.
        // 2. Ready frame (17 bytes -> ~170 ms at 1 byte / 10 ms) trickled across a 60 ms deadline.
        for (seq, label, msg, byte_delay) in [
            (
                101u64,
                "split-error",
                WardenControlMessage::Error {
                    code: -5,
                    message: "x".repeat(96),
                },
                Duration::from_millis(4),
            ),
            (
                102u64,
                "split-ready",
                WardenControlMessage::Ready,
                Duration::from_millis(10),
            ),
        ] {
            let (worker_stream, mut peer_stream) = UnixStream::pair().unwrap();
            let child = Command::new("sleep")
                .arg("30")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn sleep");
            let control = Arc::new(SandboxControl::new());
            let (mut spec, _cp_server) =
                make_test_launch_spec(&tmp.0, seq, control, child, worker_stream);
            let frame = encode_warden_msg(&msg, seq);
            let total_trickle = byte_delay * (frame.len() as u32);
            let deadline_budget = Duration::from_millis(60);
            assert!(
                total_trickle > deadline_budget + Duration::from_millis(80),
                "{label}: trickle ({total_trickle:?}) must clearly outlast deadline ({deadline_budget:?})"
            );

            let peer = thread::spawn(move || {
                let _ = peer_stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut r = WardenFrameReader::new();
                let _ = r.read_next(&mut peer_stream);
                trickle_bytes(&mut peer_stream, &frame, byte_delay);
            });

            let start_deadline = Instant::now() + deadline_budget;
            let outcome = try_launch_warden_until_ready(
                &shared,
                &mut spec,
                JobRuntime::Rvisor,
                None,
                &[],
                &[],
                start_deadline,
                false,
            );
            let finished_at = Instant::now();

            match outcome {
                LaunchAttemptOutcome::TerminalFailure {
                    child,
                    code: -1,
                    message,
                } => {
                    let _guard = ChildGuard(child);
                    assert_eq!(message, CREATE_DEADLINE_PASSED, "{label}: wrong message");
                }
                _ => panic!("{label}: expected TerminalFailure with create deadline"),
            }
            let overshoot = finished_at.saturating_duration_since(start_deadline);
            assert!(
                overshoot < total_trickle - deadline_budget,
                "{label}: launch held past deadline by {overshoot:?} (trickle tail {:?})",
                total_trickle - deadline_budget
            );
            peer.join().unwrap();
        }
    }

    #[test]
    fn split_ready_decoded_after_create_deadline_is_rejected_by_post_decode_check() {
        use std::io::Write;
        let tmp = TempDir::new("rvisor-2211-post-ready-deadline");
        let shared = make_supervisor_test_shared(&tmp.0);
        let (worker_stream, mut peer_stream) = UnixStream::pair().unwrap();
        let child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let control = Arc::new(SandboxControl::new());
        let (mut spec, _cp_server) =
            make_test_launch_spec(&tmp.0, 103, control, child, worker_stream);

        let frame = encode_warden_msg(&WardenControlMessage::Ready, 103);
        let split = frame.len() / 2;
        let start_deadline = Instant::now() + Duration::from_millis(120);

        let peer = thread::spawn(move || {
            let _ = peer_stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut r = WardenFrameReader::new();
            let _ = r.read_next(&mut peer_stream);
            // Send first half at `start_deadline - 8 ms` so the worker wakes, checks the
            // top-of-loop deadline while still before it, and re-enters `read_once` with a
            // 20 ms read timeout spanning `start_deadline`. Sending the second half at
            // `start_deadline + 2 ms` guarantees `read_once` decodes `Ready` just past the
            // deadline so only the post-`Ready` deadline check can reject it.
            let first_half_at = start_deadline - Duration::from_millis(8);
            while Instant::now() < first_half_at {
                thread::sleep(Duration::from_millis(1));
            }
            let _ = peer_stream.write_all(&frame[..split]);
            let release = start_deadline + Duration::from_millis(2);
            while Instant::now() < release {
                thread::sleep(Duration::from_millis(1));
            }
            let _ = peer_stream.write_all(&frame[split..]);
        });

        let outcome = try_launch_warden_until_ready(
            &shared,
            &mut spec,
            JobRuntime::Rvisor,
            None,
            &[],
            &[],
            start_deadline,
            false,
        );
        peer.join().unwrap();

        match outcome {
            LaunchAttemptOutcome::TerminalFailure {
                child,
                code: -1,
                message,
            } => {
                let _guard = ChildGuard(child);
                assert_eq!(message, CREATE_DEADLINE_PASSED);
            }
            _ => panic!("expected post-Ready create deadline check to reject Ready"),
        }
    }

    #[test]
    fn terminate_before_ready_with_split_frame_across_grace_fails_at_grace() {
        let tmp = TempDir::new("rvisor-2211-term-before-ready");
        let shared = make_supervisor_test_shared(&tmp.0);

        for (seq, label, msg, byte_delay) in [
            (
                104u64,
                "term-split-error",
                WardenControlMessage::Error {
                    code: -5,
                    message: "y".repeat(96),
                },
                Duration::from_millis(4),
            ),
            (
                105u64,
                "term-split-ready",
                WardenControlMessage::Ready,
                Duration::from_millis(25),
            ),
        ] {
            let (worker_stream, mut peer_stream) = UnixStream::pair().unwrap();
            let child = Command::new("sleep")
                .arg("30")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn sleep");
            let control = Arc::new(SandboxControl::new());
            let control_term = Arc::clone(&control);
            let (mut spec, _cp_server) =
                make_test_launch_spec(&tmp.0, seq, control, child, worker_stream);
            let frame = encode_warden_msg(&msg, seq);
            let total_trickle = byte_delay * (frame.len() as u32);
            let grace = Duration::from_millis(20);

            let peer = thread::spawn(move || {
                let _ = peer_stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut r = WardenFrameReader::new();
                let _ = r.read_next(&mut peer_stream);
                let _ = control_term.request_terminate(grace.as_millis() as u32);
                trickle_bytes(&mut peer_stream, &frame, byte_delay);
            });

            let start_deadline = Instant::now() + Duration::from_secs(10);
            let started = Instant::now();
            let outcome = try_launch_warden_until_ready(
                &shared,
                &mut spec,
                JobRuntime::Rvisor,
                None,
                &[],
                &[],
                start_deadline,
                false,
            );
            let elapsed = started.elapsed();

            match outcome {
                LaunchAttemptOutcome::TerminalFailure {
                    child,
                    code: -1,
                    message,
                } => {
                    let _guard = ChildGuard(child);
                    assert!(
                        message.contains("terminated before warden became ready"),
                        "{label}: unexpected message `{message}`"
                    );
                }
                _ => panic!("{label}: expected TerminalFailure for terminate before ready"),
            }
            assert!(
                elapsed < total_trickle,
                "{label}: terminate held for {elapsed:?}, past trickle {total_trickle:?}"
            );
            peer.join().unwrap();
        }
    }

    #[test]
    fn running_job_split_frame_across_terminate_grace_is_killed_promptly() {
        let tmp = TempDir::new("rvisor-2211-running-split-term");
        let shared = make_supervisor_test_shared(&tmp.0);
        let (worker_stream, mut peer_stream) = UnixStream::pair().unwrap();
        let child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let active = sample_active(&tmp.0, 106);
        let write_half = worker_stream.try_clone().unwrap();
        let control = Arc::new(SandboxControl::with_stream_and_version(
            write_half,
            PROTOCOL_VERSION,
        ));
        control.mark_ready();
        shared.register_live_sandbox(
            active.clone(),
            Arc::clone(&control),
            rvisor_protocol::PreemptionOutcome::Terminate,
            0,
            false,
            false,
        );

        let frame = encode_warden_msg(
            &WardenControlMessage::Error {
                code: -1,
                message: "z".repeat(120),
            },
            106,
        );
        let byte_delay = Duration::from_millis(4);
        let total_trickle = byte_delay * (frame.len() as u32);
        let grace_ms = 60u32;

        let peer = thread::spawn(move || {
            let _ = peer_stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut r = WardenFrameReader::new();
            let _ = r.read_next(&mut peer_stream);
            trickle_bytes(&mut peer_stream, &frame, byte_delay);
        });

        let started = Instant::now();
        let _ = control.request_terminate(grace_ms);
        monitor_warden_until_exit(
            Arc::clone(&shared),
            active.clone(),
            Some(child),
            worker_stream,
            WardenFrameReader::new(),
            Arc::clone(&control),
        );
        let elapsed = started.elapsed();
        peer.join().unwrap();

        assert!(
            elapsed < total_trickle / 2,
            "running job terminate held for {elapsed:?} (full trickle {total_trickle:?})"
        );
        let persisted = shared.load_journal_for_test().unwrap();
        assert_eq!(persisted.exit_outbox.len(), 1);
        assert_eq!(persisted.exit_outbox[0].record.job_id, active.job_id);
        assert_eq!(persisted.exit_outbox[0].record.reason, ExitReason::Killed);
    }

    #[test]
    fn child_exit_wins_over_expired_terminate_grace_and_live_child_is_killed() {
        use rvisor_warden_control::ExitJournal;
        let tmp = TempDir::new("rvisor-2211-exit-vs-grace");

        // Case 1: child writes its exit journal and exits cleanly while the socket stays silent
        // across a short terminate grace (5 ms < 20 ms poll), so on the next wake BOTH child
        // exit and terminate-grace expiry are true. Real child exit must win over forced_kill.
        {
            let shared = make_supervisor_test_shared(&tmp.0.join("exited"));
            let (worker_stream, _peer_stream) = UnixStream::pair().unwrap();
            let active = sample_active(&tmp.0.join("exited"), 107);
            let real_exit = ExitRecord {
                record_version: RECORD_VERSION,
                job_id: active.job_id,
                reason: ExitReason::Exited,
                worker_id: active.worker_id,
                epoch: active.epoch,
                attempt: active.attempt,
                exit_code: 7,
                exited_at_unix_ms: now_unix_ms(),
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            };
            ExitJournal::write_atomic(&active.exit_journal_path, &real_exit).unwrap();
            let child = Command::new("sh")
                .args(["-c", "exit 0"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn short-lived child");
            let write_half = worker_stream.try_clone().unwrap();
            let control = Arc::new(SandboxControl::with_stream_and_version(
                write_half,
                PROTOCOL_VERSION,
            ));
            control.mark_ready();
            shared.register_live_sandbox(
                active.clone(),
                Arc::clone(&control),
                rvisor_protocol::PreemptionOutcome::Terminate,
                0,
                false,
                false,
            );
            let _ = control.request_terminate(5);
            // Wait past the actual `terminate_deadline()` (which includes
            // `TERMINATE_HARD_KILL_SLACK` = 100 ms) and wait for the child to exit so that
            // BOTH `child.try_wait()` and `Instant::now() >= terminate_deadline` are true when
            // `monitor_warden_until_exit` runs its first check.
            let term_deadline = control
                .terminate_deadline()
                .expect("terminate deadline set");
            while Instant::now() < term_deadline + Duration::from_millis(5) {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(
                Instant::now() >= term_deadline,
                "terminate deadline must already be expired before entering monitor_warden_until_exit"
            );

            monitor_warden_until_exit(
                Arc::clone(&shared),
                active.clone(),
                Some(child),
                worker_stream,
                WardenFrameReader::new(),
                control,
            );
            let persisted = shared.load_journal_for_test().unwrap();
            assert_eq!(persisted.exit_outbox.len(), 1);
            assert_eq!(persisted.exit_outbox[0].record.reason, ExitReason::Exited);
            assert_eq!(persisted.exit_outbox[0].record.exit_code, 7);
        }

        // Case 2: child stays alive past the expired terminate grace -> force-killed as Killed/-9.
        {
            let shared = make_supervisor_test_shared(&tmp.0.join("alive"));
            let (worker_stream, _peer_stream) = UnixStream::pair().unwrap();
            let active = sample_active(&tmp.0.join("alive"), 108);
            let child = Command::new("sleep")
                .arg("30")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn live child");
            let write_half = worker_stream.try_clone().unwrap();
            let control = Arc::new(SandboxControl::with_stream_and_version(
                write_half,
                PROTOCOL_VERSION,
            ));
            control.mark_ready();
            shared.register_live_sandbox(
                active.clone(),
                Arc::clone(&control),
                rvisor_protocol::PreemptionOutcome::Terminate,
                0,
                false,
                false,
            );
            let _ = control.request_terminate(20);

            monitor_warden_until_exit(
                Arc::clone(&shared),
                active.clone(),
                Some(child),
                worker_stream,
                WardenFrameReader::new(),
                control,
            );
            let persisted = shared.load_journal_for_test().unwrap();
            assert_eq!(persisted.exit_outbox.len(), 1);
            assert_eq!(persisted.exit_outbox[0].record.reason, ExitReason::Killed);
            assert_eq!(persisted.exit_outbox[0].record.exit_code, -9);
        }
    }
}
