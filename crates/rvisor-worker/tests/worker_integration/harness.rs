use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    Attempt, BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, FrameHeader, HashAlgorithm,
    HostProbe, JobId, JobLimits, JobRuntime, JoinResponse, LeaseTerm, PROTOCOL_VERSION,
    PlacementEpoch, RECORD_VERSION, RuntimeControlMessage, RuntimeStatus, SpawnItem, SpawnMode,
    SpawnSource, WorkerMessage,
};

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

    pub(crate) fn wait_with_output(mut self) -> std::process::Output {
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
pub(crate) fn write_fake_warden_launcher(dir: &Path, mode: &str) -> PathBuf {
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
                thread::sleep(Duration::from_millis(1));
            }
            Err(e) => panic!("worker did not connect within {timeout:?}: {e}"),
        }
    }
}

pub(crate) fn read_worker_frame(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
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

pub(crate) fn write_worker_msg(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    stream
        .write_all(&msg.encode_frame(corr).unwrap())
        .expect("write WorkerMessage");
}

pub(crate) fn accept_and_join_with_lease(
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
            assert_eq!(req.min_protocol_version, PROTOCOL_VERSION);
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

pub(crate) fn accept_and_join(
    cp: &TcpListener,
    worker_id: u64,
    lease_term: u64,
) -> (TcpStream, HostProbe) {
    accept_and_join_with_lease(cp, worker_id, lease_term, 30_000, 5_000)
}

pub(crate) fn make_spawn_item_with_epoch(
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

pub(crate) fn make_spawn_item(
    request_id: [u8; 16],
    seq: u64,
    attempt: u32,
    cpu_millis: u32,
    memory_mib: u32,
) -> SpawnItem {
    make_spawn_item_with_epoch(request_id, seq, attempt, 1, cpu_millis, memory_mib)
}

pub(crate) fn spawn_worker(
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

pub(crate) fn worker_command(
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

pub(crate) fn wait_for_file(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.is_file() {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("file {} did not appear within {timeout:?}", path.display());
}

pub(crate) fn finish_worker(mut worker: ChildGuard, conn: TcpStream) -> String {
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

pub(crate) fn launch_count(blob_dir: &Path, seq: u64) -> usize {
    match fs::read_to_string(blob_dir.join(format!("launches-{seq}.log"))) {
        Ok(content) => content.lines().count(),
        Err(_) => 0,
    }
}

// ============================================================================
// Fake Warden Helper Process (invoked via shell launcher `exec`)
// ============================================================================

pub(crate) fn fake_warden_helper_mode() {
    let Ok(sock_path) = std::env::var("RVISOR_FAKE_WARDEN_CONTROL_SOCKET") else {
        // Normal `cargo test` run: nothing to do.
        return;
    };
    let blob_dir = PathBuf::from(std::env::var("RVISOR_FAKE_WARDEN_BLOB_DIR").unwrap());
    let exit_journal = PathBuf::from(std::env::var("RVISOR_FAKE_WARDEN_EXIT_JOURNAL").unwrap());
    let mode = std::env::var("RVISOR_FAKE_WARDEN_MODE").unwrap_or_default();

    run_fake_warden(Path::new(&sock_path), &blob_dir, &exit_journal, &mode);
}

pub(crate) fn read_warden_frame(stream: &mut UnixStream) -> Option<RuntimeControlMessage> {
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
    RuntimeControlMessage::decode_frame(&full)
        .ok()
        .map(|(_, m)| m)
}

pub(crate) fn write_warden_msg(stream: &mut UnixStream, msg: &RuntimeControlMessage, corr: u64) {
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
        Some(RuntimeControlMessage::StartColdBoot(s)) => s,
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
            &RuntimeControlMessage::Error {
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

    write_warden_msg(&mut conn, &RuntimeControlMessage::Ready, 1);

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
                    let (_, msg) = RuntimeControlMessage::decode_frame(&full).unwrap();
                    match msg {
                        RuntimeControlMessage::QueryStatus => {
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
                                    &RuntimeControlMessage::Status(RuntimeStatus::Exited),
                                    hdr.correlation_id,
                                );
                                write_warden_msg(
                                    &mut s,
                                    &RuntimeControlMessage::Exited(rec),
                                    hdr.correlation_id,
                                );
                                return;
                            }
                            if mode == "status_idle_on_reattach" {
                                write_warden_msg(
                                    &mut s,
                                    &RuntimeControlMessage::Status(RuntimeStatus::Idle),
                                    hdr.correlation_id,
                                );
                                continue;
                            }
                            write_warden_msg(
                                &mut s,
                                &RuntimeControlMessage::Status(RuntimeStatus::Running),
                                hdr.correlation_id,
                            );
                        }
                        RuntimeControlMessage::Terminate(term) => {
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
                                &RuntimeControlMessage::Exited(rec),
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
