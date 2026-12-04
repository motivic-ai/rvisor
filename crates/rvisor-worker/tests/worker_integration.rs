#![forbid(unsafe_code)]

//! Black-box integration tests for Package N4 (`rvisor-worker` bundle) using a
//! self-reexecing fake warden helper speaking real `WardenControlMessage` frames
//! over Unix domain sockets.

use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::unix::fs::symlink;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, CancelRequest, CancelStatus, DrainRequest,
    ExitReason, ExitRecord, FrameHeader, HashAlgorithm, HostProbe, JobId, JobLimits, JobRuntime,
    JoinResponse, LeaderTerm, LeaseTerm, MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION,
    PlacementEpoch, RECORD_VERSION, ReadyOutcome, RefusalReason, SpawnBatch, SpawnItem, SpawnMode,
    SpawnSource, TerminateRequest, TerminateStatus, WardenControlMessage, WardenStatus,
    WorkerMessage,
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
    assert!(
        Command::new("/bin/sh")
            .args([
                "-c",
                r#"printf '%s' "$2" > "$1" && chmod 755 "$1""#,
                "write-script"
            ])
            .arg(&script_path)
            .arg(script)
            .status()
            .unwrap()
            .success()
    );
    script_path
}

fn accept_with_timeout(listener: &TcpListener, timeout: Duration) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream.set_nodelay(true).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                return stream;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(e) => panic!("worker did not connect within {timeout:?}: {e}"),
        }
    }
}

fn read_worker_frame(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
    loop {
        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
        stream.read_exact(&mut hdr_buf).expect("read frame header");
        let hdr = FrameHeader::decode(&hdr_buf).expect("decode frame header");
        let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
        full.extend_from_slice(&hdr_buf);
        let mut payload = vec![0u8; hdr.payload_len as usize];
        stream.read_exact(&mut payload).expect("read frame payload");
        full.extend_from_slice(&payload);
        let (hdr, msg) = WorkerMessage::decode_frame(&full).expect("decode WorkerMessage");
        // Ignore periodic v2 TelemetryBatch heartbeats in the N4 mock control plane.
        if matches!(msg, WorkerMessage::TelemetryBatch(_)) {
            continue;
        }
        return (hdr, msg);
    }
}

fn write_worker_msg(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    stream
        .write_all(&msg.encode_frame(corr).unwrap())
        .expect("write WorkerMessage");
}

fn accept_and_join_with_lease(
    cp: &TcpListener,
    worker_id: u64,
    lease_term: u64,
    lease_duration_ms: u64,
    fence_margin_ms: u64,
) -> (TcpStream, HostProbe) {
    let mut conn = accept_with_timeout(cp, Duration::from_secs(3));
    let (hdr, msg) = read_worker_frame(&mut conn);
    let probe = match msg {
        WorkerMessage::JoinRequest(req) => {
            assert_eq!(req.min_protocol_version, MIN_SUPPORTED_PROTOCOL_VERSION);
            assert_eq!(req.max_protocol_version, PROTOCOL_VERSION);
            assert!(
                req.probe.page_size_bytes.is_power_of_two() && req.probe.page_size_bytes >= 4096
            );
            assert!((39..=57).contains(&req.probe.user_va_bits));
            req.probe
        }
        other => panic!("expected JoinRequest, got {other:?}"),
    };
    let resp = WorkerMessage::JoinResponse(JoinResponse {
        negotiated_protocol_version: PROTOCOL_VERSION,
        worker_id,
        lease_term: LeaseTerm(lease_term),
        lease_duration_ms,
        fence_margin_ms,
        tunnel_key: [0x24; 32],
        telemetry_interval_ms: 500,
    });
    write_worker_msg(&mut conn, &resp, hdr.correlation_id);
    (conn, probe)
}

fn accept_and_join(cp: &TcpListener, worker_id: u64, lease_term: u64) -> (TcpStream, HostProbe) {
    accept_and_join_with_lease(cp, worker_id, lease_term, 30_000, 5_000)
}

fn make_spawn_item_with_epoch(
    request_id: [u8; 16],
    seq: u64,
    attempt: u32,
    epoch: u64,
    cpu_millis: u32,
    memory_mib: u32,
) -> SpawnItem {
    SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id,
        job_id: JobId::new(1, seq),
        attempt: Attempt(attempt),
        epoch: PlacementEpoch(epoch),
        source: SpawnSource::ColdBoot {
            spec: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0xAA; 32],
            ),
        },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Rvisor,
        limits: JobLimits {
            cpu_millis,
            memory_mib,
        },
        deadline_unix_ms: 4_000_000_000_000,
        tenant_id: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
    }
}

fn make_spawn_item(
    request_id: [u8; 16],
    seq: u64,
    attempt: u32,
    cpu_millis: u32,
    memory_mib: u32,
) -> SpawnItem {
    make_spawn_item_with_epoch(request_id, seq, attempt, 1, cpu_millis, memory_mib)
}

fn spawn_worker(
    cp_addr: SocketAddr,
    blob_dir: &Path,
    journal_dir: &Path,
    warden_bin: &Path,
    addr_file: Option<&Path>,
) -> ChildGuard {
    let mut cmd = worker_command(cp_addr, blob_dir, journal_dir, warden_bin);
    if let Some(af) = addr_file {
        cmd.arg("--addr-file").arg(af);
    }
    ChildGuard::spawn(&mut cmd)
}

