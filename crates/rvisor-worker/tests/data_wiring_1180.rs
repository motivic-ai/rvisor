#![forbid(unsafe_code)]

//! Integration tests for Issue #1180 Item 1: `rvisor-worker` -> `rvisor-warden`
//! `--data-socket` / `--data-worker-socket` + per-tenant `--data-namespace` wiring,
//! idle warden pool bypass, fail-closed validation, and `JobRuntime::Bare` exclusion.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, FrameHeader,
    HashAlgorithm, JobId, JobLimits, JobRuntime, JoinResponse, LeaderTerm, LeaseTerm,
    PROTOCOL_VERSION, PlacementEpoch, RECORD_VERSION, ReadyOutcome, SPAWN_TENANT_PROTOCOL_VERSION,
    SpawnBatch, SpawnItem, SpawnMode, SpawnSource, TenantId, WorkerMessage,
};
use rvisor_warden_control::WardenControlMessage;
use rvisor_worker::wire::{
    FrameRead, WardenFrameReader, read_worker_frame, write_worker_frame_with_version,
};
use rvisor_worker::{
    DEFAULT_DATA_NAMESPACE_PREFIX, DEFAULT_IMDS_POLL_INTERVAL_MS, MAX_DATA_NAMESPACE_PREFIX_LEN,
    WardenDataConfig, WardenDataEndpoint, WorkerConfig, format_data_namespace,
    validate_data_namespace_prefix, warden_data_args,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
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

    fn kill_and_wait(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn write_executable_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).expect("write script");
    let mut perms = fs::metadata(&path).expect("stat script").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).expect("chmod script");
    path
}

fn make_base_worker_config(
    cp_addr: SocketAddr,
    blob_dir: PathBuf,
    journal_dir: PathBuf,
    warden_bin: Option<PathBuf>,
    warden_pool_size: usize,
) -> WorkerConfig {
    WorkerConfig {
        control_plane: cp_addr.to_string(),
        listen: "127.0.0.1:0".into(),
        blob_dir,
        journal_dir,
        warden_bin,
        identity: Some("w-data-1180".into()),
        reclaimable: false,
        reclaim_notice_ms: 0,
        addr_file: None,
        region_id: 0,
        az_id: 0,
        vpc_id: 0,
        imds_endpoint: None,
        imds_poll_interval_ms: DEFAULT_IMDS_POLL_INTERVAL_MS,
        warden_pool_size,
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

fn send_worker_msg(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    write_worker_frame_with_version(stream, PROTOCOL_VERSION, msg, corr)
        .expect("write worker frame");
}

fn recv_worker_msg(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
    read_worker_frame(stream)
        .expect("read worker frame")
        .expect("unexpected EOF reading worker frame")
}

fn accept_and_join(listener: &TcpListener) -> TcpStream {
    accept_and_join_with_version(listener, PROTOCOL_VERSION)
}

fn accept_and_join_with_version(listener: &TcpListener, negotiated_version: u16) -> TcpStream {
    listener.set_nonblocking(true).expect("set_nonblocking");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stream = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("accept failed: {e}"),
        }
    };
    stream.set_nonblocking(false).expect("set blocking");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .expect("set write timeout");

    let (hdr, msg) = recv_worker_msg(&mut stream);
    assert!(
        matches!(msg, WorkerMessage::JoinRequest(_)),
        "expected JoinRequest, got {msg:?}"
    );

    let join_resp = WorkerMessage::JoinResponse(JoinResponse {
        worker_id: 42,
        lease_term: LeaseTerm(1),
        lease_duration_ms: 60_000,
        fence_margin_ms: 5_000,
        telemetry_interval_ms: 60_000,
        negotiated_protocol_version: negotiated_version,
        tunnel_key: [0u8; 32],
    });
    write_worker_frame_with_version(
        &mut stream,
        PROTOCOL_VERSION,
        &join_resp,
        hdr.correlation_id,
    )
    .expect("write join response");
    stream
}

fn make_cold_boot_item(job_id: JobId, req_byte: u8, tenant_id: TenantId) -> SpawnItem {
    SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: [req_byte; 16],
        job_id,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        source: SpawnSource::ColdBoot {
            spec: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0x55; 32],
            ),
        },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Rvisor,
        limits: JobLimits {
            cpu_millis: 500,
            memory_mib: 128,
        },
        deadline_unix_ms: now_unix_ms() + 30_000,
        tenant_id,
        environment_id: 0,
        mesh_ids: [0; 4],
    }
}

