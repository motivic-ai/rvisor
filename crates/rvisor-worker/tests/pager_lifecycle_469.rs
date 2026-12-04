#![forbid(unsafe_code)]

//! Integration tests for `PagerLifecycleHook` and `rvisor-worker --pager-admin-sock`
//! against a real `rvisor_worker_pager::PagerDaemon` (issue #469).

use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::{BlobStore, MemoryStore, hash_data, hex_encode};
use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, FrameHeader,
    HashAlgorithm, JobId, JobLimits, JobRuntime, JoinResponse, LeaderTerm, LeaseTerm,
    PROTOCOL_VERSION, PlacementEpoch, RECORD_VERSION, ReadyOutcome, SpawnBatch, SpawnItem,
    SpawnMode, SpawnSource, TerminateRequest, WardenControlMessage, WorkerMessage,
};
use rvisor_worker::{JobLifecycleHook, JobSpawnContext, PagerLifecycleHook};
use rvisor_worker_pager::{PagerClient, PagerConfig, PagerDaemon, PagerError};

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
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn wait_exit_with_timeout(&mut self, timeout: Duration) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn current_uid() -> u32 {
    #[cfg(target_os = "linux")]
    {
        rustix::process::geteuid().as_raw()
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn send_worker_msg(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    let frame = msg
        .encode_frame_with_version(PROTOCOL_VERSION, corr)
        .expect("encode worker msg");
    stream.write_all(&frame).expect("write worker frame");
    stream.flush().expect("flush");
}

fn recv_worker_msg(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read hdr");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode hdr");
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).expect("read payload");
    let msg = WorkerMessage::decode_payload(hdr.version, hdr.msg_type, &payload)
        .expect("decode worker msg");
    (hdr, msg)
}

fn send_warden_msg(stream: &mut UnixStream, msg: &WardenControlMessage, corr: u64) {
    let frame = msg.encode_frame(corr).expect("encode warden msg");
    stream.write_all(&frame).expect("write warden frame");
    stream.flush().expect("flush warden");
}

fn recv_warden_msg(stream: &mut UnixStream) -> io::Result<(FrameHeader, WardenControlMessage)> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf)?;
    let hdr = FrameHeader::decode(&hdr_buf).map_err(|e| io::Error::other(format!("{e:?}")))?;
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload)?;
    let msg = WardenControlMessage::decode_payload(hdr.version, hdr.msg_type, &payload)
        .map_err(|e| io::Error::other(format!("{e:?}")))?;
    Ok((hdr, msg))
}

fn parse_blob_id_hex(s: &str) -> Option<BlobId> {
    if s.len() != BlobId::WIRE_LEN * 2 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; BlobId::WIRE_LEN];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(BlobId::from_bytes(out))
}

/// Stand-in warden helper invoked via `exec` from a launcher script so
/// `rvisor-worker` owns the helper PID directly and `SO_PEERCRED` matches.
#[test]
fn pager_fake_warden_helper() {
    let Ok(sock_path) = std::env::var("RVISOR_PAGER469_WARDEN_SOCKET") else {
        return;
    };
    let ring_sock = std::env::var("RVISOR_PAGER469_RING_SOCK").ok();
    let blob_hex = std::env::var("RVISOR_PAGER469_BLOB_HEX").ok();
    let start_marker = std::env::var("RVISOR_PAGER469_START_MARKER").ok();

    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind fake warden socket");
    let (mut stream, _) = listener.accept().expect("accept worker connection");

    let (_, first) = match recv_warden_msg(&mut stream) {
        Ok(m) => m,
        Err(_) => return,
    };

    let (job_id, worker_id, attempt, epoch) = match first {
        WardenControlMessage::StartColdBoot(s) => (s.job_id, s.worker_id, s.attempt, s.epoch),
        WardenControlMessage::StartFromManifest(s) => (s.job_id, s.worker_id, s.attempt, s.epoch),
        _ => return,
    };

    if let Some(ref marker) = start_marker {
        let _ = fs::write(marker, format!("pid={}\n", std::process::id()));
    }

    // Prove our own (uid, pid) was already registered with the pager BEFORE StartColdBoot
    // by connecting over the pager ring socket (enforcing SO_PEERCRED) and resolving a blob.
    let mut _pager_client = None;
    if let Some(ref ring_path) = ring_sock {
        match PagerClient::connect_unix(job_id, ring_path) {
            Ok(mut client) => {
                if let Some(ref hex) = blob_hex {
                    let blob_id = parse_blob_id_hex(hex).expect("valid blob hex");
                    if let Err(err) = client.resolve_blob(blob_id, 0, 4096) {
                        send_warden_msg(
                            &mut stream,
                            &WardenControlMessage::Error {
                                code: 51,
                                message: format!("pager resolve_blob failed: {err}"),
                            },
                            1,
                        );
                        return;
                    }
                }
                _pager_client = Some(client);
            }
            Err(err) => {
                send_warden_msg(
                    &mut stream,
                    &WardenControlMessage::Error {
                        code: 50,
                        message: format!("pager connect_unix failed: {err}"),
                    },
                    1,
                );
                return;
            }
        }
    }

    send_warden_msg(&mut stream, &WardenControlMessage::Ready, 1);

    // Wait for TerminateRequest from worker, then report clean exit.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    while let Ok((_, msg)) = recv_warden_msg(&mut stream) {
        if matches!(msg, WardenControlMessage::Terminate(_)) {
            send_warden_msg(
                &mut stream,
                &WardenControlMessage::Exited(ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    reason: ExitReason::Killed,
                    worker_id,
                    epoch,
                    attempt,
                    exit_code: -15,
                    exited_at_unix_ms: now_unix_ms(),
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                }),
                2,
            );
            return;
        }
    }
}