fn worker_command(
    cp_addr: SocketAddr,
    blob_dir: &Path,
    journal_dir: &Path,
    warden_bin: &Path,
) -> Command {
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
    cmd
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
    // Record observed fenced lease_deadline_ms and append a launch line for idempotency checks.
    let _ = fs::write(
        blob_dir.join(format!("lease-ms-{}.txt", start.job_id.sequence)),
        format!("{}", start.lease_deadline_ms),
    );
    if let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(blob_dir.join(format!("launches-{}.log", start.job_id.sequence)))
    {
        let _ = writeln!(f, "attempt={} epoch={}", start.attempt.0, start.epoch.0);
    }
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

    if mode == "slow_first" && start.job_id.sequence == 1 {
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
                    job_id: s.job_id,
                    reason: ExitReason::Exited,
                    worker_id: s.worker_id,
                    epoch: s.epoch,
                    attempt: s.attempt,
                    exit_code: 42,
                    exited_at_unix_ms: now_ms(),
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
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
                            if mode == "status_exited_followup_on_reattach" {
                                let info = start_info;
                                let rec = ExitRecord {
                                    record_version: RECORD_VERSION,
                                    job_id: info.job_id,
                                    reason: ExitReason::Exited,
                                    worker_id: info.worker_id,
                                    epoch: info.epoch,
                                    attempt: info.attempt,
                                    exit_code: 42,
                                    exited_at_unix_ms: now_ms(),
                                    cpu_usec_total: 0,
                                    mem_byte_ms_total: 0,
                                };
                                write_warden_msg(
                                    &mut s,
                                    &WardenControlMessage::Status(WardenStatus::Exited),
                                    hdr.correlation_id,
                                );
                                write_warden_msg(
                                    &mut s,
                                    &WardenControlMessage::Exited(rec),
                                    hdr.correlation_id,
                                );
                                return;
                            }
                            if mode == "status_idle_on_reattach" {
                                write_warden_msg(
                                    &mut s,
                                    &WardenControlMessage::Status(WardenStatus::Idle),
                                    hdr.correlation_id,
                                );
                                continue;
                            }
                            write_warden_msg(
                                &mut s,
                                &WardenControlMessage::Status(WardenStatus::Running),
                                hdr.correlation_id,
                            );
                        }
                        WardenControlMessage::Terminate(term) => {
                            let info = start_info;
                            let _ = fs::write(
                                blob_dir.join(format!("terminated-{}.txt", info.job_id.sequence)),
                                format!("{}", term.grace_ms),
                            );
                            if mode == "status_idle_on_reattach" {
                                // Idle warden exits without an ExitRecord upon cleanup termination.
                                return;
                            }
                            let rec = ExitRecord {
                                record_version: RECORD_VERSION,
                                job_id: info.job_id,
                                reason: ExitReason::Exited,
                                worker_id: info.worker_id,
                                epoch: info.epoch,
                                attempt: info.attempt,
                                exit_code: 0,
                                exited_at_unix_ms: now_ms(),
                                cpu_usec_total: 0,
                                mem_byte_ms_total: 0,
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
            if r.job_id == JobId::new(1, 1) && r.decision == AdmitDecision::Admitted
    ));

    let (_, ready) = read_worker_frame(&mut conn);
    match ready {
        WorkerMessage::SpawnReadyEvent(ev) => {
            assert_eq!(ev.job_id, JobId::new(1, 1));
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
            deadline_unix_ms: 4_000_000_000_000,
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
            job_id: JobId::new(1, 1),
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
            job_id: JobId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 2_500,
        }),
        105,
    );
    let mut saw_term_delivered = false;
    let mut saw_exit_report = false;
    while !saw_term_delivered || !saw_exit_report {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered => {
                saw_term_delivered = true;
            }
            WorkerMessage::ExitReport(rep) => {
                assert_eq!(rep.lease_term, LeaseTerm(5));
                assert_eq!(rep.record.job_id, JobId::new(1, 1));
                assert_eq!(rep.record.reason, ExitReason::Exited);
                assert_eq!(rep.record.exit_code, 0);
                assert_eq!(rep.record.worker_id, 11);
                saw_exit_report = true;
            }
            other => panic!("expected TerminateResponse(Delivered) or ExitReport, got {other:?}"),
        }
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
            job_id: JobId::new(1, 1),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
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
            deadline_unix_ms: 4_000_000_000_000,
        }),
        107,
    );
    // Drain any in-flight ExitReport retry for job (1, 1) that raced with ExitAck.
    let cancel_exited = loop {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::ExitReport(rep) if rep.record.job_id == JobId::new(1, 1) => continue,
            other => break other,
        }
    };
    assert!(
        matches!(
            cancel_exited,
            WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Exited
        ),
        "expected CancelResponse(Exited), got {cancel_exited:?}"
    );

    write_worker_msg(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            job_id: JobId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        108,
    );
    let term_exited = loop {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::ExitReport(rep) if rep.record.job_id == JobId::new(1, 1) => continue,
            other => break other,
        }
    };
    assert!(
        matches!(
            term_exited,
            WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::AlreadyExited
        ),
        "expected TerminateResponse(AlreadyExited), got {term_exited:?}"
    );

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
    assert!(
        matches!(
            admit2,
            WorkerMessage::SpawnAdmitReply(r)
                if r.job_id == JobId::new(1, 3) && r.decision == AdmitDecision::Admitted
        ),
        "expected SpawnAdmitReply(Admitted) for job (1, 3), got {admit2:?}"
    );
    let (_, ready2) = read_worker_frame(&mut conn);
    assert!(
        matches!(
            ready2,
            WorkerMessage::SpawnReadyEvent(ref ev)
                if ev.job_id == JobId::new(1, 3)
                    && matches!(ev.outcome, ReadyOutcome::Ready { .. })
        ),
        "expected SpawnReadyEvent(Ready) for job (1, 3), got {ready2:?}"
    );

    // Cleanly terminate sandbox 3 and ack before shutting down.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            job_id: JobId::new(1, 3),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        110,
    );
    let mut saw_term3 = false;
    let mut saw_exit3 = false;
    while !saw_term3 || !saw_exit3 {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered => {
                saw_term3 = true;
            }
            WorkerMessage::ExitReport(rep) if rep.record.job_id == JobId::new(1, 3) => {
                saw_exit3 = true;
            }
            other => {
                panic!(
                    "expected TerminateResponse(Delivered) or ExitReport for (1, 3), got {other:?}"
                )
            }
        }
    }
    write_worker_msg(
        &mut conn,
        &WorkerMessage::ExitAck {
            job_id: JobId::new(1, 3),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
        },
        111,
    );

    // Drain reports 0 active and 0 pending exits. Because the exit-outbox thread resends
    // unacknowledged ExitReports every 250 ms asynchronously, drain any in-flight retry for
    // job (1, 3) that raced with ExitAck (#2196).
    write_worker_msg(
        &mut conn,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(5),
            deadline_ms: 10_000,
        }),
        112,
    );
    let drain_resp = loop {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::ExitReport(rep) if rep.record.job_id == JobId::new(1, 3) => continue,
            other => break other,
        }
    };
    assert!(
        matches!(
            drain_resp,
            WorkerMessage::DrainResponse(r)
                if r.accepted && r.active_jobs == 0 && r.pending_exits == 0
        ),
        "expected DrainResponse(accepted, 0 active, 0 pending), got {drain_resp:?}"
    );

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
                    r.job_id,
                    batch_start.elapsed()
                );
                admits.push(r.job_id);
            }
            WorkerMessage::SpawnReadyEvent(ev) => {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                if ev.job_id == JobId::new(1, 2) {
                    fast_ready_elapsed = Some(batch_start.elapsed());
                }
                ready_order.push(ev.job_id);
            }
            other => panic!("unexpected frame during batch spawn: {other:?}"),
        }
    }

    assert_eq!(admits, vec![JobId::new(1, 1), JobId::new(1, 2)]);
    assert_eq!(
        ready_order,
        vec![JobId::new(1, 2), JobId::new(1, 1)],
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
                job_id: JobId::new(1, seq),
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
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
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
            assert_eq!(rep.record.job_id, JobId::new(1, 1));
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
            if rep.record.job_id == JobId::new(1, 1) && rep.record.exit_code == 42
    ));

    // 7. Send ExitAck and verify outbox is now empty.
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::ExitAck {
            job_id: JobId::new(1, 1),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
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
                assert_eq!(r.active_jobs, 0);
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
            if r.accepted && r.active_jobs == 0 && r.pending_exits == 0
    ));

    drop(conn3);
    worker3.kill_and_reap();
}

#[test]
fn restart_reattaches_live_warden_and_terminates() {
    restart_reattaches_and_terminates(JobRuntime::Rvisor);
}

#[test]
fn restart_reattaches_live_vivid_without_a_monitor_configured() {
    restart_reattaches_and_terminates(JobRuntime::Vivid);
}

fn restart_reattaches_and_terminates(runtime: JobRuntime) {
    let tmp = TempDir::new("rvisor-n4-reattach-live");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    /// The fake warden outlives the worker that started it. If the test unwinds before a
    /// later worker has ended it, end it through its own socket.
    struct EndFakeWarden(PathBuf);
    impl Drop for EndFakeWarden {
        fn drop(&mut self) {
            if let Ok(mut s) = UnixStream::connect(&self.0) {
                let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                write_warden_msg(
                    &mut s,
                    &WardenControlMessage::Terminate(rvisor_protocol::WardenTerminate {
                        grace_ms: 0,
                    }),
                    0,
                );
                let _ = read_warden_frame(&mut s);
            }
        }
    }
    // Declared before the workers, so it drops after them.
    let mut _end_fake_warden = None;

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
    let WorkerMessage::SpawnReadyEvent(ev) = ready else {
        panic!("expected a ready event, got {ready:?}")
    };
    let ReadyOutcome::Ready { control_endpoint } = ev.outcome else {
        panic!("expected Ready, got {:?}", ev.outcome)
    };
    _end_fake_warden = Some(EndFakeWarden(control_endpoint.into()));

    // 2. Kill worker 1 while the fake warden stays alive.
    drop(conn1);
    worker1.kill_and_reap();

    let store = rvisor_worker::journal::JournalStore::open(journal_dir.clone()).unwrap();
    let mut data = store.load().unwrap();
    let [active] = data.active_jobs.as_mut_slice() else {
        panic!("expected one active job")
    };
    let vivid_paths = if runtime == JobRuntime::Vivid {
        active.runtime = JobRuntime::Vivid;
        let socket = active.control_socket_path.clone();
        let journal = active.exit_journal_path.clone();
        let dir = journal.with_extension("d");
        fs::create_dir(&dir).unwrap();
        fs::create_dir(journal_dir.join("s-1-1-0-1.d")).unwrap();
        fs::write(dir.join("disk"), b"job data").unwrap();
        store.save(&data).unwrap();
        Some((socket, journal, dir))
    } else {
        None
    };
    drop(store);

    let mut worker2 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn2, probe) = accept_and_join(&cp, 31, 2);

    if runtime == JobRuntime::Vivid {
        use rvisor_protocol::{SnapshotMode, SnapshotParts, SnapshotRequest, SnapshotStatus};
        assert!(!probe.vivid);
        for mode in [SnapshotMode::Stop, SnapshotMode::Move] {
            write_worker_msg(
                &mut conn2,
                &WorkerMessage::SnapshotRequest(SnapshotRequest {
                    leader_term: LeaderTerm(2),
                    lease_term: LeaseTerm(2),
                    job_id: item.job_id,
                    epoch: item.epoch,
                    mode,
                    parts: SnapshotParts::FS_AND_MEMORY,
                }),
                400,
            );
            let (_, resp) = read_worker_frame(&mut conn2);
            assert!(
                matches!(&resp, WorkerMessage::SnapshotResponse(r)
                if r.status == SnapshotStatus::Failed && r.message.contains("NotCheckpointable")),
                "{resp:?}"
            );
        }
    }

    // Verify CancelRequest sees the re-attached sandbox as Running.
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(2),
            lease_term: LeaseTerm(2),
            request_id: req_id,
            attempt: Attempt(1),
            deadline_unix_ms: 4_000_000_000_000,
        }),
        401,
    );
    let (_, cancel_resp) = read_worker_frame(&mut conn2);
    assert!(matches!(
        cancel_resp,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Running
    ));

    if let Some((_, _, dir)) = &vivid_paths {
        assert_eq!(fs::read(dir.join("disk")).unwrap(), b"job data");
        assert!(!journal_dir.join("s-1-1-0-1.d").exists());
    }

    // Terminate the re-attached sandbox through worker 2 -> ExitReport -> ExitAck.
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(2),
            lease_term: LeaseTerm(2),
            job_id: JobId::new(1, 1),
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
            if rep.record.job_id == JobId::new(1, 1)
                && rep.record.reason == ExitReason::Exited
                && rep.record.exit_code == 0
    ));
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::ExitAck {
            job_id: JobId::new(1, 1),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
        },
        403,
    );

    if let Some((socket, journal, dir)) = vivid_paths {
        assert_eq!(
            fs::read_to_string(blob_dir.join("terminated-1.txt")).unwrap(),
            "1500"
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while socket.exists() || journal.exists() || dir.exists() {
            assert!(Instant::now() < deadline, "Vivid job files survived exit");
            thread::sleep(Duration::from_millis(5));
        }
    }

    drop(conn2);
    worker2.kill_and_reap();
}

