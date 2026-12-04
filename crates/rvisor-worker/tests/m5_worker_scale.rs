#![forbid(unsafe_code)]

//! Comprehensive integration tests for M5 Package C6 (`rvisor-worker` at scale):
//! - Wire v1 (`N-1`) vs v2 (`N`) protocol negotiation
//! - Periodic `TelemetryBatch` with monotonic sorted per-shard `ShardWatermark`s
//! - Monotonic lease renewal forwarding `WardenControlMessage::RenewLease` to real
//!   `rvisor-warden-control::WardenControlServer` instances
//! - Self-fencing on lease renewal refusal and on control-plane partition expiry
//! - Spot exposure budget enforcement & `SnapshotRequest`/`SnapshotResponse` fencing
//! - Loopback IMDSv2 server driving rebalance cordon and reclaim immediate telemetry
//! - Pre-started `WardenPool` acquire, async replenishment, and zero-leak cleanup

use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobStore, ColdBootSpec, ENVELOPE_VERSION, IndexEnvelope, IndexKind, LocalDirStore, MemoryStore,
};
use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, CancelRequest, CancelStatus, ExitReason,
    ExitRecord, FrameHeader, HashAlgorithm, JobId, JobLimits, JobRuntime, JoinResponse, LeaderTerm,
    LeaseRenewResponse, LeaseTerm, MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION,
    PlacementEpoch, RECORD_VERSION, ReadyOutcome, RefusalReason, ShardWatermark, SnapshotMode,
    SnapshotParts, SnapshotRequest, SnapshotStatus, SpawnBatch, SpawnItem, SpawnMode, SpawnSource,
    TelemetryBatch, TerminateRequest, TerminateStatus, WardenControlMessage, WardenStatus,
    WorkerMessage,
};
use rvisor_warden_control::{ControlCommand, WardenControlServer, WardenSnapshotCommitted};
use rvisor_worker::{
    BlobSpecValidator, IMAGE_BUILD_SPEC_MAGIC, SnapshotCommitEvent, SnapshotCommittedHook,
    WardenPool, WardenPoolConfig, WorkerConfig,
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
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

/// Write a POSIX shell launcher that `exec`s this test binary in M5 fake-warden
/// mode backed by real `rvisor_warden_control::WardenControlServer`.
fn write_m5_warden_launcher(dir: &Path, mode: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    let script_path = dir.join(format!("m5-warden-{mode}.sh"));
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
         export RVISOR_M5_WARDEN_SOCK=\"$SOCK\"\n\
         export RVISOR_M5_WARDEN_BLOB=\"$BLOB\"\n\
         export RVISOR_M5_WARDEN_EXIT=\"$JOURNAL\"\n\
         export RVISOR_M5_WARDEN_MODE=\"{mode}\"\n\
         exec \"{}\" --exact m5_warden_helper_mode --nocapture\n",
        exe.display()
    );
    fs::write(&script_path, script).expect("write launcher");
    let mut perms = fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).expect("chmod launcher");
    script_path
}

#[test]
fn m5_warden_helper_mode() {
    let Ok(sock_path) = std::env::var("RVISOR_M5_WARDEN_SOCK") else {
        return;
    };
    let blob_dir = PathBuf::from(std::env::var("RVISOR_M5_WARDEN_BLOB").unwrap_or_default());
    let exit_journal = PathBuf::from(std::env::var("RVISOR_M5_WARDEN_EXIT").unwrap_or_default());
    let mode = std::env::var("RVISOR_M5_WARDEN_MODE").unwrap_or_else(|_| "standard".into());

    if mode == "v1_only_reattach" {
        run_v1_only_reattach_helper(&sock_path, &blob_dir, &exit_journal);
        return;
    }

    if mode == "slow_bind" && !wait_for_file(&blob_dir.join("bind"), Duration::from_secs(20)) {
        return;
    }
    let helper_start = Instant::now();

    // Record pid atomically before binding the control socket so pool readiness waits
    // (`WardenPool::wait_until_ready`) never race with pid file discovery.
    let pid = std::process::id();
    let pid_tmp = blob_dir.join(format!(".pid-{pid}.tmp"));
    let pid_log = blob_dir.join(format!("pid-{pid}.txt"));
    if fs::write(&pid_tmp, format!("{pid}\n")).is_ok() {
        let _ = fs::rename(&pid_tmp, &pid_log);
    }

    let server = WardenControlServer::bind(&sock_path).expect("bind WardenControlServer");

    let start = match server.recv_command_timeout(Duration::from_secs(20)) {
        Ok(Some(ControlCommand::StartColdBoot(s))) => s,
        _ => return,
    };
    // Upper bound on the fence this start carried. Sampling the server's fence here instead
    // races a `RenewLease` the worker queued while this helper was still starting.
    let initial_deadline =
        Instant::now().checked_add(Duration::from_millis(start.lease_deadline_ms));

    let job_pid_file = blob_dir.join(format!(
        "job-{}-{}.pid",
        start.job_id.shard, start.job_id.sequence
    ));
    let _ = fs::write(&job_pid_file, format!("{}\n", std::process::id()));
    let _ = fs::write(
        blob_dir.join(format!(
            "start-lease-{}-{}.txt",
            start.job_id.shard, start.job_id.sequence
        )),
        start.lease_deadline_ms.to_string(),
    );

    if mode == "slow_ready" {
        thread::sleep(Duration::from_millis(350));
    }

    server.notify_ready().expect("notify_ready");

    let mut logged_renew = false;
    loop {
        if helper_start.elapsed() >= Duration::from_secs(20) {
            break;
        }
        // Honor monotonic lease fence on standard helpers so mid-test panics
        // never orphan helper processes; `ignore_terminate` intentionally relies
        // on the worker's hard-kill self-fence (still bounded by the 20s cap above).
        if mode != "ignore_terminate"
            && server.lease_fence().is_some_and(|fence| fence.is_expired())
        {
            break;
        }

        if !logged_renew
            && let (Some(init), Some(cur)) = (
                initial_deadline,
                server.lease_fence().and_then(|f| f.deadline()),
            )
            && cur > init
        {
            logged_renew = true;
            let renew_file = blob_dir.join(format!(
                "renewed-{}-{}.txt",
                start.job_id.shard, start.job_id.sequence
            ));
            let _ = fs::write(&renew_file, "extended\n");
        }

        match server.recv_command_timeout(Duration::from_millis(10)) {
            Ok(Some(ControlCommand::Terminate(t))) => {
                if mode == "ignore_terminate" {
                    // Simulate unresponsive warden so worker hard-kill fence is exercised.
                    continue;
                }
                // Like the real warden: grace 0 is an immediate SIGKILL.
                let (reason, exit_code) = if t.grace_ms == 0 {
                    (ExitReason::Killed, 9)
                } else {
                    (ExitReason::Exited, 0)
                };
                let rec = ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: start.job_id,
                    reason,
                    worker_id: start.worker_id,
                    epoch: start.epoch,
                    attempt: start.attempt,
                    exit_code,
                    exited_at_unix_ms: now_unix_ms(),
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                };
                write_exit_journal_atomic(&exit_journal, &rec);
                let _ = server.notify_exited(rec);
                thread::sleep(Duration::from_millis(15));
                break;
            }
            Ok(Some(ControlCommand::Snapshot {
                request,
                client_id,
                correlation_id,
            })) => {
                let store = LocalDirStore::open(&blob_dir).expect("open helper blob dir");
                let mut payload = b"RVSM".to_vec();
                payload.extend_from_slice(&start.job_id.to_le_bytes());
                payload.extend_from_slice(&request.epoch.0.to_le_bytes());
                payload.extend_from_slice(&now_unix_ms().to_le_bytes());
                let (manifest, _) = store
                    .put_index(&IndexEnvelope {
                        version: ENVELOPE_VERSION,
                        kind: IndexKind::Manifest,
                        refs: Vec::new(),
                        payload,
                    })
                    .expect("persist helper manifest");
                let _ = server.notify_snapshot_result(
                    client_id,
                    correlation_id,
                    Ok(WardenSnapshotCommitted {
                        manifest,
                        captured_parts: request.parts,
                        bytes_written: 0,
                    }),
                );
            }
            Ok(Some(_)) | Ok(None) => continue,
            Err(_) => break,
        }
    }
}

fn run_v1_only_reattach_helper(sock_path: &str, blob_dir: &Path, exit_journal: &Path) {
    let _ = fs::remove_file(sock_path);
    let listener = UnixListener::bind(sock_path).expect("bind v1 helper socket");
    listener.set_nonblocking(true).expect("nonblocking");
    let start_wall = Instant::now();
    let mut active_start: Option<rvisor_protocol::WardenStartColdBoot> = None;

    while start_wall.elapsed() < Duration::from_secs(20) {
        let mut stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            Err(_) => break,
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

        while start_wall.elapsed() < Duration::from_secs(20) {
            let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
            match stream.read(&mut hdr_buf) {
                Ok(0) => break,
                Ok(mut got) => {
                    while got < hdr_buf.len() {
                        match stream.read(&mut hdr_buf[got..]) {
                            Ok(0) => return,
                            Ok(n) => got += n,
                            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                            Err(_) => return,
                        }
                    }
                    let hdr = FrameHeader::decode(&hdr_buf).expect("decode warden hdr");
                    let mut full =
                        Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
                    full.extend_from_slice(&hdr_buf);
                    let mut payload = vec![0u8; hdr.payload_len as usize];
                    if stream.read_exact(&mut payload).is_err() {
                        break;
                    }
                    full.extend_from_slice(&payload);
                    let (_, msg) = WardenControlMessage::decode_frame(&full).expect("decode msg");

                    // Record if a v2-only frame or v2 header version is ever sent after re-attach!
                    if active_start.is_some()
                        && (hdr.version >= 2
                            || matches!(msg, WardenControlMessage::RenewLease { .. }))
                    {
                        let _ = fs::write(
                            blob_dir.join("v1-unexpected-v2.txt"),
                            format!("version={} msg={msg:?}\n", hdr.version),
                        );
                    }

                    match msg {
                        WardenControlMessage::StartColdBoot(s) => {
                            let job_pid_file = blob_dir
                                .join(format!("job-{}-{}.pid", s.job_id.shard, s.job_id.sequence));
                            let _ = fs::write(&job_pid_file, format!("{}\n", std::process::id()));
                            active_start = Some(s);
                            let frame = WardenControlMessage::Ready
                                .encode_frame_with_version(
                                    MIN_SUPPORTED_PROTOCOL_VERSION,
                                    hdr.correlation_id,
                                )
                                .unwrap();
                            let _ = stream.write_all(&frame);
                        }
                        WardenControlMessage::QueryStatus => {
                            let frame = WardenControlMessage::Status(WardenStatus::Running)
                                .encode_frame_with_version(
                                    MIN_SUPPORTED_PROTOCOL_VERSION,
                                    hdr.correlation_id,
                                )
                                .unwrap();
                            let _ = stream.write_all(&frame);
                        }
                        WardenControlMessage::Hello { .. } => {
                            // Simulate a legacy v1-only warden that does not upgrade to v2
                            // (ignores Hello without sending HelloAck(2)).
                        }
                        WardenControlMessage::Terminate(_) => {
                            if let Some(s) = active_start {
                                let rec = ExitRecord {
                                    record_version: RECORD_VERSION,
                                    job_id: s.job_id,
                                    reason: ExitReason::Exited,
                                    worker_id: s.worker_id,
                                    epoch: s.epoch,
                                    attempt: s.attempt,
                                    exit_code: 0,
                                    exited_at_unix_ms: now_unix_ms(),
                                    cpu_usec_total: 0,
                                    mem_byte_ms_total: 0,
                                };
                                write_exit_journal_atomic(exit_journal, &rec);
                                let frame = WardenControlMessage::Exited(rec)
                                    .encode_frame_with_version(
                                        MIN_SUPPORTED_PROTOCOL_VERSION,
                                        hdr.correlation_id,
                                    )
                                    .unwrap();
                                let _ = stream.write_all(&frame);
                                thread::sleep(Duration::from_millis(15));
                            }
                            let _ = fs::remove_file(sock_path);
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
    let _ = fs::remove_file(sock_path);
}

fn write_exit_journal_atomic(path: &Path, rec: &ExitRecord) {
    if path.as_os_str().is_empty() {
        return;
    }
    let tmp = path.with_extension("exit.tmp");
    if let Ok(bytes) = rec.encode()
        && let Ok(mut f) = File::create(&tmp)
        && f.write_all(&bytes).is_ok()
    {
        let _ = fs::rename(&tmp, path);
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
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
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("worker did not connect within {timeout:?}: {e}"),
        }
    }
}

fn read_frame_raw(stream: &mut TcpStream) -> std::io::Result<(FrameHeader, WorkerMessage)> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf)?;
    let hdr = FrameHeader::decode(&hdr_buf)
        .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload)?;
    full.extend_from_slice(&payload);
    WorkerMessage::decode_frame(&full)
        .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e.to_string()))
}

