use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ENVELOPE_VERSION, IndexEnvelope, IndexKind, LocalDirStore};
use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, FrameHeader,
    HashAlgorithm, JobId, JobLimits, JobRuntime, PROTOCOL_VERSION, PlacementEpoch, RECORD_VERSION,
    RefusalReason, RuntimeControlMessage, RuntimeStatus, SpawnBatch, SpawnItem, SpawnMode,
    SpawnSource, WorkerMessage,
};
use rvisor_warden_control::{ControlCommand, RuntimeSnapshotCommitted, WardenControlServer};
use rvisor_worker::WorkerConfig;

pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    pub(crate) fn new(prefix: &str) -> Self {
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

pub(crate) struct ChildGuard(pub(crate) Option<Child>);

impl ChildGuard {
    pub(crate) fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn child");
        Self(Some(child))
    }

    pub(crate) fn kill_and_reap(&mut self) {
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
pub(crate) fn write_m5_warden_launcher(dir: &Path, mode: &str) -> PathBuf {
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

pub(crate) fn run_m5_warden_helper_mode() {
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
                    Ok(RuntimeSnapshotCommitted {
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
    let mut active_start: Option<rvisor_protocol::RuntimeStartColdBoot> = None;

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
                    let (_, msg) = RuntimeControlMessage::decode_frame(&full).expect("decode msg");

                    // Record if a v2-only frame or v2 header version is ever sent after re-attach!
                    if active_start.is_some()
                        && (hdr.version >= 2
                            || matches!(msg, RuntimeControlMessage::RenewLease { .. }))
                    {
                        let _ = fs::write(
                            blob_dir.join("v1-unexpected-v2.txt"),
                            format!("version={} msg={msg:?}\n", hdr.version),
                        );
                    }

                    match msg {
                        RuntimeControlMessage::StartColdBoot(s) => {
                            let job_pid_file = blob_dir
                                .join(format!("job-{}-{}.pid", s.job_id.shard, s.job_id.sequence));
                            let _ = fs::write(&job_pid_file, format!("{}\n", std::process::id()));
                            active_start = Some(s);
                            let frame = RuntimeControlMessage::Ready
                                .encode_frame_with_version(PROTOCOL_VERSION, hdr.correlation_id)
                                .unwrap();
                            let _ = stream.write_all(&frame);
                        }
                        RuntimeControlMessage::QueryStatus => {
                            let frame = RuntimeControlMessage::Status(RuntimeStatus::Running)
                                .encode_frame_with_version(PROTOCOL_VERSION, hdr.correlation_id)
                                .unwrap();
                            let _ = stream.write_all(&frame);
                        }
                        RuntimeControlMessage::Hello { .. } => {
                            // Simulate a legacy v1-only warden that does not upgrade to v2
                            // (ignores Hello without sending HelloAck(2)).
                        }
                        RuntimeControlMessage::Terminate(_) => {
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
                                let frame = RuntimeControlMessage::Exited(rec)
                                    .encode_frame_with_version(PROTOCOL_VERSION, hdr.correlation_id)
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

pub(crate) fn accept_with_timeout(listener: &TcpListener, timeout: Duration) -> TcpStream {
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

pub(crate) fn read_frame_raw(
    stream: &mut TcpStream,
) -> std::io::Result<(FrameHeader, WorkerMessage)> {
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

pub(crate) fn write_msg_ver(stream: &mut TcpStream, version: u16, msg: &WorkerMessage, corr: u64) {
    let bytes = msg.encode_frame_with_version(version, corr).unwrap();
    stream.write_all(&bytes).unwrap();
}

/// On a fenced session the worker either refuses a new `SpawnBatch` with
/// `StaleLeaseTerm` or closes the old connection to rejoin (#2228); it must
/// never admit a spawn on the fenced session.
pub(crate) fn assert_fenced_spawn_refused_or_closed(
    conn: &mut TcpStream,
    batch: SpawnBatch,
    corr: u64,
) {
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

pub(crate) fn spawn_worker_with_args(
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

pub(crate) fn make_item(
    req_byte: u8,
    shard: u16,
    seq: u64,
    cpu_millis: u32,
    memory_mib: u32,
) -> SpawnItem {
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
        runtime: JobRuntime::Warden,
        limits: JobLimits {
            cpu_millis,
            memory_mib,
        },
        deadline_unix_ms: 4_000_000_000_000,
        tenant_id: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    }
}

pub(crate) fn read_frame_before(
    stream: &mut TcpStream,
    deadline: Instant,
) -> (FrameHeader, WorkerMessage) {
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

pub(crate) fn wait_for_file(path: &Path, timeout: Duration) -> bool {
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
pub(crate) fn wait_for_pid_exit(pid: u32, timeout: Duration) -> bool {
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
pub(crate) fn wait_for_pid_exit(pid: u32, timeout: Duration) -> bool {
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

pub(crate) fn make_in_process_worker_config(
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
        pager_sock: None,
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
        drain_sock: None,
        drain_control: None,
        spec_validator: None,
        snapshot_committed_hook: None,
        job_lifecycle_hooks: Vec::new(),
        gpu_broker_manager: None,
        gpu_scrub_adapter: None,
        egress_proxy_admin_socket: None,
        egress_proxy_gateway_addr: None,
        secrets_seal_key_file: None,
        bucket_credential_resolver: None,
    }
}