fn write_warden_launcher(
    dir: &Path,
    ring_sock: Option<&Path>,
    blob_hex: Option<&str>,
    start_marker: &Path,
) -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    let script_path = dir.join("pager469-warden.sh");
    let ring_export = match ring_sock {
        Some(p) => format!("export RVISOR_PAGER469_RING_SOCK=\"{}\"\n", p.display()),
        None => String::new(),
    };
    let blob_export = match blob_hex {
        Some(h) => format!("export RVISOR_PAGER469_BLOB_HEX=\"{h}\"\n"),
        None => String::new(),
    };
    let script = format!(
        "#!/bin/sh\n\
         SOCK=\"\"\n\
         while [ $# -gt 0 ]; do\n\
           case \"$1\" in\n\
             --control-socket) SOCK=\"$2\"; shift 2 ;;\n\
             --blob-dir|--exit-journal) shift 2 ;;\n\
             *) shift ;;\n\
           esac\n\
         done\n\
         export RVISOR_PAGER469_WARDEN_SOCKET=\"$SOCK\"\n\
         export RVISOR_PAGER469_START_MARKER=\"{}\"\n\
         {ring_export}\
         {blob_export}\
         exec \"{}\" --exact pager_fake_warden_helper --nocapture\n",
        start_marker.display(),
        exe.display()
    );
    fs::write(&script_path, script).expect("write launcher");
    let mut perms = fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).expect("chmod launcher");
    script_path
}

fn accept_and_join(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stream = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("accept worker failed: {e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let (hdr, msg) = recv_worker_msg(&mut stream);
    assert!(matches!(msg, WorkerMessage::JoinRequest(_)));
    send_worker_msg(
        &mut stream,
        &WorkerMessage::JoinResponse(JoinResponse {
            worker_id: 9,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            telemetry_interval_ms: 60_000,
            tunnel_key: [0u8; 32],
            negotiated_protocol_version: PROTOCOL_VERSION,
        }),
        hdr.correlation_id,
    );
    stream
}

fn make_spawn_item(job_id: JobId, tenant_id: u64, epoch: u64) -> SpawnItem {
    let mut request_id = [0u8; 16];
    request_id[..8].copy_from_slice(&job_id.sequence.to_le_bytes());
    request_id[8..].copy_from_slice(&epoch.to_le_bytes());
    SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id,
        job_id,
        attempt: Attempt(1),
        epoch: PlacementEpoch(epoch),
        source: SpawnSource::ColdBoot {
            spec: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0xAB; 32],
            ),
        },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Rvisor,
        limits: JobLimits {
            cpu_millis: 1000,
            memory_mib: 128,
        },
        deadline_unix_ms: now_unix_ms() + 60_000,
        tenant_id,
        environment_id: 0,
        mesh_ids: [0; 4],
    }
}

fn wait_for_admit_and_ready(stream: &mut TcpStream, job_id: JobId) -> ReadyOutcome {
    let mut saw_admit = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let (_, msg) = recv_worker_msg(stream);
        match msg {
            WorkerMessage::SpawnAdmitReply(reply) if reply.job_id == job_id => {
                assert_eq!(reply.decision, AdmitDecision::Admitted);
                saw_admit = true;
            }
            WorkerMessage::SpawnReadyEvent(ev) if ev.job_id == job_id => {
                assert!(saw_admit, "expected SpawnAdmitReply before SpawnReadyEvent");
                return ev.outcome;
            }
            _ => {}
        }
    }
    panic!("timed out waiting for SpawnReadyEvent for {job_id:?}");
}