fn finish_worker(mut worker: ChildGuard, conn: TcpStream) -> String {
    drop(conn);
    let until = Instant::now() + Duration::from_secs(10);
    while worker.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        assert!(Instant::now() < until, "worker did not exit");
        thread::sleep(Duration::from_millis(5));
    }
    let output = worker.wait_with_output();
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{log}");
    log
}

#[test]
fn restart_removes_only_canonical_inactive_job_directories() {
    let tmp = TempDir::new("rv-job-dirs");
    let journal = tmp.0.join("journal");
    fs::create_dir(&journal).unwrap();
    let survivors = [
        "s-1-2-3-4.dir",
        "s-1-2-3-A.d",
        "s-1-02-3-4.d",
        "s-1-2-3-4-5.d",
        "s-10000-0-0-0.d",
        "s-0-10000000000000000-0-0.d",
        "s-0-0-100000000-0.d",
        "s-0-0-0-10000000000000000.d",
        "s--0-0-0.d",
        "s-0-0-0.d",
        "p-0-0-0-0.d",
    ];
    for name in survivors {
        fs::create_dir(journal.join(name)).unwrap();
    }
    let file = journal.join("s-1-2-3-4.d");
    fs::write(&file, b"keep").unwrap();
    let link = journal.join("s-1-2-3-5.d");
    symlink(journal.join(survivors[0]), &link).unwrap();
    let stale = journal.join("s-ffff-ffffffffffffffff-ffffffff-ffffffffffffffff.d");
    fs::create_dir(&stale).unwrap();
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let worker = spawn_worker(
        cp.local_addr().unwrap(),
        &tmp.0.join("blobs"),
        &journal,
        &tmp.0.join("unused"),
        None,
    );
    let (conn, _) = accept_and_join(&cp, 31, 1);
    let log = finish_worker(worker, conn);
    assert!(!log.contains("failed to remove job directory"), "{log}");
    assert!(!stale.exists());
    assert!(link.is_symlink());
    assert_eq!(fs::read(file).unwrap(), b"keep");
    for name in survivors {
        assert!(journal.join(name).is_dir(), "{name}");
    }
}

struct RestoreMode(PathBuf);
impl Drop for RestoreMode {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

#[test]
fn start_logs_a_journal_directory_it_cannot_list_and_serves() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new("rv-journal-list");
    let journal = tmp.0.join("journal");
    fs::create_dir_all(&journal).unwrap();
    let _restore = RestoreMode(journal.clone());
    fs::set_permissions(&journal, fs::Permissions::from_mode(0o300)).unwrap();
    if fs::read_dir(&journal).is_ok() {
        return;
    }
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let worker = spawn_worker(
        cp.local_addr().unwrap(),
        &tmp.0.join("blobs"),
        &journal,
        &tmp.0.join("unused"),
        None,
    );
    let (conn, _) = accept_and_join(&cp, 31, 1);
    let log = finish_worker(worker, conn);
    let line = format!("job directories in {} are not swept: ", journal.display());
    assert_eq!(log.matches(&line).count(), 1, "{log}");
}

#[cfg(target_os = "linux")]
#[test]
fn restart_retries_job_directory_removal_after_permission_failure() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new("rv-job-perm");
    let journal = tmp.0.join("journal");
    let dir = journal.join("s-1-1-1-1.d");
    let protected = dir.join("protected");
    fs::create_dir_all(&protected).unwrap();
    for name in ["disk", "probe"] {
        fs::write(protected.join(name), b"disk").unwrap();
    }
    let restore = RestoreMode(protected.clone());
    fs::set_permissions(&protected, fs::Permissions::from_mode(0o555)).unwrap();
    // The mode refuses this process the removal the worker will try, or the test has no case.
    match fs::remove_file(protected.join("probe")) {
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {}
        _ => return,
    }
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let start = || {
        spawn_worker(
            cp.local_addr().unwrap(),
            &tmp.0.join("blobs"),
            &journal,
            &tmp.0.join("unused"),
            None,
        )
    };
    let worker = start();
    let (mut conn, _) = accept_and_join(&cp, 31, 1);
    let mut item = make_spawn_item([1; 16], 1, 1, 100, 32);
    item.runtime = JobRuntime::Bare;
    let SpawnSource::ColdBoot { spec } = item.source else {
        unreachable!()
    };
    item.source = SpawnSource::Bare { spec };
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(2),
            lease_term: LeaseTerm(1),
            items: vec![item],
        }),
        1,
    );
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let (_, msg) = rvisor_worker::wire::read_worker_frame(&mut conn)
            .unwrap()
            .unwrap();
        if let WorkerMessage::ExitReport(rep) = msg {
            assert_eq!(rep.record.job_id, item.job_id);
            break;
        }
        assert!(Instant::now() < until);
    }
    let log = finish_worker(worker, conn);
    let diagnostic = format!(
        "failed to remove job directory {}: Permission denied",
        dir.display()
    );
    assert_eq!(log.matches(&diagnostic).count(), 2, "{log}");
    assert!(protected.join("disk").is_file());
    drop(restore);
    let worker = start();
    let (conn, _) = accept_and_join(&cp, 31, 2);
    finish_worker(worker, conn);
    assert!(!dir.exists());
}