fn wait_for_ready_or_fail(stream: &mut TcpStream, job_id: JobId) -> ReadyOutcome {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for SpawnReadyEvent for {job_id:?}"
        );
        let (_, msg) = recv_worker_msg(stream);
        match msg {
            WorkerMessage::SpawnReadyEvent(ev) if ev.job_id == job_id => return ev.outcome,
            WorkerMessage::TelemetryBatch(_) | WorkerMessage::LeaseRenewRequest(_) => continue,
            other => panic!("unexpected message while waiting for Ready: {other:?}"),
        }
    }
}

fn wait_for_exit_report(stream: &mut TcpStream, job_id: JobId) -> ExitRecord {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for ExitReport for {job_id:?}"
        );
        let (hdr, msg) = recv_worker_msg(stream);
        match msg {
            WorkerMessage::ExitReport(rep) if rep.record.job_id == job_id => {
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
            WorkerMessage::TelemetryBatch(_) | WorkerMessage::LeaseRenewRequest(_) => continue,
            other => panic!("unexpected message while waiting for ExitReport: {other:?}"),
        }
    }
}

fn write_fake_warden_script(dir: &Path, args_log: &Path) -> PathBuf {
    let test_exe = std::env::current_exe().expect("current_exe");
    write_executable_script(
        dir,
        "fake-warden-1180.sh",
        &format!(
            "#!/bin/sh\n\
             echo \"ARGS: $*\" >> \"{args_log}\"\n\
             SOCK=\"\"\n\
             PREV=\"\"\n\
             for arg in \"$@\"; do\n\
               if [ \"$PREV\" = \"--control-socket\" ]; then SOCK=\"$arg\"; fi\n\
               PREV=\"$arg\"\n\
             done\n\
             export RVISOR_DATA1180_WARDEN_SOCKET=\"$SOCK\"\n\
             exec \"{exe}\" --exact data_wiring_1180_fake_warden_helper --nocapture\n",
            args_log = args_log.display(),
            exe = test_exe.display(),
        ),
    )
}

/// Helper invoked by `fake-warden-1180.sh` (no-op when run directly by `cargo test`).
#[test]
fn data_wiring_1180_fake_warden_helper() {
    let Ok(sock_path) = std::env::var("RVISOR_DATA1180_WARDEN_SOCKET") else {
        return;
    };
    let listener = UnixListener::bind(&sock_path).expect("bind fake warden control socket");
    let (mut stream, _) = listener.accept().expect("accept worker connection");
    let mut reader = WardenFrameReader::new();
    match reader.read_next(&mut stream).expect("read start") {
        FrameRead::Frame(_, WardenControlMessage::StartColdBoot(start)) => {
            let ready = WardenControlMessage::Ready.encode_frame(1).unwrap();
            let _ = stream.write_all(&ready);
            let exit = WardenControlMessage::Exited(ExitRecord {
                record_version: RECORD_VERSION,
                job_id: start.job_id,
                worker_id: start.worker_id,
                attempt: start.attempt,
                epoch: start.epoch,
                reason: ExitReason::Exited,
                exit_code: 0,
                exited_at_unix_ms: now_unix_ms(),
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            })
            .encode_frame(2)
            .unwrap();
            let _ = stream.write_all(&exit);
        }
        FrameRead::Frame(_, WardenControlMessage::Terminate(_)) | FrameRead::Eof => {}
        other => panic!("fake warden got unexpected frame: {other:?}"),
    }
    let _ = fs::remove_file(&sock_path);
}