fn wait_for_exit_report_and_ack(stream: &mut TcpStream, job_id: JobId) -> ExitRecord {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let (hdr, msg) = recv_worker_msg(stream);
        if let WorkerMessage::ExitReport(rep) = msg
            && rep.record.job_id == job_id
        {
            send_worker_msg(
                stream,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                hdr.correlation_id,
            );
            return rep.record;
        }
    }
    panic!("timed out waiting for ExitReport for {job_id:?}");
}

#[test]
fn direct_pager_hook_so_peercred_stale_teardown_and_restart_recovery() {
    let tmp = TempDir::new("rvisor-pager-hook-direct");
    let cache_dir = tmp.0.join("cache");
    let admin_sock = tmp.0.join("pager-admin.sock");
    let ring_sock = tmp.0.join("pager-ring.sock");

    let store = Arc::new(MemoryStore::new());
    let payload = vec![0x5Au8; 4096];
    let blob_id = hash_data(&payload);
    store.put(&blob_id, &payload).expect("put test blob");

    let daemon = PagerDaemon::new(PagerConfig::new(&cache_dir), Arc::clone(&store) as _)
        .expect("start PagerDaemon");
    daemon
        .bind_admin_unix(&admin_sock)
        .expect("bind admin socket");
    daemon.bind_unix(&ring_sock).expect("bind ring socket");

    // Admin socket must be worker-only 0o600.
    let mode = fs::metadata(&admin_sock).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "pager admin socket must have mode 0o600");

    let hook = PagerLifecycleHook::new(&admin_sock);
    let my_pid = std::process::id();
    let my_uid = current_uid();

    // 1. Bare runtime is skipped without contacting pager.
    let bare_job = JobId::new(1, 900);
    let bare_ctx = JobSpawnContext {
        job_id: bare_job,
        tenant_id: 10,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        pid: my_pid,
        uid: my_uid,
        cpu_millis: 500,
        memory_mib: 64,
        runtime: JobRuntime::Bare,
        is_prestarted_pool: false,
    };
    hook.after_spawn(&bare_ctx)
        .expect("Bare runtime must succeed without registering");
    assert_eq!(hook.tracked_count(), 0);
    assert!(matches!(
        PagerClient::connect_unix(bare_job, &ring_sock),
        Err(PagerError::Unauthorized(_))
    ));
    hook.on_exit_committed(bare_job, 1, PlacementEpoch(1));

    // 2. Matching (uid, pid) registration succeeds and allows ring attach + blob resolve.
    let job_ok = JobId::new(1, 100);
    let ctx_ok = JobSpawnContext {
        job_id: job_ok,
        tenant_id: 77,
        attempt: Attempt(2),
        epoch: PlacementEpoch(5),
        pid: my_pid,
        uid: my_uid,
        cpu_millis: 1000,
        memory_mib: 128,
        runtime: JobRuntime::Rvisor,
        is_prestarted_pool: false,
    };
    hook.after_spawn(&ctx_ok)
        .expect("register job_ok with matching uid/pid");
    assert_eq!(hook.tracked_count(), 1);

    {
        let mut client =
            PagerClient::connect_unix(job_ok, &ring_sock).expect("matching SO_PEERCRED must pass");
        let resolved = client
            .resolve_blob(blob_id, 0, 4096)
            .expect("resolve blob for registered job");
        assert_eq!(resolved.total_len, 4096);
    }

    // 3. Mismatched PID registration must be rejected by PagerDaemon via SO_PEERCRED.
    let job_wrong_pid = JobId::new(1, 101);
    let wrong_pid = if my_pid == 1 { 2 } else { 1 };
    let ctx_wrong = JobSpawnContext {
        job_id: job_wrong_pid,
        tenant_id: 77,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        pid: wrong_pid,
        uid: my_uid,
        cpu_millis: 1000,
        memory_mib: 128,
        runtime: JobRuntime::Rvisor,
        is_prestarted_pool: true,
    };
    hook.after_spawn(&ctx_wrong)
        .expect("register job_wrong_pid with different pid");
    assert_eq!(hook.tracked_count(), 2);

    let err = PagerClient::connect_unix(job_wrong_pid, &ring_sock)
        .expect_err("SO_PEERCRED pid mismatch must be rejected");
    assert!(
        matches!(err, PagerError::Unauthorized(_)),
        "expected Unauthorized on SO_PEERCRED mismatch, got {err:?}"
    );

    // 4. Stale (attempt, epoch) teardowns must NOT unregister the live placement.
    hook.on_exit_committed(job_ok, 1, PlacementEpoch(5));
    hook.on_exit_committed(job_ok, 2, PlacementEpoch(4));
    assert_eq!(hook.tracked_count(), 2);
    {
        let _client = PagerClient::connect_unix(job_ok, &ring_sock)
            .expect("live placement must survive stale on_exit_committed");
    }

    // 5. Matching (attempt, epoch) unregisters cleanly; subsequent attach fails and
    //    duplicate teardown is a safe no-op.
    hook.on_exit_committed(job_ok, 2, PlacementEpoch(5));
    assert_eq!(hook.tracked_count(), 1);
    let err = PagerClient::connect_unix(job_ok, &ring_sock)
        .expect_err("unregistered job must be rejected");
    assert!(
        matches!(err, PagerError::Unauthorized(_)),
        "expected Unauthorized after unregister, got {err:?}"
    );
    // Duplicate teardown is idempotent.
    hook.on_exit_committed(job_ok, 2, PlacementEpoch(5));
    assert_eq!(hook.tracked_count(), 1);

    // 6. Pager restart: cached admin connection breaks, hook reconnects cleanly on next call.
    daemon.shutdown();
    drop(daemon);

    let daemon2 = PagerDaemon::new(PagerConfig::new(&cache_dir), Arc::clone(&store) as _)
        .expect("restart PagerDaemon");
    daemon2
        .bind_admin_unix(&admin_sock)
        .expect("rebind admin socket");
    daemon2.bind_unix(&ring_sock).expect("rebind ring socket");

    let job_after_restart = JobId::new(1, 102);
    let ctx_restart = JobSpawnContext {
        job_id: job_after_restart,
        tenant_id: 88,
        attempt: Attempt(1),
        epoch: PlacementEpoch(9),
        pid: my_pid,
        uid: my_uid,
        cpu_millis: 1000,
        memory_mib: 128,
        runtime: JobRuntime::Rvisor,
        is_prestarted_pool: false,
    };
    hook.after_spawn(&ctx_restart)
        .expect("hook must reconnect after pager restart");
    {
        let _client = PagerClient::connect_unix(job_after_restart, &ring_sock)
            .expect("attach after pager restart must succeed");
    }
    hook.on_exit_committed(job_after_restart, 1, PlacementEpoch(9));
    hook.on_exit_committed(job_wrong_pid, 1, PlacementEpoch(1));
    assert_eq!(hook.tracked_count(), 0);
    daemon2.shutdown();
}