#[test]
fn second_worker_on_a_held_journal_dir_exits_before_join_and_leaves_the_job_running() {
    let tmp = TempDir::new("rvisor-journal-lock");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let mut worker1 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn1, _) = accept_and_join(&cp, 31, 1);

    let req_id = [0x62; 16];
    write_worker_msg(
        &mut conn1,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(2),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item(req_id, 1, 1, 200, 64)],
        }),
        400,
    );
    let (_, _) = read_worker_frame(&mut conn1);
    let (_, ready) = read_worker_frame(&mut conn1);
    assert!(matches!(
        ready,
        WorkerMessage::SpawnReadyEvent(ev) if matches!(ev.outcome, ReadyOutcome::Ready { .. })
    ));

    // A second worker on the same journal directory, with its own listen address. Its cgroup
    // root does not exist, which it would report instead if it opened that before the journal.
    let mut cmd = worker_command(cp_addr, &blob_dir, &journal_dir, &fake_warden);
    cmd.arg("--cgroup-root").arg(tmp.0.join("no-cgroup-root"));
    let mut worker2 = ChildGuard::spawn(&mut cmd);
    let deadline = Instant::now() + Duration::from_secs(10);
    while worker2.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "second worker on a held journal directory must exit"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let output = worker2.wait_with_output();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "journal directory `{}` is held by another worker",
            journal_dir.display()
        )),
        "expected the held-directory error on stderr, got: {stderr}"
    );
    assert!(!stderr.contains("cgroup root"), "{stderr}");
    assert_eq!(
        cp.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock,
        "second worker must not connect or attempt join"
    );

    // The first worker's job still runs and still answers.
    write_worker_msg(
        &mut conn1,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(2),
            lease_term: LeaseTerm(1),
            request_id: req_id,
            attempt: Attempt(1),
            deadline_unix_ms: 4_000_000_000_000,
        }),
        401,
    );
    let (_, cancel_resp) = read_worker_frame(&mut conn1);
    assert!(matches!(
        cancel_resp,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Running
    ));
    write_worker_msg(
        &mut conn1,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(2),
            lease_term: LeaseTerm(1),
            job_id: JobId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 1_500,
        }),
        402,
    );
    let (_, term_resp) = read_worker_frame(&mut conn1);
    assert!(matches!(
        term_resp,
        WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered
    ));
    let (_, exit_rep) = read_worker_frame(&mut conn1);
    assert!(matches!(
        exit_rep,
        WorkerMessage::ExitReport(rep)
            if rep.record.job_id == JobId::new(1, 1)
                && rep.record.reason == ExitReason::Exited
                && rep.record.exit_code == 0
    ));
    write_worker_msg(
        &mut conn1,
        &WorkerMessage::ExitAck {
            job_id: JobId::new(1, 1),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
        },
        403,
    );

    drop(conn1);
    worker1.kill_and_reap();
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
            deadline_unix_ms: 4_000_000_000_000,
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
            job_id: JobId::new(1, 3),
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
            job_id: JobId::new(1, 3),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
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

    // 1. argv[0] symlink dispatch to real bundled daemon personalities.
    for (link_name, expected_word) in [
        ("rvisor-worker-pager", "pager"),
        ("rvisor-worker-switch", "switch"),
        ("rvisor-warden-gpuio", "gpuio"),
        ("rvisor-worker-data", "rvisor-worker-data"),
    ] {
        let link = tmp.0.join(link_name);
        symlink(worker_bin, &link).expect("create personality symlink");

        let help_out = Command::new(&link)
            .arg("--help")
            .output()
            .expect("run symlink --help");
        assert!(
            help_out.status.success(),
            "{link_name} --help failed: {}",
            String::from_utf8_lossy(&help_out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&help_out.stdout).contains(expected_word),
            "{link_name} --help missing `{expected_word}`"
        );
    }

    // Exercise real personality execution through the single static bundle:
    // - pager: starts and exits cleanly via --exit-after-ms
    let pager_cache = tmp.0.join("pager-cache");
    let pager_sock = tmp.0.join("pager.sock");
    fs::create_dir_all(&pager_cache).unwrap();
    let pager_out = Command::new(tmp.0.join("rvisor-worker-pager"))
        .arg("--cache-dir")
        .arg(&pager_cache)
        .arg("--socket")
        .arg(&pager_sock)
        .arg("--exit-after-ms")
        .arg("10")
        .output()
        .expect("run bundled pager personality");
    assert!(
        pager_out.status.success(),
        "bundled pager failed: {}",
        String::from_utf8_lossy(&pager_out.stderr)
    );

    // - switch: runs real --self-check via --personality switch
    let switch_out = Command::new(worker_bin)
        .arg("--personality")
        .arg("switch")
        .arg("--self-check")
        .output()
        .expect("run bundled switch personality");
    assert!(
        switch_out.status.success(),
        "bundled switch --self-check failed: {}",
        String::from_utf8_lossy(&switch_out.stderr)
    );

    // - data: starts and exits cleanly via --personality data --exit-after-ms
    let data_sock = tmp.0.join("data-relay.sock");
    let data_out = Command::new(worker_bin)
        .arg("--personality")
        .arg("data")
        .arg("--socket")
        .arg(&data_sock)
        .arg("--exit-after-ms")
        .arg("10")
        .output()
        .expect("run bundled data personality");
    assert!(
        data_out.status.success(),
        "bundled data relay failed: {}",
        String::from_utf8_lossy(&data_out.stderr)
    );

    // - gpuio: rejects missing required --socket cleanly with non-zero status
    let gpuio_err = Command::new(tmp.0.join("rvisor-warden-gpuio"))
        .output()
        .expect("run bundled gpuio personality without --socket");
    assert!(
        !gpuio_err.status.success(),
        "bundled gpuio without --socket should fail"
    );
    let gpuio_stderr = String::from_utf8_lossy(&gpuio_err.stderr);
    assert!(
        gpuio_stderr.contains("--socket"),
        "expected missing --socket error from real gpuio broker, got: {gpuio_stderr}"
    );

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
    // The failed spawn also ends in a durable exit record.
    let (exit_hdr, exit) = read_worker_frame(&mut conn);
    let WorkerMessage::ExitReport(exit) = exit else {
        panic!("expected the failed spawn's ExitReport, got {exit:?}");
    };
    assert_eq!(
        (exit.record.reason, exit.record.exit_code),
        (ExitReason::Failed, 77)
    );
    write_worker_msg(
        &mut conn,
        &WorkerMessage::ExitAck {
            job_id: exit.record.job_id,
            attempt: exit.record.attempt,
            epoch: exit.record.epoch,
        },
        exit_hdr.correlation_id,
    );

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
        WorkerMessage::DrainResponse(r) if r.accepted && r.active_jobs == 0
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
            job_id: JobId::new(1, 1),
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
            assert_eq!(rep.record.job_id, JobId::new(1, 1));
            assert_eq!(rep.record.reason, ExitReason::Killed);
        }
        other => panic!("expected ExitReport(Killed) after grace expiry, got {other:?}"),
    }
    write_worker_msg(
        &mut conn2,
        &WorkerMessage::ExitAck {
            job_id: JobId::new(1, 1),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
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

        let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
        conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        conn.set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let (hdr, msg) = read_worker_frame(&mut conn);
        assert!(matches!(msg, WorkerMessage::JoinRequest(_)));
        write_worker_msg(
            &mut conn,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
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

fn launch_count(blob_dir: &Path, seq: u64) -> usize {
    match fs::read_to_string(blob_dir.join(format!("launches-{seq}.log"))) {
        Ok(content) => content.lines().count(),
        Err(_) => 0,
    }
}

#[test]
fn restart_idempotency_for_exited_and_failed_requests_before_deadline() {
    let tmp = TempDir::new("rvisor-n4-restart-idemp");
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // --- Part A: Exited job survives worker restart (after ExitAck) ---
    {
        let blob_dir = tmp.0.join("blobs-exited");
        let journal_dir = tmp.0.join("journal-exited");
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();
        let fake_warden = write_fake_warden_launcher(&tmp.0, "standard");

        let mut worker1 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
        let (mut conn1, _) = accept_and_join(&cp, 61, 1);

        let req_id = [0xC1; 16];
        let item = make_spawn_item(req_id, 1, 1, 200, 64);
        write_worker_msg(
            &mut conn1,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![item],
            }),
            800,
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
        assert_eq!(launch_count(&blob_dir, 1), 1);

        // Terminate and ack so the job is fully exited and removed from exit_outbox.
        write_worker_msg(
            &mut conn1,
            &WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                job_id: JobId::new(1, 1),
                epoch: PlacementEpoch(1),
                grace_ms: 1_000,
            }),
            801,
        );
        let (_, term_resp) = read_worker_frame(&mut conn1);
        assert!(matches!(
            term_resp,
            WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered
        ));
        let (_, exit_rep) = read_worker_frame(&mut conn1);
        assert!(matches!(exit_rep, WorkerMessage::ExitReport(_)));
        write_worker_msg(
            &mut conn1,
            &WorkerMessage::ExitAck {
                job_id: JobId::new(1, 1),
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
            },
            802,
        );
        // Drain to ensure ExitAck has been processed and persisted before restart.
        write_worker_msg(
            &mut conn1,
            &WorkerMessage::DrainRequest(DrainRequest {
                lease_term: LeaseTerm(1),
                deadline_ms: 5_000,
            }),
            803,
        );
        loop {
            let (_, msg) = read_worker_frame(&mut conn1);
            match msg {
                WorkerMessage::DrainResponse(r) => {
                    assert_eq!(r.pending_exits, 0);
                    break;
                }
                WorkerMessage::ExitReport(_) => continue,
                other => panic!("unexpected frame waiting for DrainResponse: {other:?}"),
            }
        }
        drop(conn1);
        worker1.kill_and_reap();

        // Restart worker against the same journal_dir.
        let mut worker2 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
        let (mut conn2, _) = accept_and_join(&cp, 61, 2);

        // Retried SpawnBatch for the same (request_id, attempt) must NOT launch a second warden.
        write_worker_msg(
            &mut conn2,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(2),
                items: vec![item],
            }),
            804,
        );
        let (_, retry_admit) = read_worker_frame(&mut conn2);
        assert!(matches!(
            retry_admit,
            WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
        ));

        // CancelRequest must return CancelStatus::Exited (not Cancelled).
        write_worker_msg(
            &mut conn2,
            &WorkerMessage::CancelRequest(CancelRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(2),
                request_id: req_id,
                attempt: Attempt(1),
                deadline_unix_ms: 4_000_000_000_000,
            }),
            805,
        );
        let (_, cancel_resp) = read_worker_frame(&mut conn2);
        assert!(matches!(
            cancel_resp,
            WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Exited
        ));

        // Confirm zero active jobs and still exactly 1 warden launch total.
        write_worker_msg(
            &mut conn2,
            &WorkerMessage::DrainRequest(DrainRequest {
                lease_term: LeaseTerm(2),
                deadline_ms: 5_000,
            }),
            806,
        );
        let (_, drain2) = read_worker_frame(&mut conn2);
        assert!(matches!(
            drain2,
            WorkerMessage::DrainResponse(r) if r.accepted && r.active_jobs == 0
        ));
        assert_eq!(
            launch_count(&blob_dir, 1),
            1,
            "retried SpawnBatch after restart must NOT launch a second warden"
        );

        drop(conn2);
        worker2.kill_and_reap();
    }

    // --- Part B: Startup-failed job survives worker restart ---
    {
        let blob_dir = tmp.0.join("blobs-failed");
        let journal_dir = tmp.0.join("journal-failed");
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();
        let err_warden = write_fake_warden_launcher(&tmp.0, "boot_error");

        let mut worker1 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &err_warden, None);
        let (mut conn1, _) = accept_and_join(&cp, 62, 1);

        let req_id = [0xC2; 16];
        let item = make_spawn_item(req_id, 2, 1, 200, 64);
        write_worker_msg(
            &mut conn1,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![item],
            }),
            810,
        );
        let (_, admit) = read_worker_frame(&mut conn1);
        assert!(matches!(
            admit,
            WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
        ));
        let (_, failed) = read_worker_frame(&mut conn1);
        assert!(matches!(
            failed,
            WorkerMessage::SpawnReadyEvent(ev)
                if matches!(ev.outcome, ReadyOutcome::Failed { code: 77, .. })
        ));
        assert_eq!(launch_count(&blob_dir, 2), 1);

        drop(conn1);
        worker1.kill_and_reap();

        // Restart worker against the same journal_dir.
        let mut worker2 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &err_warden, None);
        let (mut conn2, _) = accept_and_join(&cp, 62, 2);

        // Retried SpawnBatch replays Admitted + Failed(77) without launching a second warden.
        write_worker_msg(
            &mut conn2,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(2),
                items: vec![item],
            }),
            811,
        );
        // The first session never acked the failed spawn's exit: the restarted worker
        // redelivers it from its journal, in any order with the replay.
        let (mut admitted, mut replayed, mut redelivered) = (false, false, false);
        while !admitted || !replayed || !redelivered {
            let (hdr, msg) = read_worker_frame(&mut conn2);
            match msg {
                WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted => {
                    admitted = true;
                }
                WorkerMessage::SpawnReadyEvent(ev)
                    if matches!(ev.outcome, ReadyOutcome::Failed { code: 77, .. }) =>
                {
                    replayed = true;
                }
                WorkerMessage::ExitReport(rep) => {
                    assert_eq!(
                        (rep.record.reason, rep.record.exit_code),
                        (ExitReason::Failed, 77)
                    );
                    write_worker_msg(
                        &mut conn2,
                        &WorkerMessage::ExitAck {
                            job_id: rep.record.job_id,
                            attempt: rep.record.attempt,
                            epoch: rep.record.epoch,
                        },
                        hdr.correlation_id,
                    );
                    redelivered = true;
                }
                other => panic!("unexpected frame after restart: {other:?}"),
            }
        }
        assert_eq!(
            launch_count(&blob_dir, 2),
            1,
            "retried SpawnBatch for failed job after restart must NOT launch a second warden"
        );

        // CancelRequest must return CancelStatus::Exited (not Cancelled).
        write_worker_msg(
            &mut conn2,
            &WorkerMessage::CancelRequest(CancelRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(2),
                request_id: req_id,
                attempt: Attempt(1),
                deadline_unix_ms: 4_000_000_000_000,
            }),
            812,
        );
        let (_, cancel_resp) = read_worker_frame(&mut conn2);
        assert!(matches!(
            cancel_resp,
            WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Exited
        ));

        drop(conn2);
        worker2.kill_and_reap();
    }
}

