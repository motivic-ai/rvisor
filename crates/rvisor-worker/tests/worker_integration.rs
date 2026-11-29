#![forbid(unsafe_code)]

//! Black-box integration tests for Package N4 (`rvisor-worker` bundle) using a
//! self-reexecing fake warden helper speaking real `WardenControlMessage` frames
//! over Unix domain sockets.

use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, CancelRequest, CancelStatus, DrainRequest,
    ExitReason, ExitRecord, FrameHeader, HashAlgorithm, HostProbe, JoinResponse, LeaderTerm,
    LeaseTerm, PlacementEpoch, RECORD_VERSION, ReadyOutcome, RefusalReason, SandboxId,
    SandboxLimits, SpawnBatch, SpawnItem, SpawnMode, SpawnSource, TerminateRequest,
    TerminateStatus, WardenControlMessage, WardenStatus, WorkerMessage,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn child");
        Self(Some(child))
    }

    fn kill_and_reap(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn wait_with_output(mut self) -> std::process::Output {
        self.0
            .take()
            .expect("child already taken")
            .wait_with_output()
            .expect("wait_with_output")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

/// Write a POSIX shell launcher that `exec`s this test binary in fake-warden mode.
/// Because `exec` replaces the shell, `rvisor-worker` owns the fake warden PID directly.
fn write_fake_warden_launcher(dir: &Path, mode: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    let script_path = dir.join(format!("fake-warden-{mode}.sh"));
    let script = format!(
        "#!/bin/sh\n\
         SOCK=\"\"\n\
         BLOB=\"\"\n\
         JOURNAL=\"\"\n\
         while [ $# -gt 0 ]; do\n\
           case \"$1\" in\n\
             --control-socket) SOCK=\"$2\"; shift 2 ;;\n\
             --blob-dir) BLOB=\"$2\"; shift 2 ;;\n\
             --exit-journal) JOURNAL=\"$2\"; shift 2 ;;\n\
             *) shift ;;\n\
           esac\n\
         done\n\
         export RVISOR_FAKE_WARDEN_CONTROL_SOCKET=\"$SOCK\"\n\
         export RVISOR_FAKE_WARDEN_BLOB_DIR=\"$BLOB\"\n\
         export RVISOR_FAKE_WARDEN_EXIT_JOURNAL=\"$JOURNAL\"\n\
         export RVISOR_FAKE_WARDEN_MODE=\"{mode}\"\n\
         exec \"{}\" --exact fake_warden_helper_mode --nocapture\n",
        exe.display()
    );
    fs::write(&script_path, script).expect("write fake warden launcher");
    let mut perms = fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).expect("chmod launcher");
    script_path
}

fn accept_with_timeout(listener: &TcpListener, timeout: Duration) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                return stream;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("worker did not connect within {timeout:?}: {e}"),
        }
    }
}

fn read_worker_frame(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read frame header");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode frame header");
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).expect("read frame payload");
    full.extend_from_slice(&payload);
    WorkerMessage::decode_frame(&full).expect("decode WorkerMessage")
}

fn write_worker_msg(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    stream
        .write_all(&msg.encode_frame(corr).unwrap())
        .expect("write WorkerMessage");
}

fn accept_and_join(cp: &TcpListener, worker_id: u64, lease_term: u64) -> (TcpStream, HostProbe) {
    let mut conn = accept_with_timeout(cp, Duration::from_secs(3));
    let (hdr, msg) = read_worker_frame(&mut conn);
    let probe = match msg {
        WorkerMessage::JoinRequest(req) => req.probe,
        other => panic!("expected JoinRequest, got {other:?}"),
    };
    let resp = WorkerMessage::JoinResponse(JoinResponse {
        worker_id,
        lease_term: LeaseTerm(lease_term),
        lease_duration_ms: 30_000,
        fence_margin_ms: 5_000,
        tunnel_key: [0x24; 32],
        telemetry_interval_ms: 500,
    });
    write_worker_msg(&mut conn, &resp, hdr.correlation_id);
    (conn, probe)
}

fn make_spawn_item(
    request_id: [u8; 16],
    seq: u64,
    attempt: u32,
    cpu_millis: u32,
    memory_mib: u32,
) -> SpawnItem {
    SpawnItem {
        request_id,
        sandbox_id: SandboxId::new(1, seq),
        attempt: Attempt(attempt),
        epoch: PlacementEpoch(1),
        source: SpawnSource::ColdBoot {
            spec: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0xAA; 32],
            ),
            image: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
                [0xBB; 32],
            ),
        },
        mode: SpawnMode::Clone,
        spec_digest: [0xAA; 32],
        limits: SandboxLimits {
            cpu_millis,
            memory_mib,
        },
        deadline_unix_ms: 4_000_000_000_000,
    }
}

