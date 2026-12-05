#![forbid(unsafe_code)]

//! Per-sandbox `rvisor-warden` process supervision, Unix control-socket
//! management, and restart re-attach recovery.

mod control;
mod launch;
mod recovery;
mod sanitize;
mod spec_io;

#[cfg(test)]
mod tests;

use std::fs;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ExitStatus};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{ExitReason, ExitRecord, JobRuntime, RECORD_VERSION};
use rvisor_warden_control::{RuntimeControlMessage, RuntimeStatus};

use crate::journal::{ActiveSandboxRecord, now_unix_ms, read_exit_journal};
pub use control::{MaintenanceDelivery, SandboxControl, TerminateDelivery};
#[cfg(test)]
pub(crate) use launch::rollback_fresh_supervisor_spawn_failure;
pub use launch::{FreshLaunchSpec, spawn_fresh_supervisor, spawn_reattached_supervisor};
pub use recovery::{
    ReattachedWarden, RecoveryOutcome, probe_and_reattach, probe_and_reattach_with_version,
};
pub(crate) use sanitize::sanitize_startup_error;

pub(super) fn exit_record_matches_active(rec: &ExitRecord, active: &ActiveSandboxRecord) -> bool {
    rec.job_id == active.job_id && rec.attempt == active.attempt && rec.epoch == active.epoch
}

pub(super) fn read_exit_journal_for_active(active: &ActiveSandboxRecord) -> Option<ExitRecord> {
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
pub(super) fn peer_pid_of_unix_stream(stream: &UnixStream) -> u32 {
    rustix::net::sockopt::socket_peercred(stream)
        .ok()
        .and_then(|cred| u32::try_from(cred.pid.as_raw_nonzero().get()).ok())
        .unwrap_or(0)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn peer_pid_of_unix_stream(_stream: &UnixStream) -> u32 {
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

pub(super) fn ensure_unresponsive_process_terminated(
    active: &ActiveSandboxRecord,
    connected_peer_pid: u32,
) {
    if active.process_pid != 0 {
        kill_verified_process(active.process_pid, active.process_start_ticks);
    }
    if connected_peer_pid != 0 && connected_peer_pid != active.process_pid {
        kill_verified_process(connected_peer_pid, 0);
    }
}
use crate::stage_trace;
use crate::wire::{FrameRead, WardenFrameReader};
use crate::worker::WorkerShared;

pub(super) const WARDEN_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const WARDEN_WRITE_TIMEOUT: Duration = Duration::from_millis(500);
pub(super) const FENCE_NOTIFY_WRITE_TIMEOUT: Duration = Duration::from_millis(25);
pub(super) const RENEW_WRITE_TIMEOUT: Duration = Duration::from_millis(100);
pub(super) const RESIZE_WRITE_TIMEOUT: Duration = Duration::from_millis(100);
pub(super) const REATTACH_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
pub(super) const EXITED_FOLLOWUP_TIMEOUT: Duration = Duration::from_millis(200);
pub(crate) const EXIT_JOURNAL_GRACE_WAIT: Duration = Duration::from_millis(200);
pub(super) const EXIT_JOURNAL_POLL_STEP: Duration = Duration::from_millis(10);
pub(super) const MONITOR_IDLE_POLL: Duration = Duration::from_millis(25);
pub(super) const MONITOR_TERMINATING_POLL: Duration = Duration::from_millis(20);
pub(super) const CREATE_DEADLINE_PASSED: &str =
    "warden did not become ready before the create deadline";
pub(super) const CHILD_EXIT_GRACE_AFTER_MSG: Duration = Duration::from_millis(500);
pub(super) const TERMINATE_HARD_KILL_SLACK: Duration = Duration::from_millis(100);
/// `rvisor-warden`'s code for a spec it cannot load.
pub(super) const SPEC_LOAD_FAILED: i32 = -10;
pub(super) const BARE_GROUP_KILL_WAIT: Duration = Duration::from_millis(100);
/// Maximum encoded byte length accepted when the worker reads a cold-boot spec index blob
/// for job options (such as `net_policy`).
///
/// Every bounded field of a cold-boot spec with its single image ref sums to well under
/// 1 MiB (~136 KiB across the envelope header, ref, `cwd`, `user`, `net_policy`, and up to
/// 16 `volume_mounts`), and the API's 64 KiB inline `argv`/`env` cap keeps API-built specs
/// well under this limit too. Because `rvisor-blob` leaves `argv`/`env` unbounded, a
/// pre-stored spec whose `argv`/`env` pushes the blob past 1 MiB is refused by the worker.
pub const MAX_COLD_BOOT_SPEC_BYTES: u64 = 1024 * 1024;

pub(super) fn monitor_warden_until_exit(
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
            Ok(FrameRead::Frame(_, RuntimeControlMessage::Exited(rec))) => {
                if exit_record_matches_active(&rec, &active) {
                    stage_trace::emit("warden_exited", rec.job_id);
                    socket_exit = Some(rec);
                }
                break;
            }
            Ok(FrameRead::Frame(_, RuntimeControlMessage::Status(RuntimeStatus::Exited))) => {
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
                RuntimeControlMessage::HelloAck {
                    negotiated_protocol_version,
                },
            )) => {
                control.apply_negotiated_version(negotiated_protocol_version);
                control.flush_pending_resize();
                continue;
            }
            Ok(FrameRead::Frame(_, RuntimeControlMessage::RenewLeaseAck)) => {
                control.record_renew_ack();
                continue;
            }
            Ok(FrameRead::Frame(_, RuntimeControlMessage::NotifyMaintenanceAck)) => {
                control.note_maintenance_ack();
                continue;
            }
            Ok(FrameRead::Frame(_, RuntimeControlMessage::GuestReady)) => {
                control.mark_guest_ready();
                stage_trace::emit("guest_ready", active.job_id);
                continue;
            }
            Ok(FrameRead::Frame(hdr, RuntimeControlMessage::SnapshotCommitted(c))) => {
                control.complete_snapshot(hdr.correlation_id, Ok(c));
                continue;
            }
            Ok(FrameRead::Frame(hdr, RuntimeControlMessage::Error { code, message })) => {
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
pub(super) fn kill_supervised(
    control: &SandboxControl,
    runtime: JobRuntime,
    child: Option<Child>,
) -> Option<ExitStatus> {
    let grace = match runtime {
        JobRuntime::Bare if control.notify_fence_terminate() => BARE_GROUP_KILL_WAIT,
        JobRuntime::Bare | JobRuntime::Warden | JobRuntime::Vivid => Duration::ZERO,
    };
    wait_child_with_grace(child, grace)
}

pub(super) fn try_read_followup_exited_for_active(
    stream: &mut UnixStream,
    reader: &mut WardenFrameReader,
    active: &ActiveSandboxRecord,
    timeout: Duration,
) -> Option<ExitRecord> {
    let rec = try_read_followup_exited(stream, reader, timeout)?;
    exit_record_matches_active(&rec, active).then_some(rec)
}

pub(super) fn try_read_followup_exited(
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
            Ok(FrameRead::Frame(_, RuntimeControlMessage::Exited(rec))) => return Some(rec),
            Ok(FrameRead::Frame(_, _)) => continue,
            Ok(FrameRead::Timeout | FrameRead::Eof) | Err(_) => return None,
        }
    }
}

pub(super) fn wait_for_exit_journal_for_active(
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

pub(super) fn wait_child_with_grace(child: Option<Child>, grace: Duration) -> Option<ExitStatus> {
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

pub(super) fn format_premature_exit(status: ExitStatus) -> (i32, String) {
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

pub(super) fn synthesized_exit(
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