#[test]
fn warden_data_args_round_trips_and_validates() {
    // Zero-overhead default when neither socket is configured.
    assert_eq!(
        warden_data_args(None, None, None, 42).expect("default empty"),
        Vec::<String>::new()
    );
    assert_eq!(format_data_namespace(None, 42), "tenant-42");
    assert_eq!(
        format_data_namespace(Some(DEFAULT_DATA_NAMESPACE_PREFIX), 0),
        "tenant-0"
    );
    assert_eq!(format_data_namespace(Some("prod"), 99), "prod-99");

    // --data-socket mode (default prefix).
    let ds_args = warden_data_args(
        Some(Path::new("/run/rvisor/infra-data.sock")),
        None,
        None,
        42,
    )
    .expect("data-socket args");
    assert_eq!(
        ds_args,
        vec![
            "--data-socket",
            "/run/rvisor/infra-data.sock",
            "--data-namespace",
            "tenant-42",
        ]
    );

    // --data-worker-socket mode (custom prefix).
    let dws_args = warden_data_args(
        None,
        Some(Path::new("/run/rvisor/worker-data.sock")),
        Some("org_a:ns/t"),
        101,
    )
    .expect("data-worker-socket args");
    assert_eq!(
        dws_args,
        vec![
            "--data-worker-socket",
            "/run/rvisor/worker-data.sock",
            "--data-namespace",
            "org_a:ns/t-101",
        ]
    );

    // Max-length prefix + u64::MAX fits within rvisor_worker_data::MAX_NAME_LEN (4096).
    let max_prefix = "p".repeat(MAX_DATA_NAMESPACE_PREFIX_LEN);
    validate_data_namespace_prefix(&max_prefix).expect("max prefix valid");
    let max_ns = format_data_namespace(Some(&max_prefix), u64::MAX);
    assert_eq!(max_ns.len(), rvisor_worker_data::MAX_NAME_LEN);
    assert!(!max_ns.bytes().any(|b| b == 0));

    // Overlong prefix rejected.
    let overlong = "p".repeat(MAX_DATA_NAMESPACE_PREFIX_LEN + 1);
    assert!(validate_data_namespace_prefix(&overlong).is_err());

    // Mutually exclusive sockets rejected.
    let err = warden_data_args(
        Some(Path::new("/tmp/a.sock")),
        Some(Path::new("/tmp/b.sock")),
        None,
        1,
    )
    .expect_err("mutually exclusive sockets must error");
    assert!(err.contains("mutually exclusive"), "{err}");

    // Empty paths rejected.
    assert!(warden_data_args(Some(Path::new("")), None, None, 1).is_err());
    assert!(warden_data_args(None, Some(Path::new("")), None, 1).is_err());

    // Namespace prefix without either socket rejected (matches CLI parser).
    let orphan_prefix_err = warden_data_args(None, None, Some("orphan"), 1)
        .expect_err("prefix without socket must error");
    assert!(
        orphan_prefix_err.contains("--data-namespace-prefix"),
        "{orphan_prefix_err}"
    );

    // WardenDataConfig::from_options produces exact endpoint variant.
    let cfg = WardenDataConfig::from_options(
        None,
        Some(PathBuf::from("/run/rvisor/wd.sock")),
        Some("t".into()),
    )
    .expect("from_options")
    .expect("some config");
    assert_eq!(
        cfg.endpoint,
        WardenDataEndpoint::DataWorkerSocket(PathBuf::from("/run/rvisor/wd.sock"))
    );
    assert_eq!(cfg.namespace_for_tenant(7), "t-7");
}

#[test]
fn worker_run_fails_closed_on_mutually_exclusive_or_invalid_data_config() {
    let dir = TempDir::new("data1180-fail-closed");
    let cp_addr: SocketAddr = "127.0.0.1:1".parse().unwrap();

    // 1. Both data_socket and data_worker_socket set programmatically.
    let mut cfg = make_base_worker_config(
        cp_addr,
        dir.path().join("blobs1"),
        dir.path().join("journal1"),
        None,
        0,
    );
    cfg.data_socket = Some(PathBuf::from("/tmp/a.sock"));
    cfg.data_worker_socket = Some(PathBuf::from("/tmp/b.sock"));
    let err = rvisor_worker::worker::run(cfg).expect_err("both sockets set must fail closed");
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert!(err.to_string().contains("mutually exclusive"), "{err}");

    // 2. Invalid namespace prefix set programmatically.
    let mut cfg = make_base_worker_config(
        cp_addr,
        dir.path().join("blobs2"),
        dir.path().join("journal2"),
        None,
        0,
    );
    cfg.data_worker_socket = Some(PathBuf::from("/tmp/b.sock"));
    cfg.data_namespace_prefix = Some("bad prefix".into());
    let err = rvisor_worker::worker::run(cfg).expect_err("invalid prefix must fail closed");
    assert_eq!(err.kind(), ErrorKind::InvalidInput);

    // 3. Empty data_socket path set programmatically.
    let mut cfg = make_base_worker_config(
        cp_addr,
        dir.path().join("blobs3"),
        dir.path().join("journal3"),
        None,
        0,
    );
    cfg.data_socket = Some(PathBuf::new());
    let err = rvisor_worker::worker::run(cfg).expect_err("empty socket path must fail closed");
    assert_eq!(err.kind(), ErrorKind::InvalidInput);

    // 4. Namespace prefix set programmatically without either socket.
    let mut cfg = make_base_worker_config(
        cp_addr,
        dir.path().join("blobs4"),
        dir.path().join("journal4"),
        None,
        0,
    );
    cfg.data_namespace_prefix = Some("orphan".into());
    let err =
        rvisor_worker::worker::run(cfg).expect_err("prefix without data socket must fail closed");
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert!(err.to_string().contains("--data-namespace-prefix"), "{err}");
}