fn spawn_worker(
    cp_addr: SocketAddr,
    blob_dir: &Path,
    journal_dir: &Path,
    warden_bin: &Path,
    addr_file: Option<&Path>,
) -> ChildGuard {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-worker"));
    cmd.arg("--control-plane")
        .arg(cp_addr.to_string())
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--blob-dir")
        .arg(blob_dir)
        .arg("--journal-dir")
        .arg(journal_dir)
        .arg("--warden-bin")
        .arg(warden_bin);
    if let Some(af) = addr_file {
        cmd.arg("--addr-file").arg(af);
    }
    ChildGuard::spawn(&mut cmd)
}

fn wait_for_file(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.is_file() {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("file {} did not appear within {timeout:?}", path.display());
}

// ============================================================================
// Fake Warden Helper Process (invoked via shell launcher `exec`)
// ============================================================================

#[test]
fn fake_warden_helper_mode() {
    let Ok(sock_path) = std::env::var("RVISOR_FAKE_WARDEN_CONTROL_SOCKET") else {
        // Normal `cargo test` run: nothing to do.
        return;
    };
    let blob_dir = PathBuf::from(std::env::var("RVISOR_FAKE_WARDEN_BLOB_DIR").unwrap());
    let exit_journal = PathBuf::from(std::env::var("RVISOR_FAKE_WARDEN_EXIT_JOURNAL").unwrap());
    let mode = std::env::var("RVISOR_FAKE_WARDEN_MODE").unwrap_or_default();

    run_fake_warden(Path::new(&sock_path), &blob_dir, &exit_journal, &mode);
}

fn read_warden_frame(stream: &mut UnixStream) -> Option<WardenControlMessage> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    let mut read = 0;
    while read < hdr_buf.len() {
        match stream.read(&mut hdr_buf[read..]) {
            Ok(0) => return None,
            Ok(n) => read += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    let hdr = FrameHeader::decode(&hdr_buf).ok()?;
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).ok()?;
    full.extend_from_slice(&payload);
    WardenControlMessage::decode_frame(&full)
        .ok()
        .map(|(_, m)| m)
}

fn write_warden_msg(stream: &mut UnixStream, msg: &WardenControlMessage, corr: u64) {
    let _ = stream.write_all(&msg.encode_frame(corr).unwrap());
}

fn write_exit_journal_atomic(path: &Path, rec: &ExitRecord) {
    let bytes = rec.encode().unwrap();
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(format!(".tmp.{}", std::process::id()));
    let tmp_path = PathBuf::from(tmp);
    {
        let mut f = File::create(&tmp_path).expect("create tmp exit journal");
        f.write_all(&bytes).expect("write tmp exit journal");
        f.sync_all().expect("sync tmp exit journal");
    }
    fs::rename(&tmp_path, path).expect("rename exit journal");
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn run_fake_warden(sock_path: &Path, blob_dir: &Path, exit_journal: &Path, mode: &str) {
    // Hard safety cap so no fake warden can ever linger if a parent test panics.
    let hard_deadline = Instant::now() + Duration::from_secs(15);

    let _ = fs::remove_file(sock_path);
    let listener = UnixListener::bind(sock_path).expect("fake warden bind unix socket");
    listener.set_nonblocking(true).unwrap();

    // Accept initial connection from worker.
    let mut conn = loop {
        assert!(Instant::now() < hard_deadline, "fake warden accept timeout");
        match listener.accept() {
            Ok((s, _)) => {
                s.set_nonblocking(false).unwrap();
                break s;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
            Err(e) => panic!("fake warden accept failed: {e}"),
        }
    };

    // Expect StartColdBoot.
    let start = match read_warden_frame(&mut conn) {
        Some(WardenControlMessage::StartColdBoot(s)) => s,
        other => panic!("fake warden expected StartColdBoot, got {other:?}"),
    };
    // Record observed fenced lease_deadline_ms for verification by tests.
    let _ = fs::write(
        blob_dir.join(format!("lease-ms-{}.txt", start.sandbox_id.sequence)),
        format!("{}", start.lease_deadline_ms),
    );
    let start_info = start;

    if mode == "boot_error" {
        write_warden_msg(
            &mut conn,
            &WardenControlMessage::Error {
                code: 77,
                message: "simulated cold-boot failure".into(),
            },
            1,
        );
        return;
    }

    if mode == "slow_first" && start.sandbox_id.sequence == 1 {
        thread::sleep(Duration::from_millis(450));
    }

    write_warden_msg(&mut conn, &WardenControlMessage::Ready, 1);

    if mode == "ignore_terminate" {
        // Wait for Terminate, ignore it, and let the worker's grace-period kill reap us.
        let _ = read_warden_frame(&mut conn);
        while Instant::now() < hard_deadline {
            thread::sleep(Duration::from_millis(50));
        }
        return;
    }

    if mode == "exit_on_trigger_while_down" {
        // Wait until worker drops our socket OR trigger file appears, then write exit journal.
        let trigger = blob_dir.join("trigger-exit");
        let _ = conn.set_read_timeout(Some(Duration::from_millis(20)));
        while Instant::now() < hard_deadline {
            if trigger.is_file() {
                let s = start_info;
                let rec = ExitRecord {
                    record_version: RECORD_VERSION,
                    sandbox_id: s.sandbox_id,
                    reason: ExitReason::Exited,
                    worker_id: s.worker_id,
                    epoch: s.epoch,
                    attempt: s.attempt,
                    exit_code: 42,
                    exited_at_unix_ms: now_ms(),
                };
                write_exit_journal_atomic(exit_journal, &rec);
                let _ = fs::write(blob_dir.join("exit-journal-written"), "ok");
                return;
            }
            thread::sleep(Duration::from_millis(15));
        }
        return;
    }

    // Standard / re-attachable loop: serve the current connection, and if the worker
    // disconnects (restart), loop back to accept a fresh connection from the new worker.
    let mut current_conn = Some(conn);
    while Instant::now() < hard_deadline {
        let mut s = match current_conn.take() {
            Some(stream) => stream,
            None => match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(_) => break,
            },
        };

        let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
        loop {
            if Instant::now() >= hard_deadline {
                return;
            }
            let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
            match s.read(&mut hdr_buf) {
                Ok(0) => break, // Worker disconnected; wait for re-attach.
                Ok(mut got) => {
                    while got < hdr_buf.len() {
                        match s.read(&mut hdr_buf[got..]) {
                            Ok(0) => return,
                            Ok(n) => got += n,
                            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                            Err(_) => return,
                        }
                    }
                    let hdr = FrameHeader::decode(&hdr_buf).unwrap();
                    let mut full =
                        Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
                    full.extend_from_slice(&hdr_buf);
                    let mut payload = vec![0u8; hdr.payload_len as usize];
                    s.read_exact(&mut payload).unwrap();
                    full.extend_from_slice(&payload);
                    let (_, msg) = WardenControlMessage::decode_frame(&full).unwrap();
                    match msg {
                        WardenControlMessage::QueryStatus => {
                            write_warden_msg(
                                &mut s,
                                &WardenControlMessage::Status(WardenStatus::Running),
                                hdr.correlation_id,
                            );
                        }
                        WardenControlMessage::Terminate(term) => {
                            let info = start_info;
                            let _ = fs::write(
                                blob_dir
                                    .join(format!("terminated-{}.txt", info.sandbox_id.sequence)),
                                format!("{}", term.grace_ms),
                            );
                            let rec = ExitRecord {
                                record_version: RECORD_VERSION,
                                sandbox_id: info.sandbox_id,
                                reason: ExitReason::Exited,
                                worker_id: info.worker_id,
                                epoch: info.epoch,
                                attempt: info.attempt,
                                exit_code: 0,
                                exited_at_unix_ms: now_ms(),
                            };
                            write_exit_journal_atomic(exit_journal, &rec);
                            write_warden_msg(
                                &mut s,
                                &WardenControlMessage::Exited(rec),
                                hdr.correlation_id,
                            );
                            return;
                        }
                        _ => {}
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    continue;
                }
                Err(_) => break,
            }
        }
    }
}

// ============================================================================
// Integration Tests
// ============================================================================

#[test]
fn spawn_ready_terminate_exit_ack_and_capacity_release() {
    let tmp = TempDir::new("rvisor-n4-lifecycle");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let mut worker = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn, probe) = accept_and_join(&cp, 11, 5);

    // 1. Admit a sandbox consuming all host CPU so capacity accounting is directly verified.
    let req_id = [0x11; 16];
    let item1 = make_spawn_item(req_id, 1, 1, probe.total_cpu_millis, 64);
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            items: vec![item1],
        }),
        100,
    );

    let (_, admit) = read_worker_frame(&mut conn);
    assert!(matches!(
        admit,
        WorkerMessage::SpawnAdmitReply(r)
            if r.sandbox_id == SandboxId::new(1, 1) && r.decision == AdmitDecision::Admitted
    ));

    let (_, ready) = read_worker_frame(&mut conn);
    match ready {
        WorkerMessage::SpawnReadyEvent(ev) => {
            assert_eq!(ev.sandbox_id, SandboxId::new(1, 1));
            match ev.outcome {
                ReadyOutcome::Ready { control_endpoint } => {
                    assert!(Path::new(&control_endpoint).exists());
                }
                other => panic!("expected Ready, got {other:?}"),
            }
        }
        other => panic!("expected SpawnReadyEvent, got {other:?}"),
    }

    // Verify the warden received a fenced lease deadline (<= lease_duration - fence_margin = 25_000).
    let lease_ms: u64 = fs::read_to_string(blob_dir.join("lease-ms-1.txt"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        lease_ms > 0 && lease_ms <= 25_000,
        "expected fenced lease deadline in (0, 25000], got {lease_ms}"
    );

    // 2. A second sandbox must now be refused with NoCapacity.
    let item_overflow = make_spawn_item([0x22; 16], 2, 1, 1, 1);
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            items: vec![item_overflow],
        }),
        101,
    );
    let (_, overflow_reply) = read_worker_frame(&mut conn);
    assert!(matches!(
        overflow_reply,
        WorkerMessage::SpawnAdmitReply(r)
            if r.decision == AdmitDecision::Refused(RefusalReason::NoCapacity)
    ));

    // 3. Duplicate SpawnBatch for the same (request_id, attempt) is idempotent.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            items: vec![item1],
        }),
        102,
    );
    let (_, dup_admit) = read_worker_frame(&mut conn);
    assert!(matches!(
        dup_admit,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
    ));
    let (_, dup_ready) = read_worker_frame(&mut conn);
    assert!(matches!(
        dup_ready,
        WorkerMessage::SpawnReadyEvent(ev)
            if matches!(ev.outcome, ReadyOutcome::Ready { .. })
    ));

    // 4. CancelRequest on a running sandbox reports Running (not Cancelled).
    write_worker_msg(
        &mut conn,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            request_id: req_id,
            attempt: Attempt(1),
        }),
        103,
    );
    let (_, cancel_resp) = read_worker_frame(&mut conn);
    assert!(matches!(
        cancel_resp,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Running
    ));

    // 5. TerminateRequest with wrong PlacementEpoch is rejected with StaleTerm.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            sandbox_id: SandboxId::new(1, 1),
            epoch: PlacementEpoch(99),
            grace_ms: 2_000,
        }),
        104,
    );
    let (_, stale_term_resp) = read_worker_frame(&mut conn);
    assert!(matches!(
        stale_term_resp,
        WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::StaleTerm
    ));

    // 6. Valid TerminateRequest reaches fake warden -> ExitReport -> ExitAck.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            sandbox_id: SandboxId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 2_500,
        }),
        105,
    );
    let (_, term_resp) = read_worker_frame(&mut conn);
    assert!(matches!(
        term_resp,
        WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered
    ));

    let (_, exit_msg) = read_worker_frame(&mut conn);
    match exit_msg {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.lease_term, LeaseTerm(5));
            assert_eq!(rep.record.sandbox_id, SandboxId::new(1, 1));
            assert_eq!(rep.record.reason, ExitReason::Exited);
            assert_eq!(rep.record.exit_code, 0);
            assert_eq!(rep.record.worker_id, 11);
        }
        other => panic!("expected ExitReport, got {other:?}"),
    }
    assert_eq!(
        fs::read_to_string(blob_dir.join("terminated-1.txt"))
            .unwrap()
            .trim(),
        "2500"
    );

    // Send ExitAck and confirm outbox is cleared and capacity is released.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::ExitAck {
            sandbox_id: SandboxId::new(1, 1),
        },
        106,
    );

    // Cancel on already-exited returns Exited, Terminate returns AlreadyExited.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            request_id: req_id,
            attempt: Attempt(1),
        }),
        107,
    );
    let (_, cancel_exited) = read_worker_frame(&mut conn);
    assert!(matches!(
        cancel_exited,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Exited
    ));

    write_worker_msg(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            sandbox_id: SandboxId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        108,
    );
    let (_, term_exited) = read_worker_frame(&mut conn);
    assert!(matches!(
        term_exited,
        WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::AlreadyExited
    ));

    // Capacity was released: a fresh full-CPU sandbox now admits and starts cleanly.
    let item2 = make_spawn_item([0x33; 16], 3, 1, probe.total_cpu_millis, 64);
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            items: vec![item2],
        }),
        109,
    );
    let (_, admit2) = read_worker_frame(&mut conn);
    assert!(matches!(
        admit2,
        WorkerMessage::SpawnAdmitReply(r)
            if r.sandbox_id == SandboxId::new(1, 3) && r.decision == AdmitDecision::Admitted
    ));
    let (_, ready2) = read_worker_frame(&mut conn);
    assert!(matches!(
        ready2,
        WorkerMessage::SpawnReadyEvent(ev)
            if ev.sandbox_id == SandboxId::new(1, 3)
                && matches!(ev.outcome, ReadyOutcome::Ready { .. })
    ));

    // Cleanly terminate sandbox 3 and ack before shutting down.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            sandbox_id: SandboxId::new(1, 3),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        110,
    );
    let (_, _) = read_worker_frame(&mut conn);
    let (_, _) = read_worker_frame(&mut conn);
    write_worker_msg(
        &mut conn,
        &WorkerMessage::ExitAck {
            sandbox_id: SandboxId::new(1, 3),
        },
        111,
    );

    // Drain reports 0 active and 0 pending exits.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(5),
            deadline_ms: 10_000,
        }),
        112,
    );
    let (_, drain_resp) = read_worker_frame(&mut conn);
    assert!(matches!(
        drain_resp,
        WorkerMessage::DrainResponse(r)
            if r.accepted && r.active_sandboxes == 0 && r.pending_exits == 0
    ));

    drop(conn);
    worker.kill_and_reap();
}

