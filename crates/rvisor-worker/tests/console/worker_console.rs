#[cfg(target_os = "linux")]
use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::console::{
    CONSOLE_RESIZE, CONSOLE_STDIN, CONSOLE_STDIN_EOF, put_console_frame,
};
#[cfg(target_os = "linux")]
use rvisor_protocol::{
    AdmitDecision, Attempt, JobLimits, JobRuntime, ReadyOutcome, SpawnBatch, SpawnItem, SpawnMode,
    SpawnSource,
};
use rvisor_protocol::{
    ConsoleStatus, ExitReason, JobId, LeaderTerm, LeaseTerm, PlacementEpoch, TerminateRequest,
    TerminateStatus, WorkerMessage,
};

use crate::harness::{
    EPOCH, LEADER, LEASE, MIB, Seen, TempDir, WAIT, launcher, pattern, setup, start_worker,
};
#[cfg(target_os = "linux")]
use crate::harness::{Worker, send_msg};

#[test]
fn replay_echo_eof_and_exit_after_the_last_byte() {
    let (_tmp, _cp, mut w) = setup("rvisor-console-echo", "echo", 0, &[]);
    let job = JobId::new(1, 1);
    w.spawn(job);

    let mut c = w.attach(job, 0);
    let mut seen = Seen::default();
    c.until_output(&mut seen, b"hello$ ");
    assert_eq!(seen.starts, [0]);
    assert_eq!(seen.output, b"hello$ ");

    c.send(CONSOLE_STDIN, b"abc\n");
    c.until_output(&mut seen, b"abc\n");
    c.send(99, b"unknown frames are skipped");
    c.send(CONSOLE_RESIZE, &[24, 0, 80, 0]);
    c.send(CONSOLE_STDIN, b"x");
    c.until_output(&mut seen, b"x");

    let mut second = w.attach(job, 3);
    let mut seen2 = Seen::default();
    second.until_output(&mut seen2, b"x");
    assert_eq!(seen2.starts, [3]);
    assert_eq!(seen2.output, b"lo$ abc\nx");

    c.send(CONSOLE_STDIN_EOF, &[]);
    c.send(CONSOLE_STDIN, b"after eof is dropped");
    let rest = c.drain_all();
    seen.output.extend_from_slice(&rest.output);
    assert_eq!(seen.output, b"hello$ abc\nxbye\n");
    assert_eq!(rest.exit, Some((ExitReason::Exited, 7)));
    assert_eq!(rest.after_exit, 0);
    assert_eq!(second.drain_all().exit, Some((ExitReason::Exited, 7)));

    let rec = w.wait_exit(job);
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 7));

    let all = b"hello$ abc\nxbye\n".to_vec();
    assert_eq!(
        w.read_output(job, 0, LEASE, EPOCH),
        (ConsoleStatus::Ok, 0, all.clone())
    );
    assert_eq!(
        w.read_output(job, 11, LEASE, EPOCH),
        (ConsoleStatus::Ok, 11, all[11..].to_vec())
    );
    assert_eq!(
        w.read_output(job, 1000, LEASE, EPOCH),
        (ConsoleStatus::Ok, all.len() as u64, Vec::new())
    );
    let late = w.attach(job, 0).drain_all();
    assert_eq!(
        (late.starts, late.output, late.exit),
        (vec![0], all, Some((ExitReason::Exited, 7)))
    );

    let not_found = (ConsoleStatus::NotFound, 0, Vec::new());
    assert_eq!(w.read_output(job, 0, LeaseTerm(4), EPOCH), not_found);
    assert_eq!(w.read_output(job, 0, LEASE, PlacementEpoch(9)), not_found);
    assert_eq!(w.read_output(JobId::new(1, 77), 0, LEASE, EPOCH), not_found);
    assert_eq!(
        w.attach_with(job, 0, LeaderTerm(2)).err(),
        Some(ConsoleStatus::NotFound)
    );
}