#[test]
fn stale_lease_term_with_higher_leader_term_does_not_advance_leader_fence() {
    let tmp = TempDir::new("rvisor-n4-stale-lease-leader");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let mut worker = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn, _) = accept_and_join(&cp, 71, 5);

    // Advance highest_leader_term to 3 via a valid CancelRequest at LeaseTerm(5).
    write_worker_msg(
        &mut conn,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            request_id: [0xD1; 16],
            attempt: Attempt(1),
            deadline_unix_ms: 4_000_000_000_000,
        }),
        900,
    );
    let (_, cancel_ok) = read_worker_frame(&mut conn);
    assert!(matches!(
        cancel_ok,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Cancelled
    ));

    // Send a SpawnBatch with a STALE LeaseTerm(4) carrying a MUCH HIGHER LeaderTerm(99).
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(99),
            lease_term: LeaseTerm(4),
            items: vec![make_spawn_item([0xD2; 16], 1, 1, 100, 32)],
        }),
        901,
    );
    let (_, stale_reply) = read_worker_frame(&mut conn);
    assert!(matches!(
        stale_reply,
        WorkerMessage::SpawnAdmitReply(r)
            if r.decision == AdmitDecision::Refused(RefusalReason::StaleLeaseTerm)
    ));

    // Also send a stale-lease CancelRequest with LeaderTerm(100); must not mutate highest_leader_term.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(100),
            lease_term: LeaseTerm(4),
            request_id: [0xD3; 16],
            attempt: Attempt(1),
            deadline_unix_ms: 4_000_000_000_000,
        }),
        902,
    );
    let (_, stale_cancel) = read_worker_frame(&mut conn);
    assert!(matches!(
        stale_cancel,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Running
    ));

    // A valid SpawnBatch at LeaseTerm(5) and LeaderTerm(3) MUST still be admitted,
    // proving that the stale LeaseTerm(4) frames did NOT advance highest_leader_term.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            items: vec![make_spawn_item([0xD4; 16], 2, 1, 100, 32)],
        }),
        903,
    );
    let (_, admit) = read_worker_frame(&mut conn);
    assert!(matches!(
        admit,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
    ));
    let (_, ready) = read_worker_frame(&mut conn);
    assert!(matches!(
        ready,
        WorkerMessage::SpawnReadyEvent(ev) if matches!(ev.outcome, ReadyOutcome::Ready { .. })
    ));

    // Cleanly terminate sandbox 2.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(5),
            job_id: JobId::new(1, 2),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        904,
    );
    let (_, _) = read_worker_frame(&mut conn);
    let (_, _) = read_worker_frame(&mut conn);
    write_worker_msg(
        &mut conn,
        &WorkerMessage::ExitAck {
            job_id: JobId::new(1, 2),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
        },
        905,
    );

    drop(conn);
    worker.kill_and_reap();
}