#[test]
fn multi_item_spawn_batch_fast_item_not_blocked_by_slow_item() {
    let tmp = TempDir::new("rvisor-n4-batch");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "slow_first");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let mut worker = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn, _) = accept_and_join(&cp, 12, 1);

    // Item 1 (seq 1) sleeps 450ms before Ready; Item 2 (seq 2) responds Ready immediately.
    let slow_item = make_spawn_item([0xA1; 16], 1, 1, 100, 32);
    let fast_item = make_spawn_item([0xA2; 16], 2, 1, 100, 32);

    let batch_start = Instant::now();
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![slow_item, fast_item],
        }),
        200,
    );

    let mut admits = Vec::new();
    let mut ready_order = Vec::new();
    let mut fast_ready_elapsed = None;

    while admits.len() < 2 || ready_order.len() < 2 {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::SpawnAdmitReply(r) => {
                assert_eq!(r.decision, AdmitDecision::Admitted);
                assert!(
                    batch_start.elapsed() < Duration::from_millis(300),
                    "SpawnAdmitReply for {:?} waited on slow startup ({:?})",
                    r.sandbox_id,
                    batch_start.elapsed()
                );
                admits.push(r.sandbox_id);
            }
            WorkerMessage::SpawnReadyEvent(ev) => {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                if ev.sandbox_id == SandboxId::new(1, 2) {
                    fast_ready_elapsed = Some(batch_start.elapsed());
                }
                ready_order.push(ev.sandbox_id);
            }
            other => panic!("unexpected frame during batch spawn: {other:?}"),
        }
    }

    assert_eq!(admits, vec![SandboxId::new(1, 1), SandboxId::new(1, 2)]);
    assert_eq!(
        ready_order,
        vec![SandboxId::new(1, 2), SandboxId::new(1, 1)],
        "fast item (seq 2) must become ready before slow item (seq 1)"
    );
    assert!(
        fast_ready_elapsed.unwrap() < Duration::from_millis(350),
        "fast item ready was delayed: {:?}",
        fast_ready_elapsed
    );

    // Cleanly terminate both sandboxes so no fake wardens remain.
    for seq in [1, 2] {
        write_worker_msg(
            &mut conn,
            &WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                sandbox_id: SandboxId::new(1, seq),
                epoch: PlacementEpoch(1),
                grace_ms: 1_000,
            }),
            200 + seq,
        );
    }
    let mut exits = 0;
    while exits < 2 {
        let (_, msg) = read_worker_frame(&mut conn);
        if let WorkerMessage::ExitReport(rep) = msg {
            write_worker_msg(
                &mut conn,
                &WorkerMessage::ExitAck {
                    sandbox_id: rep.record.sandbox_id,
                },
                210 + exits,
            );
            exits += 1;
        }
    }

    drop(conn);
    worker.kill_and_reap();
}

