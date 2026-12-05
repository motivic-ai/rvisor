use std::fs;
use std::os::unix::net::UnixListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use rvisor_protocol::{Attempt, ExitReason, ExitRecord, JobId, PlacementEpoch, RECORD_VERSION};
use rvisor_warden_control::{RuntimeControlMessage, RuntimeStatus};

use crate::supervisor::{RecoveryOutcome, probe_and_reattach, probe_and_reattach_with_version};
use crate::wire::{FrameRead, WardenFrameReader, write_warden_frame};

use super::{TempDir, sample_active};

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
        let FrameRead::Frame(hdr, RuntimeControlMessage::QueryStatus) =
            reader.read_next(&mut stream).unwrap()
        else {
            panic!("expected QueryStatus");
        };
        // Match real rvisor-warden-control: Status(Exited) followed immediately by Exited(rec).
        write_warden_frame(
            &mut stream,
            &RuntimeControlMessage::Status(RuntimeStatus::Exited),
            hdr.correlation_id,
        )
        .unwrap();
        write_warden_frame(
            &mut stream,
            &RuntimeControlMessage::Exited(expected),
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
        let FrameRead::Frame(hdr, RuntimeControlMessage::QueryStatus) =
            reader.read_next(&mut stream).unwrap()
        else {
            panic!("expected QueryStatus");
        };
        write_warden_frame(
            &mut stream,
            &RuntimeControlMessage::Status(RuntimeStatus::Exited),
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
        let FrameRead::Frame(hdr, RuntimeControlMessage::QueryStatus) =
            reader.read_next(&mut stream).unwrap()
        else {
            panic!("expected QueryStatus");
        };
        write_warden_frame(
            &mut stream,
            &RuntimeControlMessage::Status(RuntimeStatus::Idle),
            hdr.correlation_id,
        )
        .unwrap();
        if let Ok(FrameRead::Frame(_, RuntimeControlMessage::Terminate(term))) =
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

#[cfg(target_os = "linux")]
#[test]
fn probe_reattach_kills_unresponsive_child_and_respects_start_ticks_on_pid_reuse() {
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    use crate::supervisor::process_start_ticks;

    use super::ChildGuard;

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