fn write_msg_ver(stream: &mut TcpStream, version: u16, msg: &WorkerMessage, corr: u64) {
    let bytes = msg.encode_frame_with_version(version, corr).unwrap();
    stream.write_all(&bytes).unwrap();
}

/// On a fenced session the worker either refuses a new `SpawnBatch` with
/// `StaleLeaseTerm` or closes the old connection to rejoin (#2228); it must
/// never admit a spawn on the fenced session.
fn assert_fenced_spawn_refused_or_closed(conn: &mut TcpStream, batch: SpawnBatch, corr: u64) {
    let bytes = WorkerMessage::SpawnBatch(batch)
        .encode_frame_with_version(PROTOCOL_VERSION, corr)
        .unwrap();
    if conn.write_all(&bytes).is_err() {
        return;
    }
    loop {
        match read_frame_raw(conn) {
            Ok((_, WorkerMessage::SpawnAdmitReply(r))) => {
                assert_eq!(
                    r.decision,
                    AdmitDecision::Refused(RefusalReason::StaleLeaseTerm)
                );
                return;
            }
            Ok(_) => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::UnexpectedEof
                        | ErrorKind::ConnectionReset
                        | ErrorKind::BrokenPipe
                        | ErrorKind::ConnectionAborted
                ) =>
            {
                return;
            }
            Err(e) => panic!("unexpected error reading fenced session: {e}"),
        }
    }
}

fn spawn_worker_with_args(
    cp_addr: SocketAddr,
    blob_dir: &Path,
    journal_dir: &Path,
    warden_bin: &Path,
    extra_args: &[String],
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
    for arg in extra_args {
        cmd.arg(arg);
    }
    ChildGuard::spawn(&mut cmd)
}

fn make_item(req_byte: u8, shard: u16, seq: u64, cpu_millis: u32, memory_mib: u32) -> SpawnItem {
    SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: [req_byte; 16],
        job_id: JobId::new(shard, seq),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        source: SpawnSource::ColdBoot {
            spec: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0xBB; 32],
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

fn read_frame_before(stream: &mut TcpStream, deadline: Instant) -> (FrameHeader, WorkerMessage) {
    loop {
        assert!(
            Instant::now() < deadline,
            "worker went quiet past the deadline"
        );
        match read_frame_raw(stream) {
            Ok(frame) => return frame,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => panic!("worker connection failed: {e}"),
        }
    }
}

fn wait_for_file(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.is_file() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    path.is_file()
}

#[cfg(target_os = "linux")]
fn wait_for_pid_exit(pid: u32, timeout: Duration) -> bool {
    let proc_path = PathBuf::from(format!("/proc/{pid}"));
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !proc_path.exists() {
            return true;
        }
        // Check if zombie (already exited, waiting for parent reap).
        if let Ok(stat) = fs::read_to_string(proc_path.join("stat"))
            && stat.contains(") Z ")
        {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    !proc_path.exists()
}

#[cfg(not(target_os = "linux"))]
fn wait_for_pid_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let alive = Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !alive {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    !Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[test]
fn older_protocol_join_response_is_refused_by_worker() {
    let tmp = TempDir::new("rvisor-m5-old-proto-refuse");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // 1. A JoinResponse framed with an older header version (v4) is refused at header decode.
    {
        let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
        let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
        let (hdr, msg) = read_frame_raw(&mut conn).unwrap();
        assert_eq!(hdr.version, PROTOCOL_VERSION);
        match msg {
            WorkerMessage::JoinRequest(req) => {
                assert_eq!(req.min_protocol_version, MIN_SUPPORTED_PROTOCOL_VERSION);
                assert_eq!(req.max_protocol_version, PROTOCOL_VERSION);
            }
            other => panic!("expected JoinRequest, got {other:?}"),
        }
        let mut raw = WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 101,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 800,
            fence_margin_ms: 100,
            tunnel_key: [0x11; 32],
            telemetry_interval_ms: 40,
        })
        .encode_frame_with_version(PROTOCOL_VERSION, hdr.correlation_id)
        .unwrap();
        raw[4..6].copy_from_slice(&4u16.to_le_bytes());
        conn.write_all(&raw).unwrap();
        let status = worker.0.take().unwrap().wait().unwrap();
        assert!(
            !status.success(),
            "worker must exit with error on v4 JoinResponse header"
        );
    }

    // 2. A v5-framed JoinResponse claiming negotiated_protocol_version = 1 is also refused.
    {
        let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
        let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
        let (hdr, _) = read_frame_raw(&mut conn).unwrap();
        let join_resp = WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: 1,
            worker_id: 101,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 800,
            fence_margin_ms: 100,
            tunnel_key: [0x11; 32],
            telemetry_interval_ms: 40,
        });
        write_msg_ver(&mut conn, PROTOCOL_VERSION, &join_resp, hdr.correlation_id);
        let status = worker.0.take().unwrap().wait().unwrap();
        assert!(
            !status.success(),
            "worker must exit with error on unsupported negotiated_protocol_version"
        );
    }
}

#[test]
fn v2_telemetry_watermarks_reflect_only_admitted_placements_and_locality() {
    let tmp = TempDir::new("rvisor-m5-telemetry");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let extra = vec![
        "--region-id".into(),
        "7".into(),
        "--az-id".into(),
        "13".into(),
        "--vpc-id".into(),
        "9001".into(),
    ];
    let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &extra);
    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));

    let (hdr, msg) = read_frame_raw(&mut conn).unwrap();
    let probe = match msg {
        WorkerMessage::JoinRequest(req) => req.probe,
        other => panic!("expected JoinRequest, got {other:?}"),
    };
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 202,
            lease_term: LeaseTerm(3),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x22; 32],
            telemetry_interval_ms: 60,
        }),
        hdr.correlation_id,
    );

    // 1. Refuse a high-sequence placement on shard 3 (oversized CPU -> NoCapacity):
    //    its sequence (999) must NEVER advance shard 3's watermark!
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![make_item(0x21, 3, 999, u32::MAX, 64)],
        }),
        20,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        match m {
            WorkerMessage::TelemetryBatch(_) => continue,
            WorkerMessage::SpawnAdmitReply(r) => {
                assert_eq!(
                    r.decision,
                    AdmitDecision::Refused(RefusalReason::NoCapacity)
                );
                break;
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    }

    // 2. Also cancel (tombstone) a request and push a delayed spawn on shard 5 seq 500:
    //    must be refused and must NOT appear in watermarks.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            request_id: [0x22; 16],
            attempt: Attempt(1),
            deadline_unix_ms: 4_000_000_000_000,
        }),
        21,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::CancelResponse(r) = m {
            assert_eq!(r.status, CancelStatus::Cancelled);
            break;
        }
    }
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![make_item(0x22, 5, 500, 100, 32)],
        }),
        22,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SpawnAdmitReply(r) = m {
            assert_eq!(
                r.decision,
                AdmitDecision::Refused(RefusalReason::Tombstoned)
            );
            break;
        }
    }

    // 3. Admit valid placements across shard 3 (seq 10, then out-of-order seq 7) and shard 1 (seq 5).
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![
                make_item(0x23, 3, 10, 200, 64),
                make_item(0x24, 1, 5, 300, 128),
                make_item(0x25, 3, 7, 100, 32),
            ],
        }),
        23,
    );

    let mut ready_count = 0;
    let mut latest_tel: Option<TelemetryBatch> = None;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        match m {
            WorkerMessage::SpawnReadyEvent(ev) => {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                ready_count += 1;
            }
            WorkerMessage::TelemetryBatch(tb)
                if tb.active_jobs == 3 && tb.watermarks.len() == 2 =>
            {
                latest_tel = Some(tb);
                if ready_count == 3 {
                    break;
                }
            }
            _ => {}
        }
    }

    let tb = latest_tel.expect("expected v2 TelemetryBatch reflecting 3 active jobs");
    assert_eq!(tb.worker_id, 202);
    assert_eq!(tb.lease_term, LeaseTerm(3));
    assert_eq!(tb.region_id, 7);
    assert_eq!(tb.az_id, 13);
    assert_eq!(tb.vpc_id, 9001);
    assert_eq!(tb.active_jobs, 3);
    assert_eq!(tb.free_cpu_millis, probe.total_cpu_millis - 600);
    assert_eq!(tb.free_memory_mib, probe.total_memory_mib - 224);
    assert_eq!(
        tb.watermarks,
        vec![
            ShardWatermark {
                shard_id: 1,
                last_applied_sequence: 5,
            },
            ShardWatermark {
                shard_id: 3,
                last_applied_sequence: 10,
            },
        ],
        "watermarks must be sorted by shard_id, monotonic, and exclude refused placements (3:999, 5:500)"
    );

    // Cleanly terminate all 3 sandboxes.
    for (shard, seq) in [(3, 10), (1, 5), (3, 7)] {
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                job_id: JobId::new(shard, seq),
                epoch: PlacementEpoch(1),
                grace_ms: 1_000,
            }),
            30 + seq,
        );
    }
    let mut exits = 0;
    while exits < 3 {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::ExitReport(rep) = m {
            write_msg_ver(
                &mut conn,
                PROTOCOL_VERSION,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                50 + exits,
            );
            exits += 1;
        }
    }

    drop(conn);
    worker.kill_and_reap();
}

#[test]
fn monotonic_lease_renewal_extends_warden_fence_and_survives_past_initial_lease() {
    lease_renewal_case(false);
}

#[test]
fn spawn_admitted_before_a_lease_renewal_starts_under_the_renewed_lease() {
    lease_renewal_case(true);
}