#[test]
fn restart_recovers_exit_journal_written_while_worker_down() {
    let tmp = TempDir::new("rvisor-n4-restart-exit");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "exit_on_trigger_while_down");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // 1. Worker 1 spawns sandbox 1 -> Ready.
    let mut worker1 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn1, _) = accept_and_join(&cp, 21, 1);

    let item = make_spawn_item([0x51; 16], 1, 1, 200, 64);
    write_worker_msg(
        &mut conn1,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(4),
            lease_term: LeaseTerm(1),
            items: vec![item],
        }),
        300,
    );
    let (_, admit) = read_worker_frame(&mut conn1);
    assert!(matches!(
        admit,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
    ));
    let (_, ready) = read_worker_frame(&mut conn1);
    assert!(matches!(
        ready,
        WorkerMessage::SpawnReadyEvent(ev) if matches!(ev.outcome, ReadyOutcome::Ready { .. })
    ));

    // 2. Kill worker 1 while the fake warden is still alive.
    drop(conn1);
    worker1.kill_and_reap();

    // 3. Trigger fake warden to write its atomic exit journal (exit_code = 42) while worker is down.
    fs::write(blob_dir.join("trigger-exit"), "go").unwrap();
    wait_for_file(
        &blob_dir.join("exit-journal-written"),
        Duration::from_secs(3),
    );

    // 4. Restart worker 2 against the SAME journal_dir.
    let mut worker2 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn2, _) = accept_and_join(&cp, 21, 2);

    // 5. Expect immediate ExitReport recovered from the warden's exit journal.
    let (_, first_report) = read_worker_frame(&mut conn2);
    match first_report {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.lease_term, LeaseTerm(2));
            assert_eq!(rep.record.sandbox_id, SandboxId::new(1, 1));
            assert_eq!(rep.record.reason, ExitReason::Exited);
            assert_eq!(rep.record.exit_code, 42);
            assert_eq!(rep.record.worker_id, 21);
        }
        other => panic!("expected recovered ExitReport on restart, got {other:?}"),
    }

    // 6. Do NOT ack the first ExitReport: verify worker retries until ExitAck arrives.
    let (_, retry_report) = read_worker_frame(&mut conn2);
    assert!(matches!(
        retry_report,
        WorkerMessage::ExitReport(rep)
            if rep.record.sandbox_id == SandboxId::new(1, 1) && rep.record.exit_code == 42
    ));

    // 7. Send ExitAck and verify outbox is now empty.
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::ExitAck {
            sandbox_id: SandboxId::new(1, 1),
        },
        301,
    );
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(2),
            deadline_ms: 5_000,
        }),
        302,
    );
    // Drain any in-flight retry that raced with ExitAck.
    loop {
        let (_, msg) = read_worker_frame(&mut conn2);
        match msg {
            WorkerMessage::DrainResponse(r) => {
                assert!(r.accepted);
                assert_eq!(r.active_sandboxes, 0);
                assert_eq!(r.pending_exits, 0);
                break;
            }
            WorkerMessage::ExitReport(_) => continue,
            other => panic!("unexpected frame waiting for DrainResponse: {other:?}"),
        }
    }

    drop(conn2);
    worker2.kill_and_reap();

    // 8. Restart worker 3 and verify acked exit is NOT re-emitted.
    let mut worker3 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn3, _) = accept_and_join(&cp, 21, 3);
    write_worker_msg(
        &mut conn3,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(3),
            deadline_ms: 5_000,
        }),
        303,
    );
    let (_, drain3) = read_worker_frame(&mut conn3);
    assert!(matches!(
        drain3,
        WorkerMessage::DrainResponse(r)
            if r.accepted && r.active_sandboxes == 0 && r.pending_exits == 0
    ));

    drop(conn3);
    worker3.kill_and_reap();
}