#[test]
fn reattach_recovers_status_exited_followup_and_cleans_up_idle_warden() {
    let tmp = TempDir::new("rvisor-n4-reattach-status");
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // --- Part A: Status(Exited) followed by Exited(ExitRecord) recovers real exit_code (42) ---
    {
        let blob_dir = tmp.0.join("blobs-exited-followup");
        let journal_dir = tmp.0.join("journal-exited-followup");
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();
        let fake_warden = write_fake_warden_launcher(&tmp.0, "status_exited_followup_on_reattach");

        let mut worker1 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
        let (mut conn1, _) = accept_and_join(&cp, 81, 1);

        write_worker_msg(
            &mut conn1,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![make_spawn_item([0xE1; 16], 1, 1, 100, 32)],
            }),
            910,
        );
        let (_, _) = read_worker_frame(&mut conn1);
        let (_, ready) = read_worker_frame(&mut conn1);
        assert!(matches!(
            ready,
            WorkerMessage::SpawnReadyEvent(ev) if matches!(ev.outcome, ReadyOutcome::Ready { .. })
        ));

        drop(conn1);
        worker1.kill_and_reap();

        // Worker 2 restarts and queries the still-listening warden, which answers
        // Status(Exited) + Exited(exit_code=42) without writing an exit journal file.
        let mut worker2 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
        let (mut conn2, _) = accept_and_join(&cp, 81, 2);

        let (_, exit_rep) = read_worker_frame(&mut conn2);
        match exit_rep {
            WorkerMessage::ExitReport(rep) => {
                assert_eq!(rep.record.job_id, JobId::new(1, 1));
                assert_eq!(rep.record.reason, ExitReason::Exited);
                assert_eq!(
                    rep.record.exit_code, 42,
                    "must recover real exit code 42 from follow-up Exited frame"
                );
            }
            other => panic!("expected ExitReport(42), got {other:?}"),
        }
        write_worker_msg(
            &mut conn2,
            &WorkerMessage::ExitAck {
                job_id: JobId::new(1, 1),
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
            },
            911,
        );

        drop(conn2);
        worker2.kill_and_reap();
    }

    // --- Part B: Status(Idle) is terminated/cleaned up instead of marked Running ---
    {
        let blob_dir = tmp.0.join("blobs-idle");
        let journal_dir = tmp.0.join("journal-idle");
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();
        let fake_warden = write_fake_warden_launcher(&tmp.0, "status_idle_on_reattach");

        let mut worker1 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
        let (mut conn1, _) = accept_and_join(&cp, 82, 1);

        write_worker_msg(
            &mut conn1,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![make_spawn_item([0xE2; 16], 2, 1, 100, 32)],
            }),
            920,
        );
        let (_, _) = read_worker_frame(&mut conn1);
        let (_, ready) = read_worker_frame(&mut conn1);
        assert!(matches!(
            ready,
            WorkerMessage::SpawnReadyEvent(ev) if matches!(ev.outcome, ReadyOutcome::Ready { .. })
        ));

        drop(conn1);
        worker1.kill_and_reap();

        // Worker 2 restarts; fake warden replies Status(Idle) to QueryStatus.
        let mut worker2 = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
        let (mut conn2, _) = accept_and_join(&cp, 82, 2);

        let (_, exit_rep) = read_worker_frame(&mut conn2);
        match exit_rep {
            WorkerMessage::ExitReport(rep) => {
                assert_eq!(rep.record.job_id, JobId::new(1, 2));
                assert_eq!(rep.record.reason, ExitReason::Failed);
            }
            other => panic!("expected ExitReport(Failed) for Idle warden cleanup, got {other:?}"),
        }
        assert_eq!(
            fs::read_to_string(blob_dir.join("terminated-2.txt"))
                .unwrap()
                .trim(),
            "0",
            "worker must send Terminate(grace_ms=0) to clean up Idle warden"
        );
        write_worker_msg(
            &mut conn2,
            &WorkerMessage::ExitAck {
                job_id: JobId::new(1, 2),
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
            },
            921,
        );
        write_worker_msg(
            &mut conn2,
            &WorkerMessage::DrainRequest(DrainRequest {
                lease_term: LeaseTerm(2),
                deadline_ms: 5_000,
            }),
            922,
        );
        loop {
            let (_, msg) = read_worker_frame(&mut conn2);
            match msg {
                WorkerMessage::DrainResponse(r) => {
                    assert!(r.accepted);
                    assert_eq!(r.active_jobs, 0, "Idle warden must NOT be marked Running");
                    assert_eq!(r.pending_exits, 0);
                    break;
                }
                WorkerMessage::ExitReport(_) => continue,
                other => panic!("unexpected frame waiting for DrainResponse: {other:?}"),
            }
        }

        drop(conn2);
        worker2.kill_and_reap();
    }
}