#[test]
fn attach_never_advances_the_leader_term() {
    let (_tmp, _cp, mut w) = setup("rvisor-console-term", "noread", 0, &[]);
    let job = JobId::new(1, 1);
    w.spawn(job);
    let mut c = w
        .attach_with(job, 0, LeaderTerm(1_000))
        .expect("higher term attaches");
    let mut seen = Seen::default();
    c.until_output(&mut seen, b"ready\n");
    let (_, reply) = w.rpc(WorkerMessage::TerminateRequest(TerminateRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        grace_ms: 1_000,
    }));
    assert!(
        matches!(reply, WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered),
        "{reply:?}"
    );
    assert_eq!(c.drain_all().exit, Some((ExitReason::Killed, -9)));
    w.wait_exit(job);
}

#[test]
fn attach_behind_the_ring_starts_at_the_oldest_byte_kept() {
    let bulk = 3 * MIB + 12_345;
    let (_tmp, _cp, mut w) = setup("rvisor-console-ring", "bulk", bulk, &[]);
    let job = JobId::new(1, 1);
    w.spawn(job);
    w.wait_exit(job);
    let first = (bulk - MIB) as u64;
    let seen = w.attach(job, 5).drain_all();
    assert_eq!(seen.starts, [first]);
    assert!(seen.output == pattern(first as usize, MIB), "ring content");
    assert_eq!(seen.exit, Some((ExitReason::Exited, 3)));
    let (status, offset, data) = w.read_output(job, 0, LEASE, EPOCH);
    assert_eq!(
        (status, offset, data.len()),
        (ConsoleStatus::Ok, first, MIB)
    );
}

#[test]
fn a_client_that_stops_reading_blocks_neither_the_guest_nor_the_worker() {
    let bulk = 16 * MIB;
    let tmp = TempDir::new("rvisor-console-slow");
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let bulk_warden = launcher(&tmp.0, "bulk", bulk);
    let mut w = start_worker(&tmp, &cp, &bulk_warden, &[]);
    let job = JobId::new(1, 1);

    w.spawn(job);
    let mut stalled = w.attach(job, 0);
    stalled.s.set_read_timeout(Some(WAIT)).unwrap();
    let t0 = Instant::now();
    let rec = w.wait_exit(job);
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 3));
    assert!(
        t0.elapsed() < WAIT,
        "guest was held up by a client that does not read"
    );

    let seen = stalled.drain_all();
    assert_eq!(seen.exit, Some((ExitReason::Exited, 3)));
    assert!(
        seen.starts.len() >= 2,
        "a client that fell behind is told: {:?}",
        seen.starts
    );
    let tail = (bulk - MIB) as u64;
    assert!(seen.starts.last().copied().unwrap() <= tail);
    assert!(seen.output.ends_with(&pattern(bulk - 4096, 4096)));
}

#[test]
fn stdin_to_a_guest_that_does_not_read_is_bounded() {
    let (_tmp, _cp, mut w) = setup("rvisor-console-flood", "noread", 0, &[]);
    let job = JobId::new(1, 1);
    w.spawn(job);
    let mut flood = w.attach(job, 0);
    let mut seen = Seen::default();
    flood.until_output(&mut seen, b"ready\n");
    let mut writer = flood.s.try_clone().unwrap();
    writer
        .set_write_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let flooder = thread::spawn(move || {
        let mut frame = Vec::new();
        put_console_frame(&mut frame, CONSOLE_STDIN, &[b'y'; 65536]);
        let mut sent = 0usize;
        while sent < 256 * MIB && writer.write_all(&frame).is_ok() {
            sent += frame.len();
        }
        sent
    });
    let sent = flooder.join().unwrap();
    assert!(sent < 64 * MIB, "worker buffered {sent} bytes of stdin");

    let t0 = Instant::now();
    let (status, _, data) = w.read_output(job, 0, LEASE, EPOCH);
    assert_eq!(
        (status, data.as_slice()),
        (ConsoleStatus::Ok, &b"ready\n"[..])
    );
    let mut other = w.attach(job, 6);
    assert!(t0.elapsed() < Duration::from_secs(2));
    let (_, reply) = w.rpc(WorkerMessage::TerminateRequest(TerminateRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        grace_ms: 1_000,
    }));
    assert!(
        matches!(reply, WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered)
    );
    assert_eq!(other.drain_all().exit, Some((ExitReason::Killed, -9)));
    w.wait_exit(job);
}