/// `slow_start`: the warden binds its socket only once the fence of the lease the spawn was
/// admitted under has passed, after a renewal was accepted. Otherwise the initial lease is kept
/// alive at its own length until the warden is `Ready` and only then renewed for long, so the
/// long renewal has to reach a live warden as `RenewLease`.
fn lease_renewal_case(slow_start: bool) {
    const LEASE_MS: u64 = 10_000;
    const MARGIN_MS: u64 = 2_000;
    let fenced_window = Duration::from_millis(LEASE_MS - MARGIN_MS);
    let tmp = TempDir::new("rvisor-m5-lease-renew");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let mode = if slow_start { "slow_bind" } else { "standard" };
    let warden_bin = write_m5_warden_launcher(&tmp.0, mode);

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));

    let (hdr, msg) = read_frame_raw(&mut conn).unwrap();
    assert!(matches!(msg, WorkerMessage::JoinRequest(_)));
    let join_time = Instant::now();
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 303,
            lease_term: LeaseTerm(1),
            lease_duration_ms: LEASE_MS,
            fence_margin_ms: MARGIN_MS,
            tunnel_key: [0x33; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr.correlation_id,
    );

    // Spawn a live warden backed by real `WardenControlServer`.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_item(0x31, 1, 1, 100, 32)],
        }),
        100,
    );
    let renew = |conn: &mut TcpStream, corr: u64, term: u64, duration_ms: u64, margin_ms: u64| {
        write_msg_ver(
            conn,
            PROTOCOL_VERSION,
            &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                worker_id: 303,
                lease_term: LeaseTerm(term),
                lease_duration_ms: duration_ms,
                fence_margin_ms: margin_ms,
                accepted: true,
            }),
            corr,
        );
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut got_ready = false;
    let mut renewed_at: Option<Instant> = None;
    while !got_ready || renewed_at.is_none() {
        let (rhdr, msg) = read_frame_before(&mut conn, deadline);
        match msg {
            WorkerMessage::SpawnReadyEvent(ev) => {
                assert!(
                    matches!(ev.outcome, ReadyOutcome::Ready { .. }),
                    "{:?} after {:?}",
                    ev.outcome,
                    join_time.elapsed()
                );
                got_ready = true;
            }
            WorkerMessage::LeaseRenewRequest(req) if renewed_at.is_none() => {
                assert_eq!(req.worker_id, 303);
                assert_eq!(req.current_lease_term, LeaseTerm(1));
                if !got_ready && !slow_start {
                    renew(&mut conn, rhdr.correlation_id, 1, LEASE_MS, MARGIN_MS);
                    continue;
                }
                renew(&mut conn, rhdr.correlation_id, 2, 30_000, 5_000);
                renewed_at = Some(Instant::now());
                if slow_start {
                    let past_admitted_fence =
                        join_time + fenced_window + Duration::from_millis(200);
                    thread::sleep(past_admitted_fence.saturating_duration_since(Instant::now()));
                    fs::write(blob_dir.join("bind"), b"").unwrap();
                }
            }
            _ => {}
        }
    }
    let renewed_at = renewed_at.unwrap();

    let start_lease_ms: u64 = fs::read_to_string(blob_dir.join("start-lease-1-1.txt"))
        .expect("warden records the lease its start carried")
        .parse()
        .unwrap();
    if slow_start {
        assert!(
            start_lease_ms > fenced_window.as_millis() as u64,
            "a start sent after a renewal must carry the renewed lease, got {start_lease_ms} ms"
        );
    } else {
        assert!(
            start_lease_ms <= fenced_window.as_millis() as u64,
            "a start must never carry more than the fenced lease in force, got {start_lease_ms} ms"
        );
        // The live warden's real `LeaseFence` was extended via `WardenControlMessage::RenewLease`.
        assert!(
            wait_for_file(&blob_dir.join("renewed-1-1.txt"), Duration::from_secs(30)),
            "worker must forward WardenControlMessage::RenewLease to live warden on accepted LeaseRenewResponse"
        );
    }

    // Any fence the warden held before the long renewal ends within one fenced window of it:
    // outlive that, so only the long renewal can be keeping the warden alive.
    let past_old_fence = renewed_at + fenced_window + Duration::from_millis(100);
    thread::sleep(past_old_fence.saturating_duration_since(Instant::now()));

    // Terminate at the new LeaseTerm(2) and verify clean delivery + exit.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(2),
            job_id: JobId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 20_000,
        }),
        101,
    );
    let mut delivered = false;
    let mut exited = false;
    while !delivered || !exited {
        let (_, m) = read_frame_before(&mut conn, deadline);
        match m {
            WorkerMessage::TerminateResponse(r) => {
                assert_eq!(r.status, TerminateStatus::Delivered);
                delivered = true;
            }
            WorkerMessage::ExitReport(rep) => {
                assert_eq!(rep.lease_term, LeaseTerm(2));
                assert_eq!(rep.record.job_id, JobId::new(1, 1));
                assert_eq!(rep.record.reason, ExitReason::Exited);
                exited = true;
            }
            _ => {}
        }
    }

    drop(conn);
    worker.kill_and_reap();
}

#[test]
fn self_fence_kills_live_wardens_on_renewal_refusal_and_partition_expiry() {
    let tmp = TempDir::new("rvisor-m5-self-fence");
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // --- Part A: Explicit LeaseRenewResponse { accepted: false } ---
    {
        let blob_dir = tmp.0.join("blobs-refused");
        let journal_dir = tmp.0.join("journal-refused");
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();
        let warden_bin = write_m5_warden_launcher(&tmp.0, "ignore_terminate");

        let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
        let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
        let (hdr, _) = read_frame_raw(&mut conn).unwrap();
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 401,
                lease_term: LeaseTerm(1),
                lease_duration_ms: 600,
                fence_margin_ms: 200,
                tunnel_key: [0x44; 32],
                telemetry_interval_ms: 5_000,
            }),
            hdr.correlation_id,
        );

        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![make_item(0x41, 1, 1, 100, 32)],
            }),
            200,
        );
        loop {
            let (_, m) = read_frame_raw(&mut conn).unwrap();
            if let WorkerMessage::SpawnReadyEvent(ev) = m {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                break;
            }
        }
        let warden_pid: u32 = fs::read_to_string(blob_dir.join("job-1-1.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();

        // Wait for LeaseRenewRequest and explicitly REFUSE it.
        loop {
            let (rhdr, m) = read_frame_raw(&mut conn).unwrap();
            if let WorkerMessage::LeaseRenewRequest(_) = m {
                write_msg_ver(
                    &mut conn,
                    PROTOCOL_VERSION,
                    &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                        worker_id: 401,
                        lease_term: LeaseTerm(1),
                        lease_duration_ms: 0,
                        fence_margin_ms: 0,
                        accepted: false,
                    }),
                    rhdr.correlation_id,
                );
                break;
            }
        }

        // Unresponsive warden must be hard-killed immediately upon self-fence!
        assert!(
            wait_for_pid_exit(warden_pid, Duration::from_secs(2)),
            "self-fencing on refused lease renewal must kill live warden pid {warden_pid}"
        );

        // Subsequent SpawnBatch on the fenced session must be refused with StaleLeaseTerm
        // or rejected because the fenced session already closed to rejoin (#2228).
        assert_fenced_spawn_refused_or_closed(
            &mut conn,
            SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![make_item(0x42, 1, 2, 100, 32)],
            },
            201,
        );

        drop(conn);
        worker.kill_and_reap();
    }

    // --- Part B: Control plane partitioned (no LeaseRenewResponse) past monotonic fence ---
    {
        let blob_dir = tmp.0.join("blobs-partition");
        let journal_dir = tmp.0.join("journal-partition");
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();
        let warden_bin = write_m5_warden_launcher(&tmp.0, "ignore_terminate");

        let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
        let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
        let (hdr, _) = read_frame_raw(&mut conn).unwrap();
        let grant_start = Instant::now();
        // 800ms lease, 300ms fence margin -> worker must self-fence at ~500ms, strictly < 800ms!
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 402,
                lease_term: LeaseTerm(1),
                lease_duration_ms: 800,
                fence_margin_ms: 300,
                tunnel_key: [0x45; 32],
                telemetry_interval_ms: 5_000,
            }),
            hdr.correlation_id,
        );

        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![make_item(0x43, 1, 1, 100, 32)],
            }),
            210,
        );
        loop {
            let (_, m) = read_frame_raw(&mut conn).unwrap();
            if let WorkerMessage::SpawnReadyEvent(ev) = m {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                break;
            }
        }
        let warden_pid: u32 = fs::read_to_string(blob_dir.join("job-1-1.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();

        // Read LeaseRenewRequest but DO NOT reply (simulate network partition!).
        loop {
            let (_, m) = read_frame_raw(&mut conn).unwrap();
            if matches!(m, WorkerMessage::LeaseRenewRequest(_)) {
                break;
            }
        }

        assert!(
            wait_for_pid_exit(warden_pid, Duration::from_secs(2)),
            "partitioned worker must self-fence and kill live warden pid {warden_pid}"
        );
        let kill_elapsed = grant_start.elapsed();
        assert!(
            kill_elapsed < Duration::from_millis(790),
            "warden must be killed before full 800ms lease lapse (killed at {kill_elapsed:?})"
        );

        // New spawns must be refused with StaleLeaseTerm (or the fenced session closed to rejoin).
        assert_fenced_spawn_refused_or_closed(
            &mut conn,
            SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![make_item(0x44, 1, 2, 100, 32)],
            },
            211,
        );

        drop(conn);
        worker.kill_and_reap();

        // A fresh worker join establishing a higher LeaseTerm(2) resumes accepting spawns cleanly.
        let cp_fresh = TcpListener::bind("127.0.0.1:0").unwrap();
        let cp_fresh_addr = cp_fresh.local_addr().unwrap();
        let mut worker_fresh =
            spawn_worker_with_args(cp_fresh_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
        let mut conn_fresh = accept_with_timeout(&cp_fresh, Duration::from_secs(3));
        let (hdr_fresh, _) = read_frame_raw(&mut conn_fresh).unwrap();
        write_msg_ver(
            &mut conn_fresh,
            PROTOCOL_VERSION,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 402,
                lease_term: LeaseTerm(2),
                lease_duration_ms: 30_000,
                fence_margin_ms: 5_000,
                tunnel_key: [0x46; 32],
                telemetry_interval_ms: 5_000,
            }),
            hdr_fresh.correlation_id,
        );
        write_msg_ver(
            &mut conn_fresh,
            PROTOCOL_VERSION,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(2),
                items: vec![make_item(0x45, 1, 3, 100, 32)],
            }),
            212,
        );
        let mut admitted_fresh = false;
        let mut ready_fresh = false;
        while !admitted_fresh || !ready_fresh {
            let (_, m) = read_frame_raw(&mut conn_fresh).unwrap();
            match m {
                WorkerMessage::SpawnAdmitReply(r) if r.job_id == JobId::new(1, 3) => {
                    assert_eq!(r.decision, AdmitDecision::Admitted);
                    admitted_fresh = true;
                }
                WorkerMessage::SpawnReadyEvent(ev) if ev.job_id == JobId::new(1, 3) => {
                    assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                    ready_fresh = true;
                }
                _ => {}
            }
        }
        // Cleanly terminate and force-reap the fresh warden before exiting the test.
        write_msg_ver(
            &mut conn_fresh,
            PROTOCOL_VERSION,
            &WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(2),
                job_id: JobId::new(1, 3),
                epoch: PlacementEpoch(1),
                grace_ms: 50,
            }),
            213,
        );
        loop {
            let (_, m) = read_frame_raw(&mut conn_fresh).unwrap();
            if let WorkerMessage::ExitReport(rep) = m
                && rep.record.job_id == JobId::new(1, 3)
            {
                break;
            }
        }
        drop(conn_fresh);
        worker_fresh.kill_and_reap();
    }
}