#[test]
fn restart_reattaches_live_warden_and_terminates() {
    let tmp = TempDir::new("rvisor-n4-reattach-live");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // 1. Worker 1 spawns sandbox 1 -> Ready.
    let mut worker1 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn1, _) = accept_and_join(&cp, 31, 1);

    let req_id = [0x61; 16];
    let item = make_spawn_item(req_id, 1, 1, 200, 64);
    write_worker_msg(
        &mut conn1,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(2),
            lease_term: LeaseTerm(1),
            items: vec![item],
        }),
        400,
    );
    let (_, _) = read_worker_frame(&mut conn1);
    let (_, ready) = read_worker_frame(&mut conn1);
    assert!(matches!(
        ready,
        WorkerMessage::SpawnReadyEvent(ev) if matches!(ev.outcome, ReadyOutcome::Ready { .. })
    ));

    // 2. Kill worker 1 while the fake warden stays alive.
    drop(conn1);
    worker1.kill_and_reap();

    // 3. Restart worker 2; it re-attaches via QueryStatus -> Status(Running).
    let mut worker2 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn2, _) = accept_and_join(&cp, 31, 2);

    // Verify CancelRequest sees the re-attached sandbox as Running.
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(2),
            lease_term: LeaseTerm(2),
            request_id: req_id,
            attempt: Attempt(1),
        }),
        401,
    );
    let (_, cancel_resp) = read_worker_frame(&mut conn2);
    assert!(matches!(
        cancel_resp,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Running
    ));

    // Terminate the re-attached sandbox through worker 2 -> ExitReport -> ExitAck.
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(2),
            lease_term: LeaseTerm(2),
            sandbox_id: SandboxId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 1_500,
        }),
        402,
    );
    let (_, term_resp) = read_worker_frame(&mut conn2);
    assert!(matches!(
        term_resp,
        WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered
    ));
    let (_, exit_rep) = read_worker_frame(&mut conn2);
    assert!(matches!(
        exit_rep,
        WorkerMessage::ExitReport(rep)
            if rep.record.sandbox_id == SandboxId::new(1, 1)
                && rep.record.reason == ExitReason::Exited
                && rep.record.exit_code == 0
    ));
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::ExitAck {
            sandbox_id: SandboxId::new(1, 1),
        },
        403,
    );

    drop(conn2);
    worker2.kill_and_reap();
}