#[test]
fn exit_is_not_held_by_a_descendant_that_keeps_stdout_open() {
    let (_tmp, _cp, mut w) = setup("rvisor-console-linger", "linger", 0, &[]);
    let job = JobId::new(1, 1);
    w.spawn(job);
    let mut c = w.attach(job, 0);
    let t0 = Instant::now();
    let seen = c.drain_all();
    assert_eq!(seen.output, b"spawned\n");
    assert_eq!(seen.exit, Some((ExitReason::Exited, 0)));
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    w.wait_exit(job);
}

#[test]
fn prestarted_wardens_carry_their_console_to_the_job() {
    let (_tmp, _cp, mut w) = setup(
        "rvisor-console-pool",
        "echo",
        0,
        &["--warden-pool-size", "2"],
    );
    thread::sleep(Duration::from_millis(300));
    for seq in 1..=3 {
        let job = JobId::new(1, seq);
        w.spawn(job);
        let mut c = w.attach(job, 0);
        let mut seen = Seen::default();
        c.until_output(&mut seen, b"hello$ ");
        c.send(CONSOLE_STDIN, format!("job {seq}\n").as_bytes());
        c.send(CONSOLE_STDIN_EOF, &[]);
        let rest = c.drain_all();
        seen.output.extend_from_slice(&rest.output);
        assert_eq!(seen.output, format!("hello$ job {seq}\nbye\n").as_bytes());
        assert_eq!(rest.exit, Some((ExitReason::Exited, 7)));
        w.wait_exit(job);
    }
}

#[test]
fn a_restarted_worker_has_no_console_for_the_wardens_it_reattaches() {
    let tmp = TempDir::new("rvisor-console-restart");
    let warden = launcher(&tmp.0, "noread", 0);
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut w1 = start_worker(&tmp, &cp, &warden, &[]);
    let job = JobId::new(1, 1);
    w1.spawn(job);
    let mut seen = Seen::default();
    w1.attach(job, 0).until_output(&mut seen, b"ready\n");
    drop(w1);

    let mut w2 = start_worker(&tmp, &cp, &warden, &[]);
    let deadline = Instant::now() + WAIT;
    loop {
        match w2.attach_with(job, 0, LEADER) {
            Err(ConsoleStatus::NoConsole) => break,
            Err(ConsoleStatus::NotFound) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20))
            }
            other => panic!("expected NoConsole, got {:?}", other.err()),
        }
    }
    assert_eq!(
        w2.read_output(job, 0, LEASE, EPOCH).0,
        ConsoleStatus::NoConsole
    );
    let (_, reply) = w2.rpc(WorkerMessage::TerminateRequest(TerminateRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        grace_ms: 1_000,
    }));
    assert!(
        matches!(reply, WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered)
    );
    w2.wait_exit(job);
    assert_eq!(
        w2.read_output(job, 0, LEASE, EPOCH).0,
        ConsoleStatus::NoConsole
    );
}

#[test]
fn inherit_warden_stdout_keeps_working_without_a_console() {
    let (_tmp, _cp, mut w) = setup(
        "rvisor-console-inherit",
        "noread",
        0,
        &["--inherit-warden-stdout"],
    );
    let job = JobId::new(1, 1);
    w.spawn(job);
    assert_eq!(
        w.attach_with(job, 0, LEADER).err(),
        Some(ConsoleStatus::NoConsole)
    );
    let (_, reply) = w.rpc(WorkerMessage::TerminateRequest(TerminateRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        grace_ms: 1_000,
    }));
    assert!(matches!(reply, WorkerMessage::TerminateResponse(_)));
    w.wait_exit(job);
}

