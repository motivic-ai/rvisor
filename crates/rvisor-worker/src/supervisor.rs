#![forbid(unsafe_code)]

//! Per-sandbox `rvisor-warden` process supervision, Unix control-socket
//! management, and restart re-attach recovery.

use std::fs;
use std::io;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    BlobId, ExitReason, ExitRecord, RECORD_VERSION, ReadyOutcome, SpawnItem, SpawnReadyEvent,
    WorkerId, WorkerMessage,
};
use rvisor_warden_control::{
    WardenControlMessage, WardenStartColdBoot, WardenStatus, WardenTerminate,
};

use crate::journal::{ActiveSandboxRecord, now_unix_ms, read_exit_journal};
use crate::wire::{FrameRead, FrameWriter, WardenFrameReader, write_warden_frame};
use crate::worker::WorkerShared;

const WARDEN_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REATTACH_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const MONITOR_IDLE_POLL: Duration = Duration::from_millis(50);
const MONITOR_TERMINATING_POLL: Duration = Duration::from_millis(20);
const CHILD_EXIT_GRACE_AFTER_MSG: Duration = Duration::from_millis(500);
const TERMINATE_HARD_KILL_SLACK: Duration = Duration::from_millis(100);

/// Result of routing a `TerminateRequest` to a sandbox's [`SandboxControl`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum TerminateDelivery {
    Delivered,
    AlreadyGone,
}

#[derive(Default)]
struct SandboxControlInner {
    write_stream: Option<UnixStream>,
    pending_terminate: Option<u32>,
    terminate_deadline: Option<Instant>,
    terminated: bool,
    closed: bool,
}

/// Shared handle allowing `TerminateRequest` handlers to signal a supervised
/// warden concurrently without blocking the worker's control-plane read loop.
#[derive(Default)]
pub struct SandboxControl {
    inner: Mutex<SandboxControlInner>,
}