#[test]
fn lease_fence_immediately_expired_and_u64_max_durations_do_not_panic() {
    let tmp = TempDir::new("rvisor-n4-lease-edges");
    let fake_warden = write_fake_warden_launcher(&tmp.0, "standard");
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // 1. lease_duration_ms == fence_margin_ms and lease_duration_ms < fence_margin_ms
    //    must both be treated as immediately expired (refusing spawns with StaleLeaseTerm).
    for (idx, (lease_ms, margin_ms)) in [(5_000u64, 5_000u64), (3_000, 5_000)]
        .into_iter()
        .enumerate()
    {
        let blob_dir = tmp.0.join(format!("blobs-exp-{idx}"));
        let journal_dir = tmp.0.join(format!("journal-exp-{idx}"));
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();

        let mut worker = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
        let (mut conn, _) =
            accept_and_join_with_lease(&cp, 91 + idx as u64, 1, lease_ms, margin_ms);

        write_worker_msg(
            &mut conn,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![make_spawn_item([0xF1; 16], 1, 1, 100, 32)],
            }),
            930 + idx as u64,
        );
        let (_, reply) = read_worker_frame(&mut conn);
        assert!(matches!(
            reply,
            WorkerMessage::SpawnAdmitReply(r)
                if r.decision == AdmitDecision::Refused(RefusalReason::StaleLeaseTerm)
        ));

        drop(conn);
        worker.kill_and_reap();
    }

    // 2. Large wire durations (u64::MAX in JoinResponse.lease_duration_ms and
    //    DrainRequest.deadline_ms) must not panic.
    let blob_dir = tmp.0.join("blobs-max");
    let journal_dir = tmp.0.join("journal-max");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let worker = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn, _) = accept_and_join_with_lease(&cp, 95, 1, u64::MAX, 5_000);

    write_worker_msg(
        &mut conn,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(1),
            deadline_ms: u64::MAX,
        }),
        935,
    );
    let (_, drain_resp) = read_worker_frame(&mut conn);
    assert!(matches!(
        drain_resp,
        WorkerMessage::DrainResponse(r) if r.accepted && r.active_jobs == 0
    ));

    drop(conn);
    let output = worker.wait_with_output();
    assert!(
        output.status.success(),
        "worker must exit cleanly without panicking on u64::MAX wire durations: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn delayed_stale_exit_ack_does_not_clear_newer_incarnation_outbox() {
    let tmp = TempDir::new("rvisor-n4-stale-exit-ack");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let mut worker = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn, _) = accept_and_join(&cp, 96, 1);

    let job_id = JobId::new(1, 1);

    // 1. Run incarnation (attempt=1, epoch=1), terminate it, and ack it.
    let item_v1 = make_spawn_item_with_epoch([0xFA; 16], 1, 1, 1, 100, 32);
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![item_v1],
        }),
        940,
    );
    let (_, _) = read_worker_frame(&mut conn);
    let (_, ready1) = read_worker_frame(&mut conn);
    assert!(matches!(
        ready1,
        WorkerMessage::SpawnReadyEvent(ev) if matches!(ev.outcome, ReadyOutcome::Ready { .. })
    ));

    write_worker_msg(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id,
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        941,
    );
    let (_, _) = read_worker_frame(&mut conn);
    let (_, exit1) = read_worker_frame(&mut conn);
    assert!(matches!(
        exit1,
        WorkerMessage::ExitReport(rep)
            if rep.record.job_id == job_id
                && rep.record.attempt == Attempt(1)
                && rep.record.epoch == PlacementEpoch(1)
    ));
    write_worker_msg(
        &mut conn,
        &WorkerMessage::ExitAck {
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
        },
        942,
    );

    // 2. Run a newer incarnation of the SAME job_id at (attempt=2, epoch=2) and terminate it.
    let item_v2 = make_spawn_item_with_epoch([0xFB; 16], 1, 2, 2, 100, 32);
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![item_v2],
        }),
        943,
    );
    let mut got_admit2 = false;
    let mut got_ready2 = false;
    while !got_admit2 || !got_ready2 {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::SpawnAdmitReply(r) => {
                assert_eq!(r.decision, AdmitDecision::Admitted);
                got_admit2 = true;
            }
            WorkerMessage::SpawnReadyEvent(ev) => {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                got_ready2 = true;
            }
            WorkerMessage::ExitReport(_) => continue,
            other => panic!("unexpected frame spawning incarnation 2: {other:?}"),
        }
    }

    write_worker_msg(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id,
            epoch: PlacementEpoch(2),
            grace_ms: 1_000,
        }),
        944,
    );
    let mut got_term2 = false;
    let mut got_exit2 = false;
    while !got_term2 || !got_exit2 {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::TerminateResponse(r) => {
                assert_eq!(r.status, TerminateStatus::Delivered);
                got_term2 = true;
            }
            WorkerMessage::ExitReport(rep)
                if rep.record.job_id == job_id
                    && rep.record.attempt == Attempt(2)
                    && rep.record.epoch == PlacementEpoch(2) =>
            {
                got_exit2 = true;
            }
            WorkerMessage::ExitReport(rep)
                if rep.record.job_id == job_id
                    && rep.record.attempt == Attempt(1)
                    && rep.record.epoch == PlacementEpoch(1) =>
            {
                // In-flight retry from incarnation 1 before ExitAck(1, 1) was processed.
                continue;
            }
            other => panic!("unexpected frame terminating incarnation 2: {other:?}"),
        }
    }

    // 3. Send delayed/mismatched ExitAcks carrying stale (attempt, epoch) combinations.
    for (corr, stale_attempt, stale_epoch) in [(945, 1, 1), (946, 2, 1), (947, 1, 2)] {
        write_worker_msg(
            &mut conn,
            &WorkerMessage::ExitAck {
                job_id,
                attempt: Attempt(stale_attempt),
                epoch: PlacementEpoch(stale_epoch),
            },
            corr,
        );
    }

    // DrainRequest must STILL show pending_exits == 1 (stale ExitAcks did NOT clear it).
    write_worker_msg(
        &mut conn,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(1),
            deadline_ms: 5_000,
        }),
        948,
    );
    let mut saw_retry_v2 = false;
    loop {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::DrainResponse(r) => {
                assert!(r.accepted);
                assert_eq!(
                    r.pending_exits, 1,
                    "stale ExitAck must NOT clear newer incarnation's outbox entry"
                );
                break;
            }
            WorkerMessage::ExitReport(rep) => {
                assert_eq!(rep.record.attempt, Attempt(2));
                assert_eq!(rep.record.epoch, PlacementEpoch(2));
                saw_retry_v2 = true;
            }
            other => panic!("unexpected frame waiting for DrainResponse: {other:?}"),
        }
    }

    // Confirm the unacked (attempt=2, epoch=2) entry is still retried by the outbox flusher.
    if !saw_retry_v2 {
        let (_, retry) = read_worker_frame(&mut conn);
        assert!(matches!(
            retry,
            WorkerMessage::ExitReport(rep)
                if rep.record.job_id == job_id
                    && rep.record.attempt == Attempt(2)
                    && rep.record.epoch == PlacementEpoch(2)
        ));
    }

    // 4. Now send the matching ExitAck(attempt=2, epoch=2) and verify outbox clears.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::ExitAck {
            job_id,
            attempt: Attempt(2),
            epoch: PlacementEpoch(2),
        },
        949,
    );
    write_worker_msg(
        &mut conn,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(1),
            deadline_ms: 5_000,
        }),
        950,
    );
    loop {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::DrainResponse(r) => {
                assert!(r.accepted);
                assert_eq!(r.pending_exits, 0);
                break;
            }
            WorkerMessage::ExitReport(_) => continue,
            other => panic!("unexpected frame waiting for final DrainResponse: {other:?}"),
        }
    }

    drop(conn);
    worker.kill_and_reap();
}

#[test]
fn expired_deadline_spawn_is_refused_after_cancel_and_after_completion() {
    let tmp = TempDir::new("rvisor-n4-expired-deadline");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();
    let mut worker = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn, _) = accept_and_join(&cp, 77, 1);

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;

    // Case 1: CancelRequest with an already-expired deadline returns Cancelled without
    // storing a tombstone; a delayed SpawnBatch with that expired deadline MUST be
    // refused (Tombstoned) and never launch a warden.
    let cancel_req_id = [0xD1; 16];
    let expired_deadline = now_ms.saturating_sub(1_000);
    write_worker_msg(
        &mut conn,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            request_id: cancel_req_id,
            attempt: Attempt(1),
            deadline_unix_ms: expired_deadline,
        }),
        960,
    );
    let (_, cancel_resp) = read_worker_frame(&mut conn);
    assert!(matches!(
        cancel_resp,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Cancelled
    ));

    let mut delayed_cancelled_item = make_spawn_item(cancel_req_id, 1, 1, 200, 64);
    delayed_cancelled_item.deadline_unix_ms = expired_deadline;
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![delayed_cancelled_item],
        }),
        961,
    );
    let (_, admit_cancelled) = read_worker_frame(&mut conn);
    assert!(
        matches!(
            admit_cancelled,
            WorkerMessage::SpawnAdmitReply(r)
                if r.request_id == cancel_req_id
                    && r.decision == AdmitDecision::Refused(RefusalReason::Tombstoned)
        ),
        "expected Refused(Tombstoned) for delayed spawn after expired cancel, got: {admit_cancelled:?}"
    );
    assert_eq!(launch_count(&blob_dir, 1), 0);

    // Case 2: A request completes before a short deadline, then its completed_requests
    // entry expires and is pruned; a delayed SpawnBatch with that same expired deadline
    // MUST be refused (Tombstoned) rather than re-launching the warden.
    let short_req_id = [0xD2; 16];
    let short_deadline = now_ms + 800;
    let mut short_item = make_spawn_item(short_req_id, 2, 1, 200, 64);
    short_item.deadline_unix_ms = short_deadline;
    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![short_item],
        }),
        962,
    );
    let (_, admit_short) = read_worker_frame(&mut conn);
    assert!(matches!(
        admit_short,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
    ));
    let (_, ready_short) = read_worker_frame(&mut conn);
    assert!(matches!(
        ready_short,
        WorkerMessage::SpawnReadyEvent(ev) if matches!(ev.outcome, ReadyOutcome::Ready { .. })
    ));
    assert_eq!(launch_count(&blob_dir, 2), 1);

    // Terminate and ack exit before the deadline passes.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: JobId::new(1, 2),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        963,
    );
    let (_, term_resp) = read_worker_frame(&mut conn);
    assert!(matches!(
        term_resp,
        WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered
    ));
    let (_, exit_rep) = read_worker_frame(&mut conn);
    assert!(matches!(exit_rep, WorkerMessage::ExitReport(_)));
    write_worker_msg(
        &mut conn,
        &WorkerMessage::ExitAck {
            job_id: JobId::new(1, 2),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
        },
        964,
    );

    // Wait until wall clock is strictly past short_deadline so prune_expired_entries
    // evicts the completed_requests entry.
    loop {
        let cur_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        if cur_ms > short_deadline {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }

    write_worker_msg(
        &mut conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![short_item],
        }),
        965,
    );
    loop {
        let (_, msg) = read_worker_frame(&mut conn);
        match msg {
            WorkerMessage::ExitReport(_) => continue,
            WorkerMessage::SpawnAdmitReply(r) => {
                assert_eq!(r.request_id, short_req_id);
                assert_eq!(
                    r.decision,
                    AdmitDecision::Refused(RefusalReason::Tombstoned),
                    "delayed spawn past completed-request deadline must be refused"
                );
                break;
            }
            other => panic!("unexpected frame waiting for expired SpawnAdmitReply: {other:?}"),
        }
    }
    assert_eq!(
        launch_count(&blob_dir, 2),
        1,
        "expired delayed spawn must never re-launch an already-exited job"
    );

    drop(conn);
    worker.kill_and_reap();
}