#[test]
fn exposure_budget_enforcement_and_snapshot_rpc_fencing() {
    let tmp = TempDir::new("rvisor-m5-exposure-snap");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // Reclaimable worker: 10s notice - 2s reserve = 8s usable at 10 MiB/s -> 80 MiB budget.
    let extra = vec![
        "--reclaimable".into(),
        "--reclaim-notice-ms".into(),
        "10000".into(),
        "--exposure-reserve-ms".into(),
        "2000".into(),
        "--initial-drain-rate-bps".into(),
        (10 * 1024 * 1024u64).to_string(),
    ];
    let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &extra);
    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));

    let (hdr, _) = read_frame_raw(&mut conn).unwrap();
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 505,
            lease_term: LeaseTerm(2),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x55; 32],
            telemetry_interval_ms: 60,
        }),
        hdr.correlation_id,
    );

    // 1. Admit Job 1 (64 MiB <= 80 MiB budget).
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            items: vec![make_item(0x51, 1, 1, 100, 64)],
        }),
        300,
    );
    let mut ready1 = false;
    while !ready1 {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SpawnReadyEvent(ev) = m {
            assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
            ready1 = true;
        }
    }

    // 2. Job 2 (32 MiB -> 64 + 32 = 96 MiB > 80 MiB) must be refused with NoCapacity!
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            items: vec![make_item(0x52, 1, 2, 100, 32)],
        }),
        301,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SpawnAdmitReply(r) = m {
            assert_eq!(
                r.decision,
                AdmitDecision::Refused(RefusalReason::NoCapacity)
            );
            break;
        }
    }

    // 3. Verify SnapshotRequest fencing: stale LeaseTerm, stale LeaderTerm, stale Epoch, NotFound.
    let fencing_cases = [
        (
            302,
            SnapshotRequest {
                leader_term: LeaderTerm(3),
                lease_term: LeaseTerm(1),
                job_id: JobId::new(1, 1),
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Pass,
                parts: SnapshotParts::FS_AND_MEMORY,
            },
            SnapshotStatus::StaleTerm,
        ),
        (
            303,
            SnapshotRequest {
                leader_term: LeaderTerm(2),
                lease_term: LeaseTerm(2),
                job_id: JobId::new(1, 1),
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Pass,
                parts: SnapshotParts::FS_AND_MEMORY,
            },
            SnapshotStatus::StaleTerm,
        ),
        (
            304,
            SnapshotRequest {
                leader_term: LeaderTerm(3),
                lease_term: LeaseTerm(2),
                job_id: JobId::new(1, 1),
                epoch: PlacementEpoch(99),
                mode: SnapshotMode::Pass,
                parts: SnapshotParts::FS_AND_MEMORY,
            },
            SnapshotStatus::StaleTerm,
        ),
        (
            305,
            SnapshotRequest {
                leader_term: LeaderTerm(3),
                lease_term: LeaseTerm(2),
                job_id: JobId::new(1, 999),
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Pass,
                parts: SnapshotParts::FS_AND_MEMORY,
            },
            SnapshotStatus::NotFound,
        ),
    ];
    for (corr, req, expected) in fencing_cases {
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::SnapshotRequest(req),
            corr,
        );
        loop {
            let (_, m) = read_frame_raw(&mut conn).unwrap();
            if let WorkerMessage::SnapshotResponse(r) = m {
                assert_eq!(r.status, expected);
                assert_eq!(r.captured_parts, SnapshotParts::NONE);
                assert_eq!(r.manifest, BlobId::ZERO);
                break;
            }
        }
    }

    // 4. Commit a Pass snapshot on Job 1 -> writes valid RVIX manifest blob and resets Job 1 exposure to 0!
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            job_id: JobId::new(1, 1),
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Pass,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        306,
    );
    let pass_manifest = loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SnapshotResponse(r) = m {
            assert_eq!(r.status, SnapshotStatus::Committed);
            assert_eq!(r.captured_parts, SnapshotParts::FS_AND_MEMORY);
            assert_eq!(r.dirty_bytes, 64 * 1024 * 1024);
            assert!(!r.manifest.is_zero());
            break r.manifest;
        }
    };
    let store = LocalDirStore::open(&blob_dir).unwrap();
    let env = IndexEnvelope::decode(&store.get(&pass_manifest).unwrap()).unwrap();
    assert_eq!(env.kind, IndexKind::Manifest);

    // Confirm LocalSnapshotBackend did NOT poison EWMA `drain_rate_bps` (remains 10 MiB/s)
    // and exposure dropped to 0 after the committed Pass.
    let post_pass_tb = loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::TelemetryBatch(tb) = m
            && tb.exposure_bytes == 0
        {
            break tb;
        }
    };
    assert_eq!(
        post_pass_tb.drain_rate_bps,
        10 * 1024 * 1024,
        "LocalSnapshotBackend metadata-only Pass must NOT inflate EWMA drain_rate_bps"
    );

    // 5. With Job 1's exposure reset to 0, Job 2 (32 MiB) is now admitted!
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            items: vec![make_item(0x53, 1, 2, 100, 32)],
        }),
        307,
    );
    let mut admitted2 = false;
    let mut ready2 = false;
    while !admitted2 || !ready2 {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        match m {
            WorkerMessage::SpawnAdmitReply(r) => {
                assert_eq!(r.decision, AdmitDecision::Admitted);
                admitted2 = true;
            }
            WorkerMessage::SpawnReadyEvent(ev) => {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                ready2 = true;
            }
            _ => {}
        }
    }

    // 6. SnapshotMode::Stop on Job 2 commits a manifest and kills Job 2; its exit reads Moved.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            job_id: JobId::new(1, 2),
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FILESYSTEM,
        }),
        308,
    );
    let mut stop_committed = false;
    let mut job2_exited = false;
    while !stop_committed || !job2_exited {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        match m {
            WorkerMessage::SnapshotResponse(r) => {
                assert_eq!(r.job_id, JobId::new(1, 2));
                assert_eq!(r.status, SnapshotStatus::Committed);
                assert_eq!(r.captured_parts, SnapshotParts::FILESYSTEM);
                stop_committed = true;
            }
            WorkerMessage::ExitReport(rep) if rep.record.job_id == JobId::new(1, 2) => {
                assert_eq!(rep.record.reason, ExitReason::Moved);
                job2_exited = true;
            }
            _ => {}
        }
    }

    // Cleanly terminate Job 1.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            job_id: JobId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        309,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::ExitReport(rep) = m
            && rep.record.job_id == JobId::new(1, 1)
        {
            break;
        }
    }

    drop(conn);
    worker.kill_and_reap();
}

#[derive(Default)]
struct MockImdsState {
    rebalance_active: bool,
    reclaim_active: bool,
    force_401_once: bool,
}

#[test]
fn imds_rebalance_cordons_and_reclaim_pushes_immediate_telemetry() {
    let tmp = TempDir::new("rvisor-m5-imds");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

    let imds_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let imds_addr = imds_listener.local_addr().unwrap();
    let imds_state = Arc::new(Mutex::new(MockImdsState::default()));
    let imds_tokens = Arc::new(AtomicUsize::new(0));
    let imds_stop = Arc::new(AtomicBool::new(false));

    let srv_state = Arc::clone(&imds_state);
    let srv_tokens = Arc::clone(&imds_tokens);
    let srv_stop = Arc::clone(&imds_stop);
    let imds_thread = thread::spawn(move || {
        imds_listener.set_nonblocking(true).unwrap();
        let mut active_token = String::new();
        while !srv_stop.load(Ordering::Acquire) {
            let (mut stream, _) = match imds_listener.accept() {
                Ok(pair) => pair,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => break,
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 4096];
            let Ok(n) = stream.read(&mut buf) else {
                continue;
            };
            let req = String::from_utf8_lossy(&buf[..n]);
            let first = req.lines().next().unwrap_or("");
            if first.starts_with("PUT /latest/api/token ") {
                let c = srv_tokens.fetch_add(1, Ordering::AcqRel) + 1;
                active_token = format!("imds-tok-{c}");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    active_token.len(),
                    active_token
                );
                let _ = stream.write_all(resp.as_bytes());
                continue;
            }
            let sent = req
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("x-aws-ec2-metadata-token")
                        .then(|| v.trim())
                })
                .unwrap_or("");
            let (reb, rec, reject_401) = {
                let mut g = srv_state.lock().unwrap();
                let f = g.force_401_once;
                g.force_401_once = false;
                (g.rebalance_active, g.reclaim_active, f)
            };
            if reject_401 || active_token.is_empty() || sent != active_token {
                let _ = stream.write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                continue;
            }
            if first.starts_with("GET /latest/meta-data/events/recommendations/rebalance ") && reb {
                let body = r#"{"noticeTime":"2026-11-29T08:48:00Z"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            } else if first.starts_with("GET /latest/meta-data/spot/instance-action ") && rec {
                let body = r#"{"action":"terminate","time":"2099-01-01T00:00:00Z"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        }
    });

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let extra = vec![
        "--reclaimable".into(),
        "--reclaim-notice-ms".into(),
        "120000".into(),
        "--imds-endpoint".into(),
        format!("http://{imds_addr}"),
        "--imds-poll-interval-ms".into(),
        "25".into(),
    ];
    let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &extra);
    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));

    let (hdr, _) = read_frame_raw(&mut conn).unwrap();
    // Long 60s periodic telemetry interval so ONLY immediate out-of-band push can arrive in < 1s!
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 606,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x66; 32],
            telemetry_interval_ms: 60_000,
        }),
        hdr.correlation_id,
    );

    // 1. Spawn Job 1 (kept running) and Job 10 (terminated without ExitAck so
    //    `exit_outbox` holds 1 pending exit when reclaim arrives).
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![
                make_item(0x61, 1, 1, 100, 64),
                make_item(0x69, 1, 10, 100, 64),
            ],
        }),
        400,
    );
    let mut ready_count = 0;
    while ready_count < 2 {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SpawnReadyEvent(ev) = m {
            assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
            ready_count += 1;
        }
    }
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: JobId::new(1, 10),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        4001,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::ExitReport(rep) = m
            && rep.record.job_id == JobId::new(1, 10)
        {
            // Intentionally do NOT send ExitAck yet so pending_exits == 1.
            break;
        }
    }

    // 2. Arm rebalance recommendation -> immediate cordon + telemetry, Job 1 stays running!
    {
        let mut g = imds_state.lock().unwrap();
        g.rebalance_active = true;
    }
    let reb_tb = loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        match m {
            WorkerMessage::TelemetryBatch(tb) => break tb,
            WorkerMessage::ExitReport(_) => continue,
            other => panic!("expected immediate TelemetryBatch on rebalance, got {other:?}"),
        }
    };
    assert!(reb_tb.draining, "rebalance must cordon worker");
    assert!(!reb_tb.reclaim_notice_received);
    assert_eq!(
        reb_tb.active_jobs, 1,
        "rebalance must NOT kill running jobs"
    );

    // New spawn must now be refused with Draining.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_item(0x62, 1, 2, 100, 64)],
        }),
        401,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        match m {
            WorkerMessage::ExitReport(_) => continue,
            WorkerMessage::SpawnAdmitReply(r) => {
                assert_eq!(r.decision, AdmitDecision::Refused(RefusalReason::Draining));
                break;
            }
            other => panic!("expected Draining refusal, got {other:?}"),
        }
    }

    // 3. Arm reclaim notice + trigger a 401 token refresh -> immediate TelemetryBatch + exit flush!
    let reclaim_armed_at = Instant::now();
    {
        let mut g = imds_state.lock().unwrap();
        g.force_401_once = true;
        g.reclaim_active = true;
    }
    let mut saw_reclaim_tel = None;
    let mut saw_exit_flush = false;
    while saw_reclaim_tel.is_none() || !saw_exit_flush {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        match m {
            WorkerMessage::TelemetryBatch(tb) if tb.reclaim_notice_received => {
                saw_reclaim_tel = Some(tb);
            }
            WorkerMessage::ExitReport(rep) if rep.record.job_id == JobId::new(1, 10) => {
                saw_exit_flush = true;
            }
            _ => {}
        }
    }
    assert!(
        reclaim_armed_at.elapsed() < Duration::from_secs(2),
        "reclaim TelemetryBatch + exit flush must arrive immediately without waiting for 60s tick"
    );
    let tb = saw_reclaim_tel.unwrap();
    assert!(tb.draining);
    assert!(tb.reclaim_notice_received);
    assert_eq!(tb.pending_exits, 1);
    assert!(
        tb.reclaim_deadline_ms > 0 && tb.reclaim_deadline_ms <= 120_000,
        "unexpected reclaim_deadline_ms: {}",
        tb.reclaim_deadline_ms
    );
    assert_eq!(tb.active_jobs, 1);
    assert!(
        imds_tokens.load(Ordering::Acquire) >= 2,
        "401 Unauthorized must trigger IMDSv2 token refresh"
    );

    // Cleanly terminate Job 1 (proving Job 1 survived rebalance & reclaim notice until stopped).
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: JobId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        402,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::ExitReport(rep) = m
            && rep.record.job_id == JobId::new(1, 1)
        {
            break;
        }
    }

    drop(conn);
    worker.kill_and_reap();
    imds_stop.store(true, Ordering::Release);
    imds_thread.join().unwrap();
}