#[test]
fn leader_term_fencing_survives_restart() {
    let tmp = TempDir::new("rvisor-n4-leader-fence");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // 1. Worker 1 advances highest_leader_term to 10 via CancelRequest.
    let mut worker1 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn1, _) = accept_and_join(&cp, 41, 1);

    write_worker_msg(
        &mut conn1,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(10),
            lease_term: LeaseTerm(1),
            request_id: [0x71; 16],
            attempt: Attempt(1),
        }),
        500,
    );
    let (_, cancel_resp) = read_worker_frame(&mut conn1);
    assert!(matches!(
        cancel_resp,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Cancelled
    ));

    // A stale LeaderTerm(9) batch on worker 1 is refused.
    write_worker_msg(
        &mut conn1,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(9),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item([0x72; 16], 1, 1, 100, 32)],
        }),
        501,
    );
    let (_, stale1) = read_worker_frame(&mut conn1);
    assert!(matches!(
        stale1,
        WorkerMessage::SpawnAdmitReply(r)
            if r.decision == AdmitDecision::Refused(RefusalReason::StaleLeaderTerm)
    ));

    // 2. Restart worker 2 on the SAME journal_dir with a fresh LeaseTerm(2).
    drop(conn1);
    worker1.kill_and_reap();

    let mut worker2 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn2, _) = accept_and_join(&cp, 41, 2);

    // Stale LeaderTerm(9) must STILL be refused after restart!
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(9),
            lease_term: LeaseTerm(2),
            items: vec![make_spawn_item([0x73; 16], 2, 1, 100, 32)],
        }),
        502,
    );
    let (_, stale2) = read_worker_frame(&mut conn2);
    assert!(matches!(
        stale2,
        WorkerMessage::SpawnAdmitReply(r)
            if r.decision == AdmitDecision::Refused(RefusalReason::StaleLeaderTerm)
    ));

    // Current LeaderTerm(10) is accepted.
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(10),
            lease_term: LeaseTerm(2),
            items: vec![make_spawn_item([0x74; 16], 3, 1, 100, 32)],
        }),
        503,
    );
    let (_, ok_admit) = read_worker_frame(&mut conn2);
    assert!(matches!(
        ok_admit,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
    ));
    let (_, ok_ready) = read_worker_frame(&mut conn2);
    assert!(matches!(
        ok_ready,
        WorkerMessage::SpawnReadyEvent(ev) if matches!(ev.outcome, ReadyOutcome::Ready { .. })
    ));

    // Cleanly terminate sandbox 3.
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(10),
            lease_term: LeaseTerm(2),
            sandbox_id: SandboxId::new(1, 3),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        504,
    );
    let (_, _) = read_worker_frame(&mut conn2);
    let (_, _) = read_worker_frame(&mut conn2);
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::ExitAck {
            sandbox_id: SandboxId::new(1, 3),
        },
        505,
    );

    drop(conn2);
    worker2.kill_and_reap();
}