#[cfg(not(target_os = "linux"))]
#[test]
fn image_build_spawn_is_refused_with_unsupported_build_and_starts_nothing() {
    let tmp = TempDir::new("rvisor-worker-img-build");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    let fake_warden = write_fake_warden_launcher(&tmp.0, "normal");

    let cp = TcpListener::bind("127.0.0.1:0").expect("bind mock cp");
    let cp_addr = cp.local_addr().unwrap();
    let mut worker = spawn_worker(cp_addr, &blob_dir, &journal_dir, &fake_warden, None);
    let (mut conn, _) = accept_and_join(&cp, 52, 1);

    let mut item = make_spawn_item([0xE1; 16], 1, 1, 200, 64);
    item.source = SpawnSource::ImageBuild {
        spec: BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            [0xBB; 32],
        ),
    };
    let batch = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        items: vec![item],
    });
    conn.write_all(
        &batch
            .encode_frame_with_version(PROTOCOL_VERSION, 970)
            .unwrap(),
    )
    .expect("write SpawnBatch");

    let (_, reply) = read_worker_frame(&mut conn);
    assert!(
        matches!(
            reply,
            WorkerMessage::SpawnAdmitReply(r)
                if r.request_id == item.request_id
                    && r.job_id == item.job_id
                    && r.attempt == item.attempt
                    && r.decision == AdmitDecision::Refused(RefusalReason::UnsupportedBuild)
        ),
        "expected Refused(UnsupportedBuild), got: {reply:?}"
    );

    // Drain acts as a barrier and confirms no job was tracked or started.
    write_worker_msg(
        &mut conn,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(1),
            deadline_ms: 5_000,
        }),
        971,
    );
    let (_, drain) = read_worker_frame(&mut conn);
    assert!(
        matches!(
            drain,
            WorkerMessage::DrainResponse(r)
                if r.accepted && r.active_jobs == 0 && r.pending_exits == 0
        ),
        "expected empty DrainResponse, got: {drain:?}"
    );
    assert_eq!(launch_count(&blob_dir, 1), 0);

    drop(conn);
    worker.kill_and_reap();
}

#[test]
fn net_tunnel_socket_is_bound_before_join_request() {
    let tmp = TempDir::new("rvisor-net-bind-before-join");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    // Reserve an ephemeral UDP address and release it so the worker can bind it explicitly.
    let probe = UdpSocket::bind("127.0.0.1:0").expect("bind ephemeral UDP probe");
    let tunnel_addr = probe.local_addr().unwrap();
    drop(probe);

    let cp = TcpListener::bind("127.0.0.1:0").expect("bind mock cp");
    let cp_addr = cp.local_addr().unwrap();

    let child = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
            .arg("--control-plane")
            .arg(cp_addr.to_string())
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--journal-dir")
            .arg(&journal_dir)
            .arg("--net")
            .arg("--net-tunnel-bind")
            .arg(tunnel_addr.to_string()),
    );

    let mut conn = accept_with_timeout(&cp, Duration::from_secs(5));
    let (hdr, msg) = read_worker_frame(&mut conn);
    let req = match msg {
        WorkerMessage::JoinRequest(req) => req,
        other => panic!("expected JoinRequest, got {other:?}"),
    };
    assert_eq!(
        req.tunnel_addr,
        tunnel_addr.to_string(),
        "JoinRequest must carry the bound tunnel address"
    );

    // At the moment the scheduler receives JoinRequest (before JoinResponse is sent),
    // the worker's switch tunnel socket must already be bound to `tunnel_addr`.
    let bind_err = UdpSocket::bind(tunnel_addr)
        .expect_err("worker tunnel socket must already be bound when JoinRequest arrives");
    assert_eq!(
        bind_err.kind(),
        ErrorKind::AddrInUse,
        "expected AddrInUse while worker holds {tunnel_addr}, got: {bind_err}"
    );

    write_worker_msg(
        &mut conn,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 71,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x33; 32],
            telemetry_interval_ms: 500,
        }),
        hdr.correlation_id,
    );

    // Close the control-plane connection so the worker shuts down cleanly.
    drop(conn);
    let output = child.wait_with_output();
    assert!(
        output.status.success(),
        "worker should exit cleanly on CP EOF: {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn net_tunnel_bind_failure_exits_before_attempting_join() {
    let tmp = TempDir::new("rvisor-net-bind-fail-no-join");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let occupied = UdpSocket::bind("127.0.0.1:0").expect("bind occupied UDP socket");
    let occupied_addr = occupied.local_addr().unwrap();

    let cp = TcpListener::bind("127.0.0.1:0").expect("bind mock cp");
    cp.set_nonblocking(true).unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let child = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
            .arg("--control-plane")
            .arg(cp_addr.to_string())
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--journal-dir")
            .arg(&journal_dir)
            .arg("--net")
            .arg("--net-tunnel-bind")
            .arg(occupied_addr.to_string()),
    );

    let output = child.wait_with_output();
    assert!(
        !output.status.success(),
        "worker must fail startup when tunnel_bind is occupied"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!("switch tunnel bind {occupied_addr}: ")),
        "expected switch tunnel bind error in stderr, got: {stderr}"
    );
    assert_eq!(
        cp.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock,
        "worker must not connect or attempt join when tunnel bind fails"
    );

    drop(occupied);
}

#[test]
fn join_request_carries_ephemeral_tunnel_addr_with_real_port() {
    let tmp = TempDir::new("rvisor-net-ephemeral-tunnel-join");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let cp = TcpListener::bind("127.0.0.1:0").expect("bind mock cp");
    let cp_addr = cp.local_addr().unwrap();

    let child = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
            .arg("--control-plane")
            .arg(cp_addr.to_string())
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--journal-dir")
            .arg(&journal_dir)
            .arg("--net")
            .arg("--net-tunnel-bind")
            .arg("127.0.0.1:0"),
    );

    let mut conn = accept_with_timeout(&cp, Duration::from_secs(5));
    let (hdr, msg) = read_worker_frame(&mut conn);
    let req = match msg {
        WorkerMessage::JoinRequest(req) => req,
        other => panic!("expected JoinRequest, got {other:?}"),
    };
    let parsed: SocketAddr = req
        .tunnel_addr
        .parse()
        .expect("tunnel_addr must parse as a SocketAddr");
    assert_eq!(
        parsed.ip(),
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    );
    assert_ne!(
        parsed.port(),
        0,
        "JoinRequest must carry the OS-assigned tunnel port, not 0"
    );

    let bind_err = UdpSocket::bind(parsed)
        .expect_err("reported tunnel_addr must be actively bound by the worker");
    assert_eq!(bind_err.kind(), ErrorKind::AddrInUse);

    write_worker_msg(
        &mut conn,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 72,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x44; 32],
            telemetry_interval_ms: 500,
        }),
        hdr.correlation_id,
    );

    drop(conn);
    let output = child.wait_with_output();
    assert!(
        output.status.success(),
        "worker should exit cleanly on CP EOF: {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn join_request_has_empty_tunnel_addr_without_net() {
    let tmp = TempDir::new("rvisor-no-net-tunnel-join");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let cp = TcpListener::bind("127.0.0.1:0").expect("bind mock cp");
    let cp_addr = cp.local_addr().unwrap();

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

    let mut conn = accept_with_timeout(&cp, Duration::from_secs(5));
    let (hdr, msg) = read_worker_frame(&mut conn);
    let req = match msg {
        WorkerMessage::JoinRequest(req) => req,
        other => panic!("expected JoinRequest, got {other:?}"),
    };
    assert!(
        req.tunnel_addr.is_empty(),
        "without --net JoinRequest::tunnel_addr must be empty, got {:?}",
        req.tunnel_addr
    );

    write_worker_msg(
        &mut conn,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 73,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x55; 32],
            telemetry_interval_ms: 500,
        }),
        hdr.correlation_id,
    );

    drop(conn);
    let output = child.wait_with_output();
    assert!(
        output.status.success(),
        "worker should exit cleanly on CP EOF: {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}