#[test]
fn warden_pool_replenishes_serves_spawns_and_reaps_zero_leaks() {
    let tmp = TempDir::new("rvisor-m5-pool");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

    // --- Part A: Direct WardenPool lifecycle, async replenishment, and zero-leak drop ---
    {
        let pool_blobs = tmp.0.join("pool-direct-blobs");
        let pool_socks = tmp.0.join("pool-direct-socks");
        fs::create_dir_all(&pool_blobs).unwrap();
        fs::create_dir_all(&pool_socks).unwrap();

        let pool = WardenPool::start(WardenPoolConfig {
            target_size: 3,
            warden_bin: warden_bin.clone(),
            blob_dir: pool_blobs.clone(),
            socket_dir: pool_socks.clone(),
            inherit_stdout: false,
            nic_socket: false,
        })
        .unwrap();

        assert!(
            pool.wait_until_ready(3, Duration::from_secs(5)),
            "pool should pre-start 3 idle wardens"
        );
        assert_eq!(pool.ready_count(), 3);

        // Acquire 2 pre-started wardens, verify hits, and wait for async replenishment back to 3.
        let w1 = pool.try_acquire().expect("pool hit 1");
        let w2 = pool.try_acquire().expect("pool hit 2");
        assert_eq!(pool.stats().0, 2);
        drop(w1);
        drop(w2);

        assert!(
            pool.wait_until_ready(3, Duration::from_secs(5)),
            "pool must replenish back to 3 asynchronously"
        );
        assert!(pool.stats().2 >= 5, "at least 5 idle wardens spawned total");

        // Record every PID that ever started in this pool directory.
        let pids: Vec<u32> = fs::read_dir(&pool_blobs)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| fs::read_to_string(e.path()).ok())
            .filter_map(|s| s.trim().parse::<u32>().ok())
            .collect();
        assert!(pids.len() >= 5);

        // Drop pool and verify ZERO leaked child processes and ZERO leftover socket files!
        drop(pool);
        for pid in pids {
            assert!(
                wait_for_pid_exit(pid, Duration::from_secs(2)),
                "pooled warden pid {pid} leaked after WardenPool drop"
            );
        }
        let leftover_socks: Vec<_> = fs::read_dir(&pool_socks)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("sock"))
            .collect();
        assert!(
            leftover_socks.is_empty(),
            "leftover pooled sockets after shutdown: {leftover_socks:?}"
        );
    }

    // --- Part B: Full rvisor-worker --warden-pool-size 2 end-to-end ---
    {
        let cp = TcpListener::bind("127.0.0.1:0").unwrap();
        let cp_addr = cp.local_addr().unwrap();

        let extra = vec!["--warden-pool-size".into(), "2".into()];
        let mut worker =
            spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &extra);
        let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
        let (hdr, _) = read_frame_raw(&mut conn).unwrap();
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 707,
                lease_term: LeaseTerm(1),
                lease_duration_ms: 30_000,
                fence_margin_ms: 5_000,
                tunnel_key: [0x77; 32],
                telemetry_interval_ms: 5_000,
            }),
            hdr.correlation_id,
        );

        // Give the background pool a moment to pre-warm 2 idle wardens off the join path.
        let warm_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < warm_deadline {
            let sock_count = fs::read_dir(&journal_dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_name().to_string_lossy().starts_with("p-")
                        && e.file_name().to_string_lossy().ends_with(".sock")
                })
                .count();
            if sock_count >= 2 {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }

        // Spawn 2 sandboxes and confirm both serve from pre-started `p-*.sock` sockets.
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![
                    make_item(0x71, 1, 1, 100, 32),
                    make_item(0x72, 1, 2, 100, 32),
                ],
            }),
            500,
        );
        let mut pooled_endpoints = 0usize;
        let mut ready = 0usize;
        while ready < 2 {
            let (_, m) = read_frame_raw(&mut conn).unwrap();
            if let WorkerMessage::SpawnReadyEvent(ev) = m {
                match ev.outcome {
                    ReadyOutcome::Ready { control_endpoint } => {
                        if Path::new(&control_endpoint)
                            .file_name()
                            .and_then(|s| s.to_str())
                            .is_some_and(|name| name.starts_with("p-"))
                        {
                            pooled_endpoints += 1;
                        }
                        ready += 1;
                    }
                    other => panic!("expected Ready, got {other:?}"),
                }
            }
        }
        assert_eq!(
            pooled_endpoints, 2,
            "both sandboxes should acquire pre-started pooled wardens"
        );

        // Cleanly terminate both sandboxes.
        for seq in [1, 2] {
            write_msg_ver(
                &mut conn,
                PROTOCOL_VERSION,
                &WorkerMessage::TerminateRequest(TerminateRequest {
                    leader_term: LeaderTerm(1),
                    lease_term: LeaseTerm(1),
                    job_id: JobId::new(1, seq),
                    epoch: PlacementEpoch(1),
                    grace_ms: 1_000,
                }),
                500 + seq,
            );
        }
        let mut exits = 0;
        while exits < 2 {
            let (_, m) = read_frame_raw(&mut conn).unwrap();
            if let WorkerMessage::ExitReport(rep) = m {
                write_msg_ver(
                    &mut conn,
                    PROTOCOL_VERSION,
                    &WorkerMessage::ExitAck {
                        job_id: rep.record.job_id,
                        attempt: rep.record.attempt,
                        epoch: rep.record.epoch,
                    },
                    510 + exits,
                );
                exits += 1;
            }
        }

        // Close CP connection so worker exits cleanly and reaps all idle pooled wardens.
        drop(conn);
        let child_out = worker
            .0
            .take()
            .unwrap()
            .wait_with_output()
            .expect("wait for clean worker exit");
        assert!(child_out.status.success());

        // Confirm zero leftover pooled `p-*.sock` files remain after clean exit.
        let remaining_pooled: Vec<_> = fs::read_dir(&journal_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("p-"))
            .collect();
        assert!(
            remaining_pooled.is_empty(),
            "worker shutdown must reap all idle pooled wardens and sockets: {remaining_pooled:?}"
        );
    }
}

#[test]
fn lease_renew_rejects_inbound_peers_wrong_worker_unknown_corr_and_anchors_per_retry() {
    let tmp = TempDir::new("rvisor-m5-lease-hardening");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    let addr_file = tmp.0.join("listen.addr");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "ignore_terminate");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let extra = vec![
        "--addr-file".into(),
        addr_file.to_string_lossy().into_owned(),
    ];
    let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &extra);
    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr, _) = read_frame_raw(&mut conn).unwrap();

    // Initial lease: 1600ms total / 200ms margin => 1400ms fenced window.
    // Retry #1 fires at ~700ms, retry #2 at ~1050ms (retry_step = 350ms).
    let join_start = Instant::now();
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 801,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 1_600,
            fence_margin_ms: 200,
            tunnel_key: [0x81; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr.correlation_id,
    );

    // Spawn Job 1 (unresponsive to Terminate, so only worker self-fence kills it).
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_item(0x81, 1, 1, 100, 32)],
        }),
        700,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SpawnReadyEvent(ev) = m {
            assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
            break;
        }
    }
    let warden_pid: u32 = fs::read_to_string(blob_dir.join("job-1-1.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    // 1. Connect as an untrusted inbound `--listen` peer and send spoofed
    //    `LeaseRenewResponse { accepted: false }` AND `{ accepted: true, lease_duration_ms: u64::MAX }`.
    assert!(wait_for_file(&addr_file, Duration::from_secs(2)));
    let listen_addr: SocketAddr = fs::read_to_string(&addr_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    {
        let mut peer = TcpStream::connect(listen_addr).unwrap();
        peer.set_nodelay(true).unwrap();
        write_msg_ver(
            &mut peer,
            PROTOCOL_VERSION,
            &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                worker_id: 801,
                lease_term: LeaseTerm(1),
                lease_duration_ms: 0,
                fence_margin_ms: 0,
                accepted: false,
            }),
            1_000_000,
        );
        write_msg_ver(
            &mut peer,
            PROTOCOL_VERSION,
            &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                worker_id: 801,
                lease_term: LeaseTerm(99),
                lease_duration_ms: u64::MAX,
                fence_margin_ms: 0,
                accepted: true,
            }),
            1_000_001,
        );
    }

    // 2. Wait for retry #1 (`corr1`) and send wrong `worker_id` + unknown `correlation_id` on CP:
    //    ALL of these must be ignored without fencing or extending!
    let corr1 = loop {
        let (rhdr, m) = read_frame_raw(&mut conn).unwrap();
        if matches!(m, WorkerMessage::LeaseRenewRequest(_)) {
            break rhdr.correlation_id;
        }
    };
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
            worker_id: 999, // wrong worker_id with valid corr1
            lease_term: LeaseTerm(1),
            lease_duration_ms: 0,
            fence_margin_ms: 0,
            accepted: false,
        }),
        corr1,
    );
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
            worker_id: 801,
            lease_term: LeaseTerm(2),
            lease_duration_ms: 60_000,
            fence_margin_ms: 1_000,
            accepted: true,
        }),
        0xDEAD_BEEF, // unknown correlation_id
    );

    // 3. Wait for retry #2 (`corr2`, ~350ms after `corr1`) -> proves worker was NOT
    //    self-fenced by inbound peer / wrong worker_id AND was NOT extended by unknown corr / inbound peer!
    let corr2 = loop {
        let (rhdr, m) = read_frame_raw(&mut conn).unwrap();
        if matches!(m, WorkerMessage::LeaseRenewRequest(_)) && rhdr.correlation_id != corr1 {
            break rhdr.correlation_id;
        }
    };
    assert_ne!(corr1, corr2);
    assert!(
        !wait_for_pid_exit(warden_pid, Duration::from_millis(20)),
        "live warden must still be alive after spoofed inbound/wrong-worker/unknown-corr replies"
    );

    // 4. Sleep 60ms so `now - t1 >= 410ms` while `now - t2 ~ 60ms`, then reply to `corr1`
    //    with a 350ms fenced window (`550ms - 200ms`):
    //    - Anchoring to `corr1`'s `sent_at` (`t1`) immediately detects `remaining == 0` -> self-fence NOW!
    //    - Erroneously anchoring to `corr2` (`t2`) or `Instant::now()` would leave >= 290ms!
    thread::sleep(Duration::from_millis(60));
    let reply_sent = Instant::now();
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
            worker_id: 801,
            lease_term: LeaseTerm(2),
            lease_duration_ms: 550,
            fence_margin_ms: 200,
            accepted: true,
        }),
        corr1,
    );

    assert!(
        wait_for_pid_exit(warden_pid, Duration::from_millis(250)),
        "delayed reply to retry #1 must anchor to retry #1's sent_at and self-fence immediately"
    );
    assert!(
        reply_sent.elapsed() < Duration::from_millis(260)
            && join_start.elapsed() < Duration::from_millis(1_380),
        "self-fence must trigger immediately from retry #1 anchor rather than waiting for retry #2 or initial fence"
    );

    assert_fenced_spawn_refused_or_closed(
        &mut conn,
        SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(2),
            items: vec![make_item(0x82, 1, 2, 100, 32)],
        },
        701,
    );

    drop(conn);
    worker.kill_and_reap();
}