impl SandboxControl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_stream(stream: UnixStream) -> Self {
        Self {
            inner: Mutex::new(SandboxControlInner {
                write_stream: Some(stream),
                ..SandboxControlInner::default()
            }),
        }
    }

    /// Attach the connected control socket write half and flush any queued
    /// termination request that arrived while the warden was still starting.
    pub fn attach_stream(&self, mut stream: UnixStream) -> io::Result<()> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(grace_ms) = guard.pending_terminate.take() {
            let msg = WardenControlMessage::Terminate(WardenTerminate { grace_ms });
            write_warden_frame(&mut stream, &msg, 2)?;
        }
        guard.write_stream = Some(stream);
        Ok(())
    }

    /// Deliver `WardenControlMessage::Terminate` (or queue it if the warden is
    /// still starting) and arm the hard-kill grace deadline.
    pub fn request_terminate(&self, grace_ms: u32) -> TerminateDelivery {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return TerminateDelivery::AlreadyGone;
        }
        let deadline =
            Instant::now() + Duration::from_millis(u64::from(grace_ms)) + TERMINATE_HARD_KILL_SLACK;
        guard.terminate_deadline = Some(match guard.terminate_deadline {
            Some(existing) => existing.min(deadline),
            None => deadline,
        });
        guard.terminated = true;

        if let Some(ref mut stream) = guard.write_stream {
            let msg = WardenControlMessage::Terminate(WardenTerminate { grace_ms });
            match write_warden_frame(stream, &msg, 2) {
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

    pub fn mark_closed(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        guard.write_stream = None;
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
/// `QueryStatus` and either re-attaches or synthesizes a terminal `ExitRecord`.
pub fn probe_and_reattach(active: &ActiveSandboxRecord) -> RecoveryOutcome {
    if let Some(rec) = read_exit_journal(&active.exit_journal_path) {
        return RecoveryOutcome::RecoveredExit {
            record: rec,
            consume_exit_journal: true,
        };
    }

    if let Ok(mut stream) = UnixStream::connect(&active.control_socket_path) {
        let _ = stream.set_read_timeout(Some(REATTACH_PROBE_TIMEOUT));
        let _ = stream.set_write_timeout(Some(REATTACH_PROBE_TIMEOUT));
        let mut reader = WardenFrameReader::new();
        if write_warden_frame(&mut stream, &WardenControlMessage::QueryStatus, 1).is_ok() {
            match reader.read_next(&mut stream) {
                Ok(FrameRead::Frame(
                    _,
                    WardenControlMessage::Status(WardenStatus::Running | WardenStatus::Idle),
                )) => {
                    if let Ok(write_stream) = stream.try_clone() {
                        let control = Arc::new(SandboxControl::with_stream(write_stream));
                        return RecoveryOutcome::StillAlive(ReattachedWarden {
                            record: active.clone(),
                            read_stream: stream,
                            reader,
                            control,
                        });
                    }
                }
                Ok(FrameRead::Frame(_, WardenControlMessage::Exited(rec))) => {
                    return RecoveryOutcome::RecoveredExit {
                        record: rec,
                        consume_exit_journal: true,
                    };
                }
                Ok(FrameRead::Frame(_, WardenControlMessage::Status(WardenStatus::Exited))) => {
                    // Wait briefly for the warden to finish its atomic exit-journal rename.
                    let deadline = Instant::now() + Duration::from_millis(200);
                    while Instant::now() < deadline {
                        if let Some(rec) = read_exit_journal(&active.exit_journal_path) {
                            return RecoveryOutcome::RecoveredExit {
                                record: rec,
                                consume_exit_journal: true,
                            };
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    return RecoveryOutcome::RecoveredExit {
                        record: synthesized_exit(active, ExitReason::Exited, 0),
                        consume_exit_journal: false,
                    };
                }
                _ => {}
            }
        }
    }

    // Re-check exit journal in case the warden finished exiting during the connect probe.
    if let Some(rec) = read_exit_journal(&active.exit_journal_path) {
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
    pub item: SpawnItem,
    pub spec_blob: BlobId,
    pub image_blob: BlobId,
    pub worker_id: WorkerId,
    pub lease_deadline_ms: u64,
    pub socket_path: PathBuf,
    pub exit_journal_path: PathBuf,
    pub warden_bin: PathBuf,
    pub blob_dir: PathBuf,
    pub correlation_id: u64,
    pub reply_writer: Arc<FrameWriter>,
    pub control: Arc<SandboxControl>,
}

/// Spawn a dedicated supervisor thread for a newly admitted sandbox.
pub fn spawn_fresh_supervisor(shared: Arc<WorkerShared>, spec: FreshLaunchSpec) {
    let name = format!(
        "warden-{}-{}",
        spec.item.sandbox_id.shard, spec.item.sandbox_id.sequence
    );
    let res = thread::Builder::new().name(name).spawn(move || {
        run_fresh_supervisor(shared, spec);
    });
    if let Err(err) = res {
        eprintln!("rvisor-worker: failed to spawn supervisor thread: {err}");
    }
}

/// Spawn a dedicated supervisor thread for a live warden re-attached on restart.
pub fn spawn_reattached_supervisor(shared: Arc<WorkerShared>, reattached: ReattachedWarden) {
    let name = format!(
        "reattach-{}-{}",
        reattached.record.sandbox_id.shard, reattached.record.sandbox_id.sequence
    );
    let res = thread::Builder::new().name(name).spawn(move || {
        monitor_warden_until_exit(
            shared,
            reattached.record,
            None,
            reattached.read_stream,
            reattached.reader,
            reattached.control,
        );
    });
    if let Err(err) = res {
        eprintln!("rvisor-worker: failed to spawn reattach supervisor thread: {err}");
    }
}

fn run_fresh_supervisor(shared: Arc<WorkerShared>, spec: FreshLaunchSpec) {
    let _ = fs::remove_file(&spec.socket_path);
    let _ = fs::remove_file(&spec.exit_journal_path);

    let mut child = match Command::new(&spec.warden_bin)
        .arg("--control-socket")
        .arg(&spec.socket_path)
        .arg("--blob-dir")
        .arg(&spec.blob_dir)
        .arg("--exit-journal")
        .arg(&spec.exit_journal_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(c) => c,
        Err(err) => {
            fail_startup(
                &shared,
                &spec,
                None,
                -1,
                format!(
                    "failed to spawn warden `{}`: {err}",
                    spec.warden_bin.display()
                ),
            );
            return;
        }
    };

    let mut stream = match connect_warden_socket(&spec.socket_path, &mut child, &spec.control) {
        Ok(s) => s,
        Err((code, msg)) => {
            fail_startup(&shared, &spec, Some(child), code, msg);
            return;
        }
    };

    let start_msg = WardenControlMessage::StartColdBoot(WardenStartColdBoot {
        sandbox_id: spec.item.sandbox_id,
        worker_id: spec.worker_id,
        attempt: spec.item.attempt,
        epoch: spec.item.epoch,
        spec_blob: spec.spec_blob,
        image_blob: spec.image_blob,
        lease_deadline_ms: spec.lease_deadline_ms,
    });
    if let Err(err) = write_warden_frame(&mut stream, &start_msg, 1) {
        fail_startup(
            &shared,
            &spec,
            Some(child),
            -1,
            format!("failed to send StartColdBoot: {err}"),
        );
        return;
    }

    let write_half = match stream.try_clone() {
        Ok(s) => s,
        Err(err) => {
            fail_startup(
                &shared,
                &spec,
                Some(child),
                -1,
                format!("failed to clone warden socket: {err}"),
            );
            return;
        }
    };
    if let Err(err) = spec.control.attach_stream(write_half) {
        fail_startup(
            &shared,
            &spec,
            Some(child),
            -1,
            format!("failed to attach warden control stream: {err}"),
        );
        return;
    }

    let _ = stream.set_read_timeout(Some(MONITOR_TERMINATING_POLL));
    let mut reader = WardenFrameReader::new();

    // Wait for `Ready` (or `Error` / premature exit / termination).
    loop {
        match reader.read_next(&mut stream) {
            Ok(FrameRead::Frame(_, WardenControlMessage::Ready)) => {
                let endpoint = spec.socket_path.to_string_lossy().into_owned();
                shared.mark_sandbox_running(
                    spec.item.sandbox_id,
                    spec.item.request_id,
                    spec.item.attempt,
                    spec.item.epoch,
                    endpoint.clone(),
                );
                let ready_event = WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
                    request_id: spec.item.request_id,
                    sandbox_id: spec.item.sandbox_id,
                    attempt: spec.item.attempt,
                    epoch: spec.item.epoch,
                    outcome: ReadyOutcome::Ready {
                        control_endpoint: endpoint,
                    },
                });
                let _ = spec.reply_writer.send(&ready_event, spec.correlation_id);
                break;
            }
            Ok(FrameRead::Frame(_, WardenControlMessage::Error { code, message })) => {
                fail_startup(&shared, &spec, Some(child), code, message);
                return;
            }
            Ok(FrameRead::Frame(_, WardenControlMessage::Exited(rec))) => {
                let _ = wait_child_with_grace(Some(child), CHILD_EXIT_GRACE_AFTER_MSG);
                spec.control.mark_closed();
                let failed_event = WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
                    request_id: spec.item.request_id,
                    sandbox_id: spec.item.sandbox_id,
                    attempt: spec.item.attempt,
                    epoch: spec.item.epoch,
                    outcome: ReadyOutcome::Failed {
                        code: rec.exit_code,
                        message: format!("warden exited before ready ({:?})", rec.reason),
                    },
                });
                let _ = spec.reply_writer.send(&failed_event, spec.correlation_id);
                shared.record_sandbox_exit(rec, &spec.socket_path, &spec.exit_journal_path);
                return;
            }
            Ok(FrameRead::Frame(_, _)) => continue,
            Ok(FrameRead::Timeout) => {
                if let Some(deadline) = spec.control.terminate_deadline()
                    && Instant::now() >= deadline
                {
                    fail_startup(
                        &shared,
                        &spec,
                        Some(child),
                        -1,
                        "terminated before warden became ready".into(),
                    );
                    return;
                }
                if let Ok(Some(status)) = child.try_wait() {
                    let (code, msg) = format_premature_exit(status);
                    fail_startup(&shared, &spec, None, code, msg);
                    return;
                }
            }
            Ok(FrameRead::Eof) => {
                fail_startup(
                    &shared,
                    &spec,
                    Some(child),
                    -1,
                    "warden closed control socket before Ready".into(),
                );
                return;
            }
            Err(err) => {
                fail_startup(
                    &shared,
                    &spec,
                    Some(child),
                    -1,
                    format!("warden control socket read error before Ready: {err}"),
                );
                return;
            }
        }
    }

    let active_rec = ActiveSandboxRecord {
        sandbox_id: spec.item.sandbox_id,
        request_id: spec.item.request_id,
        attempt: spec.item.attempt,
        epoch: spec.item.epoch,
        worker_id: spec.worker_id,
        limits: spec.item.limits,
        deadline_unix_ms: spec.item.deadline_unix_ms,
        control_socket_path: spec.socket_path,
        exit_journal_path: spec.exit_journal_path,
    };

    monitor_warden_until_exit(
        shared,
        active_rec,
        Some(child),
        stream,
        reader,
        spec.control,
    );
}

fn connect_warden_socket(
    socket_path: &Path,
    child: &mut Child,
    control: &SandboxControl,
) -> Result<UnixStream, (i32, String)> {
    let deadline = Instant::now() + WARDEN_CONNECT_TIMEOUT;
    let mut backoff = Duration::from_millis(1);
    loop {
        match UnixStream::connect(socket_path) {
            Ok(stream) => return Ok(stream),
            Err(err) => {
                if let Ok(Some(status)) = child.try_wait() {
                    return Err(format_premature_exit(status));
                }
                if let Some(term_deadline) = control.terminate_deadline()
                    && Instant::now() >= term_deadline
                {
                    return Err((-1, "terminated before warden bound control socket".into()));
                }
                if Instant::now() >= deadline {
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

fn fail_startup(
    shared: &WorkerShared,
    spec: &FreshLaunchSpec,
    child: Option<Child>,
    code: i32,
    message: String,
) {
    spec.control.mark_closed();
    if let Some(mut c) = child {
        let _ = c.kill();
        let _ = c.wait();
    }
    let _ = fs::remove_file(&spec.socket_path);
    let _ = fs::remove_file(&spec.exit_journal_path);

    shared.record_startup_failure(
        spec.item.sandbox_id,
        spec.item.request_id,
        spec.item.attempt,
        spec.item.epoch,
        code,
        message.clone(),
    );

    let failed_event = WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
        request_id: spec.item.request_id,
        sandbox_id: spec.item.sandbox_id,
        attempt: spec.item.attempt,
        epoch: spec.item.epoch,
        outcome: ReadyOutcome::Failed { code, message },
    });
    let _ = spec.reply_writer.send(&failed_event, spec.correlation_id);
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
        let poll = if control.terminate_deadline().is_some() {
            MONITOR_TERMINATING_POLL
        } else {
            MONITOR_IDLE_POLL
        };
        let _ = read_stream.set_read_timeout(Some(poll));

        match reader.read_next(&mut read_stream) {
            Ok(FrameRead::Frame(_, WardenControlMessage::Exited(rec))) => {
                socket_exit = Some(rec);
                break;
            }
            Ok(FrameRead::Frame(_, WardenControlMessage::Status(WardenStatus::Exited))) => {
                break;
            }
            Ok(FrameRead::Frame(_, _)) => continue,
            Ok(FrameRead::Eof) | Err(_) => break,
            Ok(FrameRead::Timeout) => {
                if let Some(c) = child.as_mut()
                    && let Ok(Some(status)) = c.try_wait()
                {
                    child_status = Some(status);
                    child = None;
                    // Drain one immediate read in case `Exited` was buffered just before exit.
                    let _ = read_stream.set_read_timeout(Some(Duration::from_millis(5)));
                    if let Ok(FrameRead::Frame(_, WardenControlMessage::Exited(rec))) =
                        reader.read_next(&mut read_stream)
                    {
                        socket_exit = Some(rec);
                    }
                    break;
                }
                if child.is_some()
                    && let Some(deadline) = control.terminate_deadline()
                    && Instant::now() >= deadline
                {
                    forced_kill = true;
                    if let Some(mut c) = child.take() {
                        let _ = c.kill();
                        child_status = c.wait().ok();
                    }
                    break;
                }
            }
        }
    }

    control.mark_closed();
    if child.is_some() {
        child_status = wait_child_with_grace(child, CHILD_EXIT_GRACE_AFTER_MSG).or(child_status);
    }

    let exit_record = if let Some(rec) = socket_exit {
        rec
    } else if let Some(rec) = read_exit_journal(&active.exit_journal_path) {
        rec
    } else if forced_kill {
        synthesized_exit(&active, ExitReason::Killed, -9)
    } else if let Some(status) = child_status {
        if let Some(sig) = status.signal() {
            synthesized_exit(&active, ExitReason::Signaled, sig)
        } else if let Some(code) = status.code() {
            if code == 0 {
                synthesized_exit(&active, ExitReason::Exited, 0)
            } else {
                synthesized_exit(&active, ExitReason::Failed, code)
            }
        } else {
            synthesized_exit(&active, ExitReason::Killed, -1)
        }
    } else if control.was_terminated() {
        synthesized_exit(&active, ExitReason::Killed, -9)
    } else {
        synthesized_exit(&active, ExitReason::Failed, -1)
    };

    shared.record_sandbox_exit(
        exit_record,
        &active.control_socket_path,
        &active.exit_journal_path,
    );
}

fn wait_child_with_grace(child: Option<Child>, grace: Duration) -> Option<ExitStatus> {
    let mut c = child?;
    let deadline = Instant::now() + grace;
    loop {
        match c.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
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
        sandbox_id: active.sandbox_id,
        reason,
        worker_id: active.worker_id,
        epoch: active.epoch,
        attempt: active.attempt,
        exit_code,
        exited_at_unix_ms: now_unix_ms(),
    }
}