#[cfg(target_os = "linux")]
#[test]
fn no_descriptor_leak_over_spawn_attach_exit_cycles() {
    let (_tmp, _cp, mut w) = setup("rvisor-console-fds", "echo", 0, &[]);
    let cycle = |w: &mut Worker, seq: u64| {
        let job = JobId::new(1, seq);
        w.spawn(job);
        let mut c = w.attach(job, 0);
        c.send(CONSOLE_STDIN_EOF, &[]);
        assert_eq!(c.drain_all().exit, Some((ExitReason::Exited, 7)));
        w.wait_exit(job);
    };
    cycle(&mut w, 1);
    thread::sleep(Duration::from_millis(300));
    let before = w.open_fds();
    for seq in 2..=201 {
        cycle(&mut w, seq);
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut after = w.open_fds();
    while after > before && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
        after = w.open_fds();
    }
    assert!(
        after <= before,
        "worker fds grew from {before} to {after} over 200 jobs"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn bare_job_has_no_console_on_attach_or_output() {
    use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};

    let (tmp, _cp, mut w) = setup("rvisor-console-bare", "noread", 0, &[]);
    let store = LocalDirStore::open(tmp.0.join("blobs")).expect("open blob dir");
    let (image, _) = store
        .put_data(&fs::read("/bin/sh").expect("read /bin/sh"))
        .expect("put image");
    let (spec, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image,
            argv: vec!["sh".into(), "-c".into(), "echo hi; sleep 30".into()],
            env: vec!["PATH=/usr/bin:/bin".into()],
            tty: false,
            options: Default::default(),
        })
        .expect("put bare spec");

    let job = JobId::new(1, 55);
    let mut request_id = [0u8; 16];
    request_id[..8].copy_from_slice(&job.sequence.to_le_bytes());
    request_id[8] = job.shard as u8;
    let item = SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id,
        job_id: job,
        attempt: Attempt(1),
        epoch: EPOCH,
        source: SpawnSource::Bare { spec },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Bare,
        limits: JobLimits {
            cpu_millis: 100,
            memory_mib: 64,
        },
        deadline_unix_ms: 4_000_000_000_000,
        tenant_id: 1,
        environment_id: 0,
        mesh_ids: [0; 4],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    };
    send_msg(
        &mut w.cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LEADER,
            lease_term: LEASE,
            items: vec![item],
        }),
        job.sequence,
    );
    match w.next_reply() {
        WorkerMessage::SpawnAdmitReply(r) => assert_eq!(r.decision, AdmitDecision::Admitted),
        other => panic!("expected SpawnAdmitReply, got {other:?}"),
    }
    match w.next_reply() {
        WorkerMessage::SpawnReadyEvent(ev) => {
            assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }), "{ev:?}")
        }
        other => panic!("expected SpawnReadyEvent, got {other:?}"),
    }

    assert_eq!(
        w.attach_with(job, 0, LEADER).err(),
        Some(ConsoleStatus::NoConsole)
    );
    assert_eq!(
        w.read_output(job, 0, LEASE, EPOCH),
        (ConsoleStatus::NoConsole, 0, Vec::new())
    );

    // Cleanly terminate the bare job so no sleep process lingers, and verify
    // exited bare jobs also report NoConsole.
    let (_, reply) = w.rpc(WorkerMessage::TerminateRequest(TerminateRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        grace_ms: 0,
    }));
    assert!(
        matches!(reply, WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered),
        "{reply:?}"
    );
    w.wait_exit(job);

    assert_eq!(
        w.attach_with(job, 0, LEADER).err(),
        Some(ConsoleStatus::NoConsole)
    );
    assert_eq!(
        w.read_output(job, 0, LEASE, EPOCH),
        (ConsoleStatus::NoConsole, 0, Vec::new())
    );
}