#[test]
fn self_fence_aborts_in_flight_spawn_and_kills_multiple_wardens_in_parallel() {
    let tmp = TempDir::new("rvisor-m5-fence-parallel");
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // --- Part A: In-flight slow spawn cannot emit `Ready` once worker self-fences ---
    {
        let blob_dir = tmp.0.join("blobs-inflight");
        let journal_dir = tmp.0.join("journal-inflight");
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();
        let warden_bin = write_m5_warden_launcher(&tmp.0, "slow_ready");

        let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
        let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
        let (hdr, _) = read_frame_raw(&mut conn).unwrap();
        // Renewal fires at ~150ms while `slow_ready` warden sleeps 350ms before Ready!
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 811,
                lease_term: LeaseTerm(1),
                lease_duration_ms: 450,
                fence_margin_ms: 150,
                tunnel_key: [0x82; 32],
                telemetry_interval_ms: 5_000,
            }),
            hdr.correlation_id,
        );

        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![make_item(0x83, 1, 1, 100, 32)],
            }),
            710,
        );
        let mut admitted = false;
        let mut refused_renew = false;
        let mut failed_outcome = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !failed_outcome {
            let (rhdr, m) = read_frame_raw(&mut conn).unwrap();
            match m {
                WorkerMessage::SpawnAdmitReply(r) => {
                    assert_eq!(r.decision, AdmitDecision::Admitted);
                    admitted = true;
                }
                WorkerMessage::LeaseRenewRequest(_) if !refused_renew => {
                    refused_renew = true;
                    write_msg_ver(
                        &mut conn,
                        PROTOCOL_VERSION,
                        &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                            worker_id: 811,
                            lease_term: LeaseTerm(1),
                            lease_duration_ms: 0,
                            fence_margin_ms: 0,
                            accepted: false,
                        }),
                        rhdr.correlation_id,
                    );
                }
                WorkerMessage::SpawnReadyEvent(ev) => match ev.outcome {
                    ReadyOutcome::Ready { .. } => {
                        panic!("in-flight spawn must NEVER emit Ready after self-fence");
                    }
                    ReadyOutcome::Failed { .. } => {
                        failed_outcome = true;
                    }
                },
                _ => {}
            }
        }
        assert!(admitted && refused_renew && failed_outcome);
        if let Ok(pid_str) = fs::read_to_string(blob_dir.join("job-1-1.pid"))
            && let Ok(pid) = pid_str.trim().parse::<u32>()
        {
            assert!(
                wait_for_pid_exit(pid, Duration::from_secs(2)),
                "aborted in-flight warden pid {pid} must be killed and reaped"
            );
        }

        drop(conn);
        worker.kill_and_reap();
    }

    // --- Part B: Multiple unresponsive sandboxes are killed in parallel promptly ---
    {
        let blob_dir = tmp.0.join("blobs-multi");
        let journal_dir = tmp.0.join("journal-multi");
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();
        let warden_bin = write_m5_warden_launcher(&tmp.0, "ignore_terminate");

        let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
        let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
        let (hdr, _) = read_frame_raw(&mut conn).unwrap();
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 812,
                lease_term: LeaseTerm(1),
                lease_duration_ms: 800,
                fence_margin_ms: 200,
                tunnel_key: [0x83; 32],
                telemetry_interval_ms: 5_000,
            }),
            hdr.correlation_id,
        );

        let items: Vec<SpawnItem> = (1..=4u64)
            .map(|seq| make_item(0x84 + seq as u8, 1, seq, 100, 32))
            .collect();
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items,
            }),
            720,
        );

        let mut ready_count = 0usize;
        let mut renew_corr = None;
        while ready_count < 4 {
            let (rhdr, m) = read_frame_raw(&mut conn).unwrap();
            match m {
                WorkerMessage::SpawnReadyEvent(ev) => {
                    assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                    ready_count += 1;
                }
                WorkerMessage::LeaseRenewRequest(_) => {
                    renew_corr = Some(rhdr.correlation_id);
                }
                _ => {}
            }
        }
        let pids: Vec<u32> = (1..=4u64)
            .map(|seq| {
                fs::read_to_string(blob_dir.join(format!("job-1-{seq}.pid")))
                    .unwrap()
                    .trim()
                    .parse::<u32>()
                    .unwrap()
            })
            .collect();

        let corr = match renew_corr {
            Some(c) => c,
            None => loop {
                let (rhdr, m) = read_frame_raw(&mut conn).unwrap();
                if matches!(m, WorkerMessage::LeaseRenewRequest(_)) {
                    break rhdr.correlation_id;
                }
            },
        };
        let fence_start = Instant::now();
        write_msg_ver(
            &mut conn,
            PROTOCOL_VERSION,
            &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                worker_id: 812,
                lease_term: LeaseTerm(1),
                lease_duration_ms: 0,
                fence_margin_ms: 0,
                accepted: false,
            }),
            corr,
        );

        for pid in pids {
            assert!(
                wait_for_pid_exit(pid, Duration::from_secs(2)),
                "sandbox pid {pid} must be killed promptly on parallel self-fence"
            );
        }
        assert!(
            fence_start.elapsed() < Duration::from_millis(600),
            "parallel self-fence across 4 unresponsive sandboxes took too long: {:?}",
            fence_start.elapsed()
        );

        drop(conn);
        worker.kill_and_reap();
    }
}

#[test]
fn reattach_on_expired_join_fences_surviving_warden() {
    let tmp = TempDir::new("rvisor-m5-reattach-expired");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // 1. Start Worker #1, spawn Job 1, then shut Worker #1 down cleanly so Job 1 survives.
    let mut worker1 = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
    let mut conn1 = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr1, _) = read_frame_raw(&mut conn1).unwrap();
    write_msg_ver(
        &mut conn1,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 821,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x85; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr1.correlation_id,
    );
    write_msg_ver(
        &mut conn1,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_item(0x89, 1, 1, 100, 32)],
        }),
        730,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn1).unwrap();
        if let WorkerMessage::SpawnReadyEvent(ev) = m {
            assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
            break;
        }
    }
    let warden_pid: u32 = fs::read_to_string(blob_dir.join("job-1-1.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    drop(conn1);
    let status1 = worker1.0.take().unwrap().wait().unwrap();
    assert!(status1.success());
    assert!(
        !wait_for_pid_exit(warden_pid, Duration::from_millis(20)),
        "warden pid {warden_pid} must survive clean Worker #1 exit so Worker #2 re-attaches it"
    );

    // 2. Restart Worker #2 on the same `--journal-dir` and grant an already-expired lease window
    //    (`lease_duration_ms <= fence_margin_ms`): Worker #2 MUST fence/stop the surviving warden!
    let mut worker2 = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
    let mut conn2 = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr2, _) = read_frame_raw(&mut conn2).unwrap();
    write_msg_ver(
        &mut conn2,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 821,
            lease_term: LeaseTerm(2),
            lease_duration_ms: 100,
            fence_margin_ms: 100,
            tunnel_key: [0x86; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr2.correlation_id,
    );

    assert!(
        wait_for_pid_exit(warden_pid, Duration::from_secs(2)),
        "re-attached surviving warden pid {warden_pid} must be fenced immediately on already-expired join"
    );

    // New spawns must also be refused with StaleLeaseTerm.
    write_msg_ver(
        &mut conn2,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(2),
            items: vec![make_item(0x8A, 1, 2, 100, 32)],
        }),
        731,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn2).unwrap();
        if let WorkerMessage::SpawnAdmitReply(r) = m {
            assert_eq!(
                r.decision,
                AdmitDecision::Refused(RefusalReason::StaleLeaseTerm)
            );
            break;
        }
    }

    drop(conn2);
    worker2.kill_and_reap();
}

#[test]
fn reattach_renews_lease_with_surviving_warden() {
    let tmp = TempDir::new("rvisor-m5-reattach-proto");
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    // Real WardenControlServer survives worker restart, re-attaches, and receives RenewLease.
    {
        let blob_dir = tmp.0.join("blobs-v5");
        let journal_dir = tmp.0.join("journal-v5");
        fs::create_dir_all(&blob_dir).unwrap();
        fs::create_dir_all(&journal_dir).unwrap();
        let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

        let mut worker1 =
            spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
        let mut conn1 = accept_with_timeout(&cp, Duration::from_secs(3));
        let (hdr1, _) = read_frame_raw(&mut conn1).unwrap();
        write_msg_ver(
            &mut conn1,
            PROTOCOL_VERSION,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 831,
                lease_term: LeaseTerm(1),
                lease_duration_ms: 15_000,
                fence_margin_ms: 5_000,
                tunnel_key: [0x87; 32],
                telemetry_interval_ms: 5_000,
            }),
            hdr1.correlation_id,
        );
        write_msg_ver(
            &mut conn1,
            PROTOCOL_VERSION,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![make_item(0x91, 1, 1, 100, 32)],
            }),
            740,
        );
        loop {
            let (_, m) = read_frame_raw(&mut conn1).unwrap();
            if let WorkerMessage::SpawnReadyEvent(ev) = m {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                break;
            }
        }
        drop(conn1);
        assert!(worker1.0.take().unwrap().wait().unwrap().success());

        // Restart Worker #2 with a short lease that renews to 30s -> must extend LeaseFence!
        let mut worker2 =
            spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);
        let mut conn2 = accept_with_timeout(&cp, Duration::from_secs(3));
        let (hdr2, _) = read_frame_raw(&mut conn2).unwrap();
        write_msg_ver(
            &mut conn2,
            PROTOCOL_VERSION,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 831,
                lease_term: LeaseTerm(2),
                lease_duration_ms: 600,
                fence_margin_ms: 200,
                tunnel_key: [0x88; 32],
                telemetry_interval_ms: 5_000,
            }),
            hdr2.correlation_id,
        );
        loop {
            let (rhdr, m) = read_frame_raw(&mut conn2).unwrap();
            if matches!(m, WorkerMessage::LeaseRenewRequest(_)) {
                write_msg_ver(
                    &mut conn2,
                    PROTOCOL_VERSION,
                    &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                        worker_id: 831,
                        lease_term: LeaseTerm(3),
                        lease_duration_ms: 30_000,
                        fence_margin_ms: 5_000,
                        accepted: true,
                    }),
                    rhdr.correlation_id,
                );
                break;
            }
        }
        assert!(
            wait_for_file(&blob_dir.join("renewed-1-1.txt"), Duration::from_secs(2)),
            "re-attached warden must receive RenewLease"
        );

        write_msg_ver(
            &mut conn2,
            PROTOCOL_VERSION,
            &WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                job_id: JobId::new(1, 1),
                epoch: PlacementEpoch(1),
                grace_ms: 1_000,
            }),
            741,
        );
        loop {
            let (_, m) = read_frame_raw(&mut conn2).unwrap();
            if let WorkerMessage::ExitReport(rep) = m
                && rep.record.job_id == JobId::new(1, 1)
            {
                break;
            }
        }
        drop(conn2);
        worker2.kill_and_reap();
    }
}

fn make_in_process_worker_config(
    cp_addr: SocketAddr,
    blob_dir: &Path,
    journal_dir: &Path,
    warden_bin: &Path,
) -> WorkerConfig {
    WorkerConfig {
        control_plane: cp_addr.to_string(),
        listen: "127.0.0.1:0".into(),
        blob_dir: blob_dir.to_path_buf(),
        journal_dir: journal_dir.to_path_buf(),
        warden_bin: Some(warden_bin.to_path_buf()),
        identity: Some("inproc-worker".into()),
        reclaimable: false,
        reclaim_notice_ms: 0,
        addr_file: None,
        region_id: 0,
        az_id: 0,
        vpc_id: 0,
        imds_endpoint: None,
        imds_poll_interval_ms: rvisor_worker::DEFAULT_IMDS_POLL_INTERVAL_MS,
        warden_pool_size: 0,
        exposure_reserve_ms: None,
        initial_drain_rate_bps: None,
        pass_interval_ms: 0,
        inherit_warden_stdout: false,
        peer_key_file: None,
        cgroup_root: None,
        pager_admin_sock: None,
        data_socket: None,
        data_worker_socket: None,
        data_namespace_prefix: None,
        gpu_scrub_command: None,
        gpu_scrub_timeout_ms: 60_000,
        gpu_broker_cgroup_parent: None,
        gpu_broker_uid: None,
        gpu_broker_gid: None,
        nvidia_driver_layer: None,
        net: None,
        vivid: None,
        tls: None,
        upgrade_handover_sock: None,
        spec_validator: None,
        snapshot_committed_hook: None,
        job_lifecycle_hooks: Vec::new(),
        gpu_broker_manager: None,
        gpu_scrub_adapter: None,
    }
}