#[test]
fn worker_run_fails_closed_when_scheduler_negotiates_pre_tenant_protocol() {
    let dir = TempDir::new("data1180-pre-tenant-proto");
    let blob_dir = dir.path().join("blobs");
    let journal_dir = dir.path().join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let args_log = dir.path().join("warden-args.log");
    let warden_script = write_fake_warden_script(dir.path(), &args_log);
    let data_worker_sock = dir.path().join("worker-data.sock");

    let cp_listener = TcpListener::bind("127.0.0.1:0").expect("bind control plane");
    let cp_addr = cp_listener.local_addr().unwrap();

    let mut cfg = make_base_worker_config(cp_addr, blob_dir, journal_dir, Some(warden_script), 1);
    cfg.data_worker_socket = Some(data_worker_sock);

    let worker_handle = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let _cp = accept_and_join_with_version(&cp_listener, SPAWN_TENANT_PROTOCOL_VERSION - 1);

    let err = worker_handle
        .join()
        .expect("worker thread")
        .expect_err("worker must refuse negotiated protocol < PROTOCOL_VERSION");
    assert_eq!(err.kind(), ErrorKind::InvalidData);
    assert!(
        err.to_string().contains("unsupported protocol version"),
        "expected unsupported protocol version error, got: {err}"
    );
    assert!(
        !args_log.exists(),
        "no warden or idle pool process may be spawned when protocol negotiation fails closed"
    );
}

#[test]
fn worker_data_worker_socket_bypasses_pool_and_isolates_tenants() {
    let dir = TempDir::new("data1180-worker-sock");
    let blob_dir = dir.path().join("blobs");
    let journal_dir = dir.path().join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let args_log = dir.path().join("warden-args.log");
    let warden_script = write_fake_warden_script(dir.path(), &args_log);
    let data_worker_sock = dir.path().join("worker-data.sock");

    let cp_listener = TcpListener::bind("127.0.0.1:0").expect("bind control plane");
    let cp_addr = cp_listener.local_addr().unwrap();

    let mut cfg = make_base_worker_config(
        cp_addr,
        blob_dir,
        journal_dir,
        Some(warden_script),
        1, // Non-zero idle pool size to prove data-scoped sandboxes bypass the pool!
    );
    cfg.data_worker_socket = Some(data_worker_sock.clone());

    let worker_handle = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&cp_listener);

    let job_a = JobId::new(1, 10);
    let job_b = JobId::new(1, 11);
    send_worker_msg(
        &mut cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![
                make_cold_boot_item(job_a, 1, 101),
                make_cold_boot_item(job_b, 2, 202),
            ],
        }),
        10,
    );

    let mut admitted = 0;
    while admitted < 2 {
        let (_, msg) = recv_worker_msg(&mut cp);
        if let WorkerMessage::SpawnAdmitReply(r) = msg {
            assert_eq!(r.decision, AdmitDecision::Admitted);
            admitted += 1;
        }
    }

    // Both jobs must reach Ready and exit 0 (order between the two is concurrent).
    let mut ready_jobs = Vec::new();
    let mut exited_jobs = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    while ready_jobs.len() < 2 || exited_jobs.len() < 2 {
        assert!(Instant::now() < deadline, "timed out waiting for jobs");
        let (hdr, msg) = recv_worker_msg(&mut cp);
        match msg {
            WorkerMessage::SpawnReadyEvent(ev) => {
                assert!(
                    matches!(ev.outcome, ReadyOutcome::Ready { .. }),
                    "expected Ready, got {:?}",
                    ev.outcome
                );
                ready_jobs.push(ev.job_id);
            }
            WorkerMessage::ExitReport(rep) => {
                assert_eq!(rep.record.reason, ExitReason::Exited);
                assert_eq!(rep.record.exit_code, 0);
                send_worker_msg(
                    &mut cp,
                    &WorkerMessage::ExitAck {
                        job_id: rep.record.job_id,
                        attempt: rep.record.attempt,
                        epoch: rep.record.epoch,
                    },
                    hdr.correlation_id,
                );
                exited_jobs.push(rep.record.job_id);
            }
            WorkerMessage::TelemetryBatch(_) | WorkerMessage::LeaseRenewRequest(_) => continue,
            other => panic!("unexpected message: {other:?}"),
        }
    }

    drop(cp);
    worker_handle
        .join()
        .expect("worker thread")
        .expect("worker exit");

    let log = fs::read_to_string(&args_log).expect("read warden args log");
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(
        lines.len(),
        2,
        "idle warden pool must not pre-spawn wardens when data service is configured; log:\n{log}"
    );
    let expected_sock_flag = format!("--data-worker-socket {}", data_worker_sock.display());

    let tenant_101_lines: Vec<&&str> = lines
        .iter()
        .filter(|l| l.contains(&expected_sock_flag) && l.contains("--data-namespace tenant-101"))
        .collect();
    let tenant_202_lines: Vec<&&str> = lines
        .iter()
        .filter(|l| l.contains(&expected_sock_flag) && l.contains("--data-namespace tenant-202"))
        .collect();

    assert_eq!(
        tenant_101_lines.len(),
        1,
        "expected exactly one warden spawn for tenant-101 with --data-worker-socket; log:\n{log}"
    );
    assert_eq!(
        tenant_202_lines.len(),
        1,
        "expected exactly one warden spawn for tenant-202 with --data-worker-socket; log:\n{log}"
    );
    assert!(
        !tenant_101_lines[0].contains("--data-socket ")
            && !tenant_202_lines[0].contains("--data-socket "),
        "must not pass --data-socket when --data-worker-socket is configured; log:\n{log}"
    );
}