#[test]
fn worker_cli_pager_admin_sock_end_to_end_registers_before_start_and_unregisters_on_exit() {
    let tmp = TempDir::new("rvisor-worker-pager-e2e");
    let cache_dir = tmp.0.join("pager-cache");
    let admin_sock = tmp.0.join("pager-admin.sock");
    let ring_sock = tmp.0.join("pager-ring.sock");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    let start_marker = tmp.0.join("warden-started.marker");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    // 1. Start a real PagerDaemon with a seeded blob so the fake warden can prove
    //    both SO_PEERCRED acceptance and cache-charge release on unregister.
    let store = Arc::new(MemoryStore::new());
    let payload = vec![0xCDu8; 4096];
    let blob_id = hash_data(&payload);
    store.put(&blob_id, &payload).expect("put test blob");
    let blob_hex = hex_encode(&blob_id.to_bytes());

    let daemon = PagerDaemon::new(PagerConfig::new(&cache_dir), Arc::clone(&store) as _)
        .expect("start PagerDaemon");
    daemon
        .bind_admin_unix(&admin_sock)
        .expect("bind admin socket");
    daemon.bind_unix(&ring_sock).expect("bind ring socket");

    // 2. Start fake control plane TCP listener on port 0.
    let cp_listener = TcpListener::bind("127.0.0.1:0").expect("bind fake control plane");
    let cp_addr = cp_listener.local_addr().unwrap();

    // 3. Write fake warden launcher that connects to `ring_sock` upon StartColdBoot.
    let warden_bin =
        write_warden_launcher(&tmp.0, Some(&ring_sock), Some(&blob_hex), &start_marker);

    // 4. Spawn real `rvisor-worker` subprocess with `--pager-admin-sock`.
    let worker_bin = env!("CARGO_BIN_EXE_rvisor-worker");
    let child = Command::new(worker_bin)
        .args([
            "--control-plane",
            &cp_addr.to_string(),
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--journal-dir",
            journal_dir.to_str().unwrap(),
            "--warden-bin",
            warden_bin.to_str().unwrap(),
            "--pager-admin-socket",
            admin_sock.to_str().unwrap(),
            "--identity",
            "pager-e2e-worker",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-worker");
    let mut worker = ChildGuard::new(child);

    let mut cp_stream = accept_and_join(&cp_listener);

    // 5. Spawn a sandbox and verify the fake warden's own (uid, pid) passed SO_PEERCRED
    //    and resolved the blob BEFORE returning Ready.
    let job_id = JobId::new(3, 42);
    let item = make_spawn_item(job_id, 777, 1);
    send_worker_msg(
        &mut cp_stream,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![item],
        }),
        10,
    );

    let outcome = wait_for_admit_and_ready(&mut cp_stream, job_id);
    assert!(
        matches!(outcome, ReadyOutcome::Ready { .. }),
        "fake warden must succeed SO_PEERCRED pager connect + resolve before Ready, got {outcome:?}"
    );
    assert!(
        start_marker.exists(),
        "warden must have received StartColdBoot"
    );

    // Verify pager holds the sandbox's blob pin and active tenant accounting while alive.
    let stats_live = daemon.cache_stats();
    assert_eq!(
        stats_live.pinned_blobs, 1,
        "expected pinned_blobs == 1 while sandbox is active, got {stats_live:?}"
    );
    assert_eq!(
        stats_live.active_tenants, 1,
        "expected active_tenants == 1 while sandbox is active, got {stats_live:?}"
    );

    // 6. Terminate the sandbox, wait for ExitReport, send ExitAck.
    send_worker_msg(
        &mut cp_stream,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id,
            epoch: PlacementEpoch(1),
            grace_ms: 2_000,
        }),
        11,
    );
    let exit_rec = wait_for_exit_report_and_ack(&mut cp_stream, job_id);
    assert_eq!(exit_rec.job_id, job_id);

    // 7. Poll until `on_exit_committed` unregisters the job from PagerDaemon and releases
    //    all pins and per-job cache charges.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut unregistered = false;
    while Instant::now() < deadline {
        let stats = daemon.cache_stats();
        if stats.pinned_blobs == 0
            && stats.active_tenants == 0
            && stats.held_bytes == 0
            && matches!(
                PagerClient::connect_unix(job_id, &ring_sock),
                Err(PagerError::Unauthorized(_))
            )
        {
            unregistered = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        unregistered,
        "expected sandbox to be unregistered and held_bytes/pinned_blobs released after ExitAck; stats={:?}",
        daemon.cache_stats()
    );

    // Shut down worker cleanly by closing the control-plane stream.
    drop(cp_stream);
    worker.wait_exit_with_timeout(Duration::from_secs(5));
    daemon.shutdown();
}

