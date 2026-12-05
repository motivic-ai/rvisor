use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, BlobId, ExitReason, ExitRecord, JobId, JobLimits, JobRuntime, PROTOCOL_VERSION,
    PlacementEpoch, RECORD_VERSION, SpawnItem, SpawnSource,
};
use rvisor_warden_control::WardenControlMessage;

use crate::PrestartedWarden;
use crate::journal::now_unix_ms;
use crate::supervisor::launch::{LaunchAttemptOutcome, try_launch_warden_until_ready};
use crate::supervisor::{
    CREATE_DEADLINE_PASSED, FreshLaunchSpec, SandboxControl, monitor_warden_until_exit,
    try_read_followup_exited,
};
use crate::wire::{FrameWriter, WardenFrameReader, write_warden_frame_with_version};
use crate::worker::WorkerShared;

use super::{ChildGuard, TempDir, sample_active};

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
        sealed_secrets: Vec::new(),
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
        pager_sock: None,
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