fn make_rvbs_envelope(image_id: BlobId) -> IndexEnvelope {
    let mut payload = Vec::with_capacity(20);
    payload.extend_from_slice(&IMAGE_BUILD_SPEC_MAGIC);
    payload.extend_from_slice(&1u16.to_le_bytes()); // version
    payload.extend_from_slice(&[0u8; 14]);
    IndexEnvelope::new(IndexKind::Spec, vec![image_id], payload)
}

#[test]
fn spec_validator_refuses_image_build_spec_before_warden_spawn_and_admits_sandbox() {
    let tmp = TempDir::new("rvisor-m5-spec-guard");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

    let image_id = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0x44; 32],
    );
    let rvbs_env = make_rvbs_envelope(image_id);
    let cold_spec = ColdBootSpec {
        image: image_id,
        argv: vec!["/bin/sh".into()],
        env: vec![],
        tty: false,
        options: Default::default(),
    };

    // Part A: Explicit BlobSpecValidator backed by MemoryStore holding an RVBS spec
    //         and a valid ColdBootSpec.
    let mem_store = Arc::new(MemoryStore::new());
    let (rvbs_id, _) = mem_store.put_index(&rvbs_env).expect("put RVBS spec");
    let (cold_id, _) = mem_store
        .put_cold_boot_spec(&cold_spec)
        .expect("put ColdBootSpec");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let cfg = make_in_process_worker_config(cp_addr, &blob_dir, &journal_dir, &warden_bin)
        .with_spec_validator(Arc::new(BlobSpecValidator::new(
            Arc::clone(&mem_store) as Arc<dyn BlobStore>
        )));
    let worker_thread = thread::spawn(move || rvisor_worker::worker::run(cfg));

    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr, msg) = read_frame_raw(&mut conn).unwrap();
    let probe = match msg {
        WorkerMessage::JoinRequest(req) => req.probe,
        other => panic!("expected JoinRequest, got {other:?}"),
    };
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 901,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x91; 32],
            telemetry_interval_ms: 60,
        }),
        hdr.correlation_id,
    );

    // Push a single SpawnBatch with an ImageBuildSpec item (high seq 99) + valid sandbox item (seq 1).
    let mut rvbs_item = make_item(0xA1, 1, 99, 500, 256);
    rvbs_item.source = SpawnSource::ColdBoot { spec: rvbs_id };
    let mut valid_item = make_item(0xA2, 1, 1, 200, 64);
    valid_item.source = SpawnSource::ColdBoot { spec: cold_id };

    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![rvbs_item, valid_item],
        }),
        800,
    );

    let mut rvbs_refused = false;
    let mut sandbox_admitted = false;
    let mut sandbox_ready = false;
    let mut telemetry_checked = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline
        && !(rvbs_refused && sandbox_admitted && sandbox_ready && telemetry_checked)
    {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        match m {
            WorkerMessage::SpawnAdmitReply(r) if r.job_id == JobId::new(1, 99) => {
                assert_eq!(
                    r.decision,
                    AdmitDecision::Refused(RefusalReason::InvalidSpec),
                    "RVBS spec item must be refused with InvalidSpec"
                );
                rvbs_refused = true;
            }
            WorkerMessage::SpawnAdmitReply(r) if r.job_id == JobId::new(1, 1) => {
                assert_eq!(r.decision, AdmitDecision::Admitted);
                sandbox_admitted = true;
            }
            WorkerMessage::SpawnReadyEvent(ev) if ev.job_id == JobId::new(1, 1) => {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                sandbox_ready = true;
            }
            WorkerMessage::SpawnReadyEvent(ev) if ev.job_id == JobId::new(1, 99) => {
                panic!("refused RVBS item must NEVER emit SpawnReadyEvent: {ev:?}");
            }
            WorkerMessage::TelemetryBatch(tb) if sandbox_ready && tb.active_jobs == 1 => {
                assert_eq!(tb.free_cpu_millis, probe.total_cpu_millis - 200);
                assert_eq!(tb.free_memory_mib, probe.total_memory_mib - 64);
                assert_eq!(
                    tb.watermarks,
                    vec![ShardWatermark {
                        shard_id: 1,
                        last_applied_sequence: 1,
                    }],
                    "refused RVBS item (seq 99) must NOT advance shard watermark"
                );
                telemetry_checked = true;
            }
            _ => {}
        }
    }
    assert!(rvbs_refused, "expected InvalidSpec refusal for RVBS item");
    assert!(sandbox_admitted, "expected valid sandbox to be admitted");
    assert!(sandbox_ready, "expected valid sandbox to become ready");
    assert!(
        telemetry_checked,
        "expected telemetry confirming zero capacity leak and clean watermark"
    );

    // Zero warden process was ever spawned for the refused RVBS item.
    assert!(
        !blob_dir.join("job-1-99.pid").exists(),
        "RVBS item must NOT spawn a warden process"
    );
    assert!(
        blob_dir.join("job-1-1.pid").is_file(),
        "valid sandbox item must spawn its warden process"
    );

    // Cleanly terminate the valid sandbox and shut down the in-process worker.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: JobId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        801,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::ExitReport(rep) = m
            && rep.record.job_id == JobId::new(1, 1)
        {
            write_msg_ver(
                &mut conn,
                PROTOCOL_VERSION,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                802,
            );
            break;
        }
    }
    drop(conn);
    worker_thread
        .join()
        .expect("worker thread panicked")
        .expect("in-process worker should exit cleanly on control-plane EOF");

    // Part B: Default `--blob-dir` fail-closed guard (spec_validator == None) also
    //         refuses an RVBS spec stored on disk in `blob_dir`.
    let blob_dir_default = tmp.0.join("blobs-default");
    let journal_dir_default = tmp.0.join("journal-default");
    fs::create_dir_all(&blob_dir_default).unwrap();
    fs::create_dir_all(&journal_dir_default).unwrap();
    let local_store = LocalDirStore::open(&blob_dir_default).expect("open local store");
    let (disk_rvbs_id, _) = local_store
        .put_index(&rvbs_env)
        .expect("write RVBS spec into blob_dir");

    let cfg_default = make_in_process_worker_config(
        cp_addr,
        &blob_dir_default,
        &journal_dir_default,
        &warden_bin,
    );
    let worker_default = thread::spawn(move || rvisor_worker::worker::run(cfg_default));

    let mut conn_d = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr_d, _) = read_frame_raw(&mut conn_d).unwrap();
    write_msg_ver(
        &mut conn_d,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 902,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x92; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr_d.correlation_id,
    );
    let mut disk_rvbs_item = make_item(0xA3, 2, 7, 100, 64);
    disk_rvbs_item.source = SpawnSource::ColdBoot { spec: disk_rvbs_id };
    write_msg_ver(
        &mut conn_d,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![disk_rvbs_item],
        }),
        810,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn_d).unwrap();
        if let WorkerMessage::SpawnAdmitReply(r) = m {
            assert_eq!(r.job_id, JobId::new(2, 7));
            assert_eq!(
                r.decision,
                AdmitDecision::Refused(RefusalReason::InvalidSpec)
            );
            break;
        }
    }
    assert!(!blob_dir_default.join("job-2-7.pid").exists());
    drop(conn_d);
    worker_default
        .join()
        .expect("default worker thread panicked")
        .expect("default worker exit ok");
}

#[test]
fn snapshot_committed_hook_fires_only_on_committed_snapshots() {
    struct RecordingSnapshotHook {
        events: Mutex<Vec<(SnapshotCommitEvent, Option<String>)>>,
    }

    impl SnapshotCommittedHook for RecordingSnapshotHook {
        fn on_snapshot_committed(&self, event: SnapshotCommitEvent) {
            let thread_name = thread::current().name().map(str::to_owned);
            self.events.lock().unwrap().push((event, thread_name));
        }
    }

    let tmp = TempDir::new("rvisor-m5-snap-hook");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let hook = Arc::new(RecordingSnapshotHook {
        events: Mutex::new(Vec::new()),
    });
    let cfg = make_in_process_worker_config(cp_addr, &blob_dir, &journal_dir, &warden_bin)
        .with_snapshot_committed_hook(Arc::clone(&hook) as Arc<dyn SnapshotCommittedHook>);
    let worker_thread = thread::spawn(move || rvisor_worker::worker::run(cfg));

    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr, _) = read_frame_raw(&mut conn).unwrap();
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 905,
            lease_term: LeaseTerm(2),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x95; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr.correlation_id,
    );

    // 1. Spawn and ready a real sandbox (JobId 1:1).
    let job_id = JobId::new(1, 1);
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            items: vec![make_item(0xB1, 1, 1, 100, 64)],
        }),
        900,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SpawnReadyEvent(ev) = m {
            assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
            break;
        }
    }

    // 2. Non-committed requests (NotFound and StaleTerm) must NEVER trigger the hook.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            job_id: JobId::new(1, 999),
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Pass,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        9001,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SnapshotResponse(r) = m {
            assert_eq!(r.status, SnapshotStatus::NotFound);
            break;
        }
    }

    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(99), // stale/wrong lease term -> StaleTerm
            job_id,
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Pass,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        9002,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SnapshotResponse(r) = m {
            assert_eq!(r.status, SnapshotStatus::StaleTerm);
            break;
        }
    }
    assert!(
        hook.events.lock().unwrap().is_empty(),
        "NotFound and StaleTerm snapshots must NEVER invoke SnapshotCommittedHook"
    );

    // 3. Committed snapshot (FILESYSTEM | MEMORY) must fire the hook ONCE with exact fields
    //    on the off-loop snapshot worker thread.
    let expected_parts = SnapshotParts::FILESYSTEM.union(SnapshotParts::MEMORY);
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            job_id,
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Pass,
            parts: expected_parts,
        }),
        9003,
    );
    let committed_resp = loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SnapshotResponse(r) = m {
            assert_eq!(r.status, SnapshotStatus::Committed);
            assert_eq!(r.captured_parts, expected_parts);
            assert!(!r.manifest.is_zero());
            break r;
        }
    };

    let events = hook.events.lock().unwrap().clone();
    assert_eq!(
        events.len(),
        1,
        "SnapshotCommittedHook must fire ONCE for the committed snapshot"
    );
    let (event, thread_name) = &events[0];
    assert_eq!(event.job_id, job_id);
    assert_eq!(
        event.snapshot_id, 1,
        "first committed snapshot must receive monotonic worker-local snapshot_id=1"
    );
    assert_eq!(event.epoch, PlacementEpoch(1));
    assert_eq!(event.mode, SnapshotMode::Pass);
    assert_eq!(event.manifest_blob_id, committed_resp.manifest);
    assert_eq!(event.captured_parts, expected_parts);
    assert!(
        thread_name
            .as_deref()
            .is_some_and(|n| n.starts_with("snap-")),
        "hook must run on the off-loop snapshot thread, got thread name: {thread_name:?}"
    );

    // A second committed snapshot (Fork, FILESYSTEM-only) must receive strictly monotonic
    // snapshot_id=2 independent of caller correlation_id (even reusing correlation_id=9003).
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            job_id,
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts::FILESYSTEM,
        }),
        9003,
    );
    let fork_resp = loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SnapshotResponse(r) = m {
            assert_eq!(r.status, SnapshotStatus::Committed);
            assert_eq!(r.captured_parts, SnapshotParts::FILESYSTEM);
            assert!(!r.manifest.is_zero());
            break r;
        }
    };
    {
        let events = hook.events.lock().unwrap();
        assert_eq!(events.len(), 2);
        let (ev2, _) = &events[1];
        assert_eq!(ev2.job_id, job_id);
        assert_eq!(ev2.snapshot_id, 2);
        assert_eq!(ev2.epoch, PlacementEpoch(1));
        assert_eq!(ev2.mode, SnapshotMode::Fork);
        assert_eq!(ev2.manifest_blob_id, fork_resp.manifest);
        assert_eq!(ev2.captured_parts, SnapshotParts::FILESYSTEM);
    }

    // Verify the committed manifest blob exists and decodes cleanly in blob_dir.
    let store = LocalDirStore::open(&blob_dir).unwrap();
    let decoded = IndexEnvelope::decode(&store.get(&event.manifest_blob_id).unwrap()).unwrap();
    assert_eq!(decoded.kind, IndexKind::Manifest);

    // Cleanly terminate sandbox and shut down worker.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            job_id,
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        9004,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::ExitReport(rep) = m
            && rep.record.job_id == job_id
        {
            write_msg_ver(
                &mut conn,
                PROTOCOL_VERSION,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                9005,
            );
            break;
        }
    }

    // 4. SnapshotRequest after sandbox exit returns AlreadyExited and must NOT invoke the hook.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            job_id,
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Pass,
            parts: expected_parts,
        }),
        9006,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SnapshotResponse(r) = m {
            assert_eq!(r.status, SnapshotStatus::AlreadyExited);
            break;
        }
    }
    assert_eq!(
        hook.events.lock().unwrap().len(),
        2,
        "AlreadyExited snapshot must NEVER invoke SnapshotCommittedHook"
    );

    drop(conn);
    worker_thread
        .join()
        .expect("worker thread panicked")
        .expect("in-process worker should exit cleanly on EOF");
}