#[test]
fn worker_cli_pager_admin_sock_unreachable_fails_closed_before_start() {
    let tmp = TempDir::new("rvisor-worker-pager-fail-closed");
    let missing_admin_sock = tmp.0.join("does-not-exist-pager-admin.sock");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    let start_marker = tmp.0.join("warden-must-not-start.marker");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let cp_listener = TcpListener::bind("127.0.0.1:0").expect("bind fake control plane");
    let cp_addr = cp_listener.local_addr().unwrap();

    let warden_bin = write_warden_launcher(&tmp.0, None, None, &start_marker);

    let worker_bin = env!("CARGO_BIN_EXE_rvisor-worker");
    let child = Command::new(worker_bin)
        .args([
            "--control-plane",
            &cp_addr.to_string(),
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--journal-dir",
            journal_dir.to_str().unwrap(),
            "--warden-bin",
            warden_bin.to_str().unwrap(),
            "--pager-admin-socket",
            missing_admin_sock.to_str().unwrap(),
            "--identity",
            "pager-fail-closed-worker",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-worker");
    let mut worker = ChildGuard::new(child);

    let mut cp_stream = accept_and_join(&cp_listener);

    let job_id = JobId::new(4, 99);
    let item = make_spawn_item(job_id, 555, 1);
    send_worker_msg(
        &mut cp_stream,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![item],
        }),
        20,
    );

    let outcome = wait_for_admit_and_ready(&mut cp_stream, job_id);
    match outcome {
        ReadyOutcome::Failed { message, .. } => {
            assert!(
                message.contains("pager register failed"),
                "expected pager registration failure message, got {message:?}"
            );
        }
        other => panic!("unreachable pager admin socket must fail startup closed, got {other:?}"),
    }
    assert!(
        !start_marker.exists(),
        "StartColdBoot must NEVER be sent to the warden when pager registration fails"
    );

    drop(cp_stream);
    worker.wait_exit_with_timeout(Duration::from_secs(5));
}