#[test]
fn argv0_dispatch_addr_file_boot_error_and_hard_kill_fallback() {
    let tmp = TempDir::new("rvisor-n4-misc");
    let worker_bin = Path::new(env!("CARGO_BIN_EXE_rvisor-worker"));

    // 1. argv[0] symlink personality dispatch (--help exits 0; bare stub exits 1 cleanly).
    for (link_name, expected_word) in [
        ("rvisor-worker-pager", "pager"),
        ("rvisor-worker-switch", "switch"),
        ("rvisor-warden-gpuio", "gpuio"),
    ] {
        let link = tmp.0.join(link_name);
        symlink(worker_bin, &link).expect("create personality symlink");

        let help_out = Command::new(&link)
            .arg("--help")
            .output()
            .expect("run symlink --help");
        assert!(help_out.status.success(), "{link_name} --help failed");
        assert!(
            String::from_utf8_lossy(&help_out.stdout).contains(expected_word),
            "{link_name} --help missing `{expected_word}`"
        );

        let stub_out = Command::new(&link).output().expect("run stub personality");
        assert!(
            !stub_out.status.success(),
            "{link_name} stub should exit non-zero"
        );
        let stderr = String::from_utf8_lossy(&stub_out.stderr);
        assert!(
            stderr.contains("not yet implemented") && stderr.contains(expected_word),
            "unexpected stub stderr for {link_name}: {stderr}"
        );
    }

    // 2. Startup error (`WardenControlMessage::Error`) emits Failed and releases capacity.
    let blob_dir = tmp.0.join("blobs-err");
    let journal_dir = tmp.0.join("journal-err");
    let addr_file = tmp.0.join("worker.addr");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let err_warden = write_fake_warden_launcher(&tmp.0, "boot_error");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let mut worker = spawn_worker(
        cp_addr,
        &blob_dir,
        &journal_dir,
        &err_warden,
        Some(&addr_file),
    );
    let (mut conn, probe) = accept_and_join(&cp, 51, 1);

    // Confirm --addr-file was written with a valid bound SocketAddr.
    wait_for_file(&addr_file, Duration::from_secs(2));
    let listen_addr: SocketAddr = fs::read_to_string(&addr_file)
        .unwrap()
        .trim()
        .parse()
        .expect("parse bound listen addr");
    assert_ne!(listen_addr.port(), 0);

    let full_item = make_spawn_item([0x81; 16], 1, 1, probe.total_cpu_millis, 64);
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![full_item],
        }),
        600,
    );
    let (_, admit) = read_worker_frame(&mut conn);
    assert!(matches!(
        admit,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
    ));
    let (_, failed) = read_worker_frame(&mut conn);
    assert!(matches!(
        failed,
        WorkerMessage::SpawnReadyEvent(ev)
            if matches!(ev.outcome, ReadyOutcome::Failed { code: 77, .. })
    ));

    // Capacity must have been released after startup failure.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(1),
            deadline_ms: 5_000,
        }),
        601,
    );
    let (_, drain) = read_worker_frame(&mut conn);
    assert!(matches!(
        drain,
        WorkerMessage::DrainResponse(r) if r.accepted && r.active_sandboxes == 0
    ));
    drop(conn);
    worker.kill_and_reap();

    // 3. Hard-kill fallback when a warden ignores Terminate past `grace_ms`,
    //    AND sending TerminateRequest via the inbound `--listen` address.
    let blob_dir2 = tmp.0.join("blobs-kill");
    let journal_dir2 = tmp.0.join("journal-kill");
    let addr_file2 = tmp.0.join("worker2.addr");
    fs::create_dir_all(&blob_dir2).unwrap();
    fs::create_dir_all(&journal_dir2).unwrap();
    let hang_warden = write_fake_warden_launcher(&tmp.0, "ignore_terminate");

    let mut worker2 = spawn_worker(
        cp_addr,
        &blob_dir2,
        &journal_dir2,
        &hang_warden,
        Some(&addr_file2),
    );
    let (mut conn2, _) = accept_and_join(&cp, 52, 1);
    wait_for_file(&addr_file2, Duration::from_secs(2));
    let listen_addr2: SocketAddr = fs::read_to_string(&addr_file2)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    write_worker_msg(
        &mut conn2,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item([0x91; 16], 1, 1, 100, 32)],
        }),
        700,
    );
    let (_, _) = read_worker_frame(&mut conn2);
    let (_, ready) = read_worker_frame(&mut conn2);
    assert!(matches!(
        ready,
        WorkerMessage::SpawnReadyEvent(ev) if matches!(ev.outcome, ReadyOutcome::Ready { .. })
    ));

    // Deliver TerminateRequest directly over `--listen` with short grace_ms = 100.
    let mut peer = TcpStream::connect(listen_addr2).expect("connect to worker --listen");
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    write_worker_msg(
        &mut peer,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            sandbox_id: SandboxId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 100,
        }),
        701,
    );
    let (_, term_resp) = read_worker_frame(&mut peer);
    assert!(matches!(
        term_resp,
        WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered
    ));

    // Worker must force-kill the unresponsive warden and emit ExitReport(Killed).
    let (_, exit_rep) = read_worker_frame(&mut conn2);
    match exit_rep {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.record.sandbox_id, SandboxId::new(1, 1));
            assert_eq!(rep.record.reason, ExitReason::Killed);
        }
        other => panic!("expected ExitReport(Killed) after grace expiry, got {other:?}"),
    }
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::ExitAck {
            sandbox_id: SandboxId::new(1, 1),
        },
        702,
    );

    drop(peer);
    drop(conn2);
    worker2.kill_and_reap();
}