#[test]
fn self_fence_on_unanswered_renewal_rejoins_replays_exits_and_takes_new_spawn() {
    let tmp = TempDir::new("rvisor-2228-unanswered-rejoin");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "ignore_terminate");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();
    let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);

    // Session 1: short lease (700ms, margin 200ms -> fences at ~500ms if renewals go unanswered).
    let mut conn1 = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr1, msg1) = read_frame_raw(&mut conn1).unwrap();
    let WorkerMessage::JoinRequest(join1) = msg1 else {
        panic!("expected JoinRequest on session 1, got {msg1:?}");
    };
    write_msg_ver(
        &mut conn1,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 901,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 700,
            fence_margin_ms: 200,
            tunnel_key: [0xA1; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr1.correlation_id,
    );

    // Spawn Job 1 and wait until Ready.
    let job1 = JobId::new(1, 1);
    write_msg_ver(
        &mut conn1,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_item(0xA1, 1, 1, 100, 32)],
        }),
        101,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn1).unwrap();
        if let WorkerMessage::SpawnReadyEvent(ev) = m {
            assert_eq!(ev.job_id, job1);
            assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
            break;
        }
    }
    let warden1_pid: u32 = fs::read_to_string(blob_dir.join("job-1-1.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    // Do NOT answer LeaseRenewRequest and do NOT ack any ExitReport on session 1:
    // the worker must fence, kill Job 1, close session 1, and open session 2 to rejoin.
    assert!(
        wait_for_pid_exit(warden1_pid, Duration::from_secs(3)),
        "worker must self-fence and kill Job 1 warden pid {warden1_pid}"
    );

    // Wait for the worker to open session 2 with the exact same identity and listen_addr.
    let mut conn2 = accept_with_timeout(&cp, Duration::from_secs(5));
    drop(conn1);
    let (hdr2, msg2) = read_frame_raw(&mut conn2).unwrap();
    let WorkerMessage::JoinRequest(join2) = msg2 else {
        panic!("expected JoinRequest on session 2, got {msg2:?}");
    };
    assert_eq!(join2.identity, join1.identity);
    assert_eq!(join2.listen_addr, join1.listen_addr);

    write_msg_ver(
        &mut conn2,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 901,
            lease_term: LeaseTerm(2),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0xA2; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr2.correlation_id,
    );

    // Unacknowledged exit of Job 1 must be replayed on session 2 with the new lease term.
    let mut job1_exits = 0usize;
    loop {
        let (_, m) = read_frame_raw(&mut conn2).unwrap();
        if let WorkerMessage::ExitReport(rep) = m {
            assert_eq!(rep.record.job_id, job1);
            assert_eq!(rep.lease_term, LeaseTerm(2));
            job1_exits += 1;
            write_msg_ver(
                &mut conn2,
                PROTOCOL_VERSION,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                201,
            );
            break;
        }
    }
    assert_eq!(job1_exits, 1);

    // Rejoined worker must accept and run a fresh Job 2 on LeaseTerm(2), without
    // re-reporting Job 1 after ExitAck.
    let job2 = JobId::new(1, 2);
    write_msg_ver(
        &mut conn2,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(2),
            items: vec![make_item(0xA2, 1, 2, 100, 32)],
        }),
        202,
    );
    let mut job2_admitted = false;
    let mut job2_ready = false;
    while !job2_ready {
        let (_, m) = read_frame_raw(&mut conn2).unwrap();
        match m {
            WorkerMessage::ExitReport(rep) if rep.record.job_id == job1 => {
                panic!("Job 1 exit was re-reported after ExitAck: {rep:?}");
            }
            WorkerMessage::SpawnAdmitReply(r) if r.job_id == job2 => {
                assert_eq!(r.decision, AdmitDecision::Admitted);
                job2_admitted = true;
            }
            WorkerMessage::SpawnReadyEvent(ev) if ev.job_id == job2 => {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                job2_ready = true;
            }
            _ => {}
        }
    }
    assert!(job2_admitted && job2_ready);

    drop(conn2);
    worker.kill_and_reap();
}

#[test]
fn self_fence_on_refused_renewal_rejoins_without_duplicate_exit_and_takes_new_spawn() {
    let tmp = TempDir::new("rvisor-2228-refused-rejoin");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();
    let mut worker = spawn_worker_with_args(cp_addr, &blob_dir, &journal_dir, &warden_bin, &[]);

    // Session 1: lease 1200ms, margin 200ms -> renew fires at ~500ms.
    let mut conn1 = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr1, msg1) = read_frame_raw(&mut conn1).unwrap();
    let WorkerMessage::JoinRequest(join1) = msg1 else {
        panic!("expected JoinRequest on session 1, got {msg1:?}");
    };
    write_msg_ver(
        &mut conn1,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 902,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 1_200,
            fence_margin_ms: 200,
            tunnel_key: [0xB1; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr1.correlation_id,
    );

    // Spawn Job 0, terminate it, and ACK its exit BEFORE the fence so we prove an
    // already-acknowledged exit is never reported a second time after rejoin.
    let job0 = JobId::new(1, 10);
    let job1 = JobId::new(1, 11);
    write_msg_ver(
        &mut conn1,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![
                make_item(0xB0, 1, 10, 100, 32),
                make_item(0xB1, 1, 11, 100, 32),
            ],
        }),
        301,
    );
    let mut ready_jobs = 0usize;
    while ready_jobs < 2 {
        let (_, m) = read_frame_raw(&mut conn1).unwrap();
        if let WorkerMessage::SpawnReadyEvent(ev) = m {
            assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
            ready_jobs += 1;
        }
    }
    write_msg_ver(
        &mut conn1,
        PROTOCOL_VERSION,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: job0,
            epoch: PlacementEpoch(1),
            grace_ms: 500,
        }),
        302,
    );
    let mut job0_acked = false;
    let mut refused_renew = false;
    while !refused_renew {
        let (rhdr, m) = read_frame_raw(&mut conn1).unwrap();
        match m {
            WorkerMessage::ExitReport(rep) if rep.record.job_id == job0 && !job0_acked => {
                write_msg_ver(
                    &mut conn1,
                    PROTOCOL_VERSION,
                    &WorkerMessage::ExitAck {
                        job_id: rep.record.job_id,
                        attempt: rep.record.attempt,
                        epoch: rep.record.epoch,
                    },
                    303,
                );
                job0_acked = true;
            }
            WorkerMessage::LeaseRenewRequest(_) if job0_acked => {
                // Refuse the renewal (superseded term): worker must fence, kill Job 1,
                // and rejoin on a fresh connection.
                write_msg_ver(
                    &mut conn1,
                    PROTOCOL_VERSION,
                    &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                        worker_id: 902,
                        lease_term: LeaseTerm(1),
                        lease_duration_ms: 0,
                        fence_margin_ms: 0,
                        accepted: false,
                    }),
                    rhdr.correlation_id,
                );
                refused_renew = true;
            }
            _ => {}
        }
    }
    assert!(job0_acked && refused_renew);

    // Wait for Job 1 warden to exit and worker to open session 2 (do not ACK Job 1 on
    // the superseded session 1 so we observe its exact replay on session 2).
    let warden1_pid: u32 = fs::read_to_string(blob_dir.join("job-1-11.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        wait_for_pid_exit(warden1_pid, Duration::from_secs(3)),
        "refused renewal must fence and kill Job 1 warden pid {warden1_pid}"
    );

    let mut conn2 = accept_with_timeout(&cp, Duration::from_secs(5));
    drop(conn1);
    let (hdr2, msg2) = read_frame_raw(&mut conn2).unwrap();
    let WorkerMessage::JoinRequest(join2) = msg2 else {
        panic!("expected JoinRequest on session 2, got {msg2:?}");
    };
    assert_eq!(join2.identity, join1.identity);
    assert_eq!(join2.listen_addr, join1.listen_addr);

    write_msg_ver(
        &mut conn2,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 902,
            lease_term: LeaseTerm(2),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0xB2; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr2.correlation_id,
    );

    // Job 1 must be reported and ACKed on session 2; Job 0 (ACKed before fence) must NEVER reappear.
    let mut job1_acked = false;
    while !job1_acked {
        let (_, m) = read_frame_raw(&mut conn2).unwrap();
        match m {
            WorkerMessage::ExitReport(rep) if rep.record.job_id == job0 => {
                panic!("already-acknowledged Job 0 was reported twice after rejoin: {rep:?}");
            }
            WorkerMessage::ExitReport(rep) if rep.record.job_id == job1 => {
                assert_eq!(rep.lease_term, LeaseTerm(2));
                write_msg_ver(
                    &mut conn2,
                    PROTOCOL_VERSION,
                    &WorkerMessage::ExitAck {
                        job_id: rep.record.job_id,
                        attempt: rep.record.attempt,
                        epoch: rep.record.epoch,
                    },
                    401,
                );
                job1_acked = true;
            }
            _ => {}
        }
    }

    // Rejoined worker accepts a fresh Job 2 on LeaseTerm(2).
    let job2 = JobId::new(1, 12);
    write_msg_ver(
        &mut conn2,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(2),
            items: vec![make_item(0xB2, 1, 12, 100, 32)],
        }),
        402,
    );
    let mut job2_ready = false;
    while !job2_ready {
        let (_, m) = read_frame_raw(&mut conn2).unwrap();
        match m {
            WorkerMessage::ExitReport(rep)
                if rep.record.job_id == job0 || rep.record.job_id == job1 =>
            {
                panic!("duplicate ExitReport after ACK: {rep:?}");
            }
            WorkerMessage::SpawnReadyEvent(ev) if ev.job_id == job2 => {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                job2_ready = true;
            }
            _ => {}
        }
    }

    drop(conn2);
    worker.kill_and_reap();
}