#[test]
fn worker_data_socket_bypasses_pool_with_custom_prefix_and_isolates_tenants() {
    let dir = TempDir::new("data1180-data-sock");
    let blob_dir = dir.path().join("blobs");
    let journal_dir = dir.path().join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let args_log = dir.path().join("warden-args.log");
    let warden_script = write_fake_warden_script(dir.path(), &args_log);
    let data_sock = dir.path().join("infra-data.sock");

    let cp_listener = TcpListener::bind("127.0.0.1:0").expect("bind control plane");
    let cp_addr = cp_listener.local_addr().unwrap();

    let mut cfg = make_base_worker_config(
        cp_addr,
        blob_dir,
        journal_dir,
        Some(warden_script),
        1, // Non-zero idle pool size to prove data-scoped sandboxes bypass the pool!
    );
    cfg.data_socket = Some(data_sock.clone());
    cfg.data_namespace_prefix = Some("cust".into());

    let worker_handle = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&cp_listener);

    for (seq, req_byte, tenant_id) in [(20u64, 3u8, 101u64), (21u64, 4u8, 202u64)] {
        let job_id = JobId::new(2, seq);
        send_worker_msg(
            &mut cp,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![make_cold_boot_item(job_id, req_byte, tenant_id)],
            }),
            seq,
        );
        let (_, admit) = recv_worker_msg(&mut cp);
        assert!(matches!(
            admit,
            WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
        ));
        let outcome = wait_for_ready_or_fail(&mut cp, job_id);
        assert!(
            matches!(outcome, ReadyOutcome::Ready { .. }),
            "expected Ready for {job_id:?}, got {outcome:?}"
        );
        let exit = wait_for_exit_report(&mut cp, job_id);
        assert_eq!(exit.reason, ExitReason::Exited);
        assert_eq!(exit.exit_code, 0);
    }

    drop(cp);
    worker_handle
        .join()
        .expect("worker thread")
        .expect("worker exit");

    let log = fs::read_to_string(&args_log).expect("read warden args log");
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(
        lines.len(),
        2,
        "idle warden pool must not pre-spawn wardens when data service is configured; log:\n{log}"
    );
    let expected_sock_flag = format!("--data-socket {}", data_sock.display());

    let tenant_101_lines: Vec<&&str> = lines
        .iter()
        .filter(|l| l.contains(&expected_sock_flag) && l.contains("--data-namespace cust-101"))
        .collect();
    let tenant_202_lines: Vec<&&str> = lines
        .iter()
        .filter(|l| l.contains(&expected_sock_flag) && l.contains("--data-namespace cust-202"))
        .collect();

    assert_eq!(
        tenant_101_lines.len(),
        1,
        "expected exactly one warden spawn for cust-101 with --data-socket; log:\n{log}"
    );
    assert_eq!(
        tenant_202_lines.len(),
        1,
        "expected exactly one warden spawn for cust-202 with --data-socket; log:\n{log}"
    );
    assert!(
        !tenant_101_lines[0].contains("--data-worker-socket")
            && !tenant_202_lines[0].contains("--data-worker-socket"),
        "must not pass --data-worker-socket when --data-socket is configured; log:\n{log}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn bare_runtime_receives_no_data_flags() {
    use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};

    let dir = TempDir::new("data1180-bare-excl");
    let blob_dir = dir.path().join("blobs");
    let journal_dir = dir.path().join("journal");
    fs::create_dir_all(&journal_dir).unwrap();

    let store = LocalDirStore::open(&blob_dir).expect("open blob dir");
    let (image, _) = store
        .put_data(&fs::read("/bin/sh").expect("read /bin/sh"))
        .expect("put /bin/sh");
    let cmdline_out = dir.path().join("bare-supervisor-cmdline.bin");
    let script = format!("cat /proc/$PPID/cmdline > \"{}\"", cmdline_out.display());
    let (spec, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image,
            argv: vec!["sh".into(), "-c".into(), script],
            env: vec!["PATH=/usr/bin:/bin".into()],
            tty: false,
            options: Default::default(),
        })
        .expect("put bare spec");

    let cp_listener = TcpListener::bind("127.0.0.1:0").expect("bind control plane");
    let cp_addr = cp_listener.local_addr().unwrap();
    let data_worker_sock = dir.path().join("worker-data.sock");

    let worker_child = Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
        .arg("--control-plane")
        .arg(cp_addr.to_string())
        .args(["--listen", "127.0.0.1:0"])
        .arg("--blob-dir")
        .arg(&blob_dir)
        .arg("--journal-dir")
        .arg(&journal_dir)
        .arg("--warden-bin")
        .arg(dir.path().join("no-warden"))
        .arg("--data-worker-socket")
        .arg(&data_worker_sock)
        .args(["--data-namespace-prefix", "baretest"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-worker");
    let mut worker_guard = ChildGuard::new(worker_child);

    let mut cp = accept_and_join(&cp_listener);

    let job_id = JobId::new(3, 30);
    let item = SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: [0x33; 16],
        job_id,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        source: SpawnSource::Bare { spec },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Bare,
        limits: JobLimits {
            cpu_millis: 500,
            memory_mib: 128,
        },
        deadline_unix_ms: now_unix_ms() + 30_000,
        tenant_id: 303,
        environment_id: 0,
        mesh_ids: [0; 4],
    };
    send_worker_msg(
        &mut cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![item],
        }),
        30,
    );

    let (_, admit) = recv_worker_msg(&mut cp);
    assert!(matches!(
        admit,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
    ));
    let outcome = wait_for_ready_or_fail(&mut cp, job_id);
    assert!(
        matches!(outcome, ReadyOutcome::Ready { .. }),
        "bare job must start cleanly without --data-* flags, got {outcome:?}"
    );
    let exit = wait_for_exit_report(&mut cp, job_id);
    assert_eq!(exit.reason, ExitReason::Exited);
    assert_eq!(exit.exit_code, 0);

    drop(cp);
    worker_guard.kill_and_wait();

    let mut raw = Vec::new();
    fs::File::open(&cmdline_out)
        .expect("read bare supervisor cmdline")
        .read_to_end(&mut raw)
        .expect("read cmdline bytes");
    let argv: Vec<String> = raw
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    assert!(
        argv.windows(2).any(|w| w == ["--personality", "bare"]),
        "expected bare supervisor argv, got: {argv:?}"
    );
    assert!(
        !argv.iter().any(|a| a.starts_with("--data-")),
        "bare supervisor MUST NOT receive any --data-* flags, got: {argv:?}"
    );
}
