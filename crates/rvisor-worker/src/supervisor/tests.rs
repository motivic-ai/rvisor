use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    BlobId, ExitReason, ExitRecord, JobRuntime, PROTOCOL_VERSION, RECORD_VERSION, SpawnItem,
    SpawnSource,
};
use rvisor_warden_control::{WardenControlMessage, WardenStatus};

use super::launch::{LaunchAttemptOutcome, try_launch_warden_until_ready};
use super::*;
use crate::PrestartedWarden;
use crate::wire::{FrameWriter, write_warden_frame_with_version};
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
    let got = try_read_followup_exited(&mut worker_stream, &mut reader, Duration::from_millis(500));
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
    let (mut spec, _cp_server) = make_test_launch_spec(&tmp.0, 103, control, child, worker_stream);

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