#[test]
fn join_trace_emitted_and_loopback_join_fast() {
    let tmp = TempDir::new("rvisor-n4-join-bench");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let mut total_spawn_to_join_us = Vec::new();
    let mut trace_lines = Vec::new();

    for iter in 0..5u64 {
        let start = Instant::now();
        let child = ChildGuard::spawn(
            Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
                .arg("--control-plane")
                .arg(cp_addr.to_string())
                .arg("--listen")
                .arg("127.0.0.1:0")
                .arg("--blob-dir")
                .arg(&blob_dir)
                .arg("--journal-dir")
                .arg(&journal_dir),
        );

        // Blocking accept avoids 10ms polling jitter when timing loopback join.
        let (mut conn, _) = cp.accept().expect("accept worker");
        conn.set_nodelay(true).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        conn.set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let (hdr, msg) = read_worker_frame(&mut conn);
        assert!(matches!(msg, WorkerMessage::JoinRequest(_)));
        write_worker_msg(
            &mut conn,
            &WorkerMessage::JoinResponse(JoinResponse {
                worker_id: 99,
                lease_term: LeaseTerm(iter + 1),
                lease_duration_ms: 30_000,
                fence_margin_ms: 5_000,
                tunnel_key: [0x24; 32],
                telemetry_interval_ms: 500,
            }),
            hdr.correlation_id,
        );
        total_spawn_to_join_us.push(start.elapsed().as_micros() as u64);

        // Close control plane connection so worker exits cleanly and flushes stderr.
        drop(conn);
        let output = child.wait_with_output();
        assert!(
            output.status.success(),
            "worker should exit cleanly on CP EOF: {:?}",
            output.status
        );
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let trace_line = stderr
            .lines()
            .find(|l| l.starts_with("join_trace "))
            .unwrap_or_else(|| panic!("missing join_trace line in stderr: {stderr}"));
        assert!(trace_line.contains("probe_us="));
        assert!(trace_line.contains("connect_us="));
        assert!(trace_line.contains("join_rtt_us="));
        trace_lines.push(trace_line.to_owned());
    }

    for (i, line) in trace_lines.iter().enumerate() {
        println!(
            "iter={i} spawn_to_join_us={} {line}",
            total_spawn_to_join_us[i]
        );
    }
}
