#![forbid(unsafe_code)]

//! End-to-end mTLS 1.3 integration tests for `LogServer::bind_with_mtls`,
//! `LogClient::connect_with_mtls`, `PemSvidReloader`, and the `rvisor-infra-log` binary
//! (`--tls-*` CLI flags and `SIGHUP` zero-downtime leaf rotation).

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::{
    CURRENT_SHARD_SM_VERSION, DEFAULT_LOG_TLS_SERVER_NAME, JobState, LogClient, LogMtlsConfig,
    LogMtlsConnector, LogPeerRole, LogServer, ShardLog, SharedShardLog,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, LeafSvid,
    ParsedCert, PemSvidReloader, RotatingSvidStore, SvidId, SvidPemPaths, SvidRole, SvidRoleKind,
    TwoLoopAuthority, load_svid_from_pem_files, now_unix_secs, write_svid_pem_files,
};
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, HashAlgorithm, JobCreateRequest,
    JobId, JobKind, JobRuntime, JobTier, LeaderTerm, PreemptionOutcome, RECORD_VERSION, RequestId,
};

const TRUST_DOMAIN: &str = "rvisor.internal";
const REGION: &str = "us-west";

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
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

struct ChildGuard(Child);

impl ChildGuard {
    fn id(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn bootstrap_authority(now: i64) -> TwoLoopAuthority {
    TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap TwoLoopAuthority")
}

fn issue_leaf(auth: &TwoLoopAuthority, role: &SvidRole, now: i64) -> LeafSvid {
    let id = SvidId::from_role(TRUST_DOMAIN, role).expect("valid SvidId");
    auth.issue_leaf(&id, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("issue leaf SVID")
}

fn leaf_serial(leaf: &LeafSvid) -> Vec<u8> {
    ParsedCert::from_der(leaf.cert_chain_der[0].as_ref())
        .expect("parse leaf cert DER")
        .serial
}

fn peer_leaf_serial(connector: &LogMtlsConnector, addr: SocketAddr) -> Vec<u8> {
    let (stream, _peer) = connector
        .connect_with_server_name(addr, DEFAULT_LOG_TLS_SERVER_NAME)
        .expect("connect mTLS to inspect server leaf serial");
    let (conn, _tcp) = stream.into_inner();
    let certs = conn
        .peer_certificates()
        .expect("peer certificates present after mTLS handshake");
    ParsedCert::from_der(certs[0].as_ref())
        .expect("parse peer leaf DER")
        .serial
}

fn make_create(req_id: RequestId) -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 77,
        request_id: req_id,
        manifest_digest: [0x11; 32],
        spec_digest: [0x22; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms: 1_900_000_000_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 5,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

fn wait_for_addr_file(path: &Path, timeout: Duration) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(contents) = fs::read_to_string(path) {
            let trimmed = contents.trim();
            if let Ok(addr) = trimmed.parse::<SocketAddr>() {
                return addr;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "timed out waiting for addr file {} to contain a SocketAddr",
        path.display()
    );
}

#[test]
fn mtls_log_server_and_client_roundtrip_authz_and_live_rotation() {
    let tmp = TempDir::new("rvisor-log-mtls-inproc");
    let now = now_unix_secs();
    let auth = bootstrap_authority(now);
    let bundle_store = auth.trust_bundle_store();
    let bundle = bundle_store.current();

    let server_paths = SvidPemPaths::new(
        tmp.path().join("log.crt"),
        tmp.path().join("log.key"),
        tmp.path().join("bundle.pem"),
        TRUST_DOMAIN,
    );
    let leaf1 = issue_leaf(&auth, &SvidRole::log(REGION, "shard-0", "node-1"), now);
    let serial1 = leaf_serial(&leaf1);
    write_svid_pem_files(&server_paths, &leaf1, &bundle).expect("write initial server PEMs");

    let loaded = load_svid_from_pem_files(&server_paths).expect("load server PEMs");
    let reloader = PemSvidReloader::from_loaded(server_paths.clone(), &loaded)
        .with_expected_role(SvidRoleKind::Log);

    let mtls_config = LogMtlsConfig::from_rotating_stores(
        TRUST_DOMAIN,
        REGION,
        Arc::clone(reloader.resolver()),
        reloader.trust_bundle().clone(),
    )
    .with_expected_shard("shard-0")
    .with_allowed_roles(LogPeerRole::control_plane());

    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut server = LogServer::bind_with_mtls("127.0.0.1:0", shared_log, mtls_config)
        .expect("bind mTLS LogServer");
    let addr = server.local_addr();

    // Authorized API client connects over mTLS 1.3 and exercises full RPC surface.
    let api_leaf = issue_leaf(&auth, &SvidRole::api(REGION, "api-1"), now);
    let api_resolver = Arc::new(RotatingSvidStore::new(&api_leaf).expect("api resolver"));
    let api_connector = LogMtlsConnector::from_rotating_stores(
        TRUST_DOMAIN,
        REGION,
        Some("shard-0".into()),
        api_resolver,
        bundle_store.clone(),
    )
    .expect("build API LogMtlsConnector");

    assert_eq!(peer_leaf_serial(&api_connector, addr), serial1);

    let mut client = LogClient::connect_with_mtls(
        addr,
        Duration::from_secs(3),
        &api_connector,
        DEFAULT_LOG_TLS_SERVER_NAME,
    )
    .expect("connect mTLS LogClient");
    assert_eq!(
        client.verified_peer().expect("verified peer").role,
        LogPeerRole::Log
    );

    let (shard_id, leader_term, log_index) = client.ping().expect("ping");
    assert_eq!((shard_id, leader_term, log_index), (0, LeaderTerm(1), 0));

    let caps = client
        .get_shard_capabilities()
        .expect("get_shard_capabilities");
    assert_eq!(caps.supported_version, CURRENT_SHARD_SM_VERSION);
    assert_eq!(caps.effective_version, CURRENT_SHARD_SM_VERSION);

    let create_outcome = client
        .append_create(None, make_create([0xAA; 16]), 1_700_000_000_000)
        .expect("append_create rpc")
        .expect("append_create committed");
    let job_id = create_outcome.job_id;

    let query = client.query_job(job_id).expect("query_job");
    assert!(query.found);
    assert_eq!(query.state, JobState::Pending);

    // Exercise long-poll timeout adjustment (`round_trip_with_extra_wait`) over mTLS.
    let ready = client.wait_ready(job_id, 50).expect("wait_ready");
    assert!(ready.found);
    assert!(!ready.ready);
    assert_eq!(ready.state, JobState::Pending);

    // Plaintext client must be rejected cleanly without killing the server.
    if let Ok(mut plain) = LogClient::connect(addr, Duration::from_secs(1)) {
        assert!(
            plain.ping().is_err(),
            "plaintext client must fail against mTLS LogServer"
        );
    }

    // Unauthorized role (`Worker` is excluded from `LogPeerRole::control_plane()`) must fail.
    let worker_leaf = issue_leaf(&auth, &SvidRole::worker(REGION, "worker-1"), now);
    let worker_resolver = Arc::new(RotatingSvidStore::new(&worker_leaf).expect("worker resolver"));
    let worker_connector = LogMtlsConnector::from_rotating_stores(
        TRUST_DOMAIN,
        REGION,
        Some("shard-0".into()),
        worker_resolver,
        bundle_store.clone(),
    )
    .expect("build worker connector");
    match LogClient::connect_with_mtls(
        addr,
        Duration::from_secs(2),
        &worker_connector,
        DEFAULT_LOG_TLS_SERVER_NAME,
    ) {
        Err(_) => {}
        Ok(mut c) => {
            assert!(
                c.ping().is_err(),
                "worker SVID must be rejected by control_plane()-only LogServer"
            );
        }
    }

    // Wrong-shard Log peer must be rejected post-handshake by `verify_log_peer`.
    let wrong_shard_leaf = issue_leaf(&auth, &SvidRole::log(REGION, "shard-99", "node-2"), now);
    let wrong_shard_resolver =
        Arc::new(RotatingSvidStore::new(&wrong_shard_leaf).expect("wrong shard resolver"));
    let wrong_shard_connector = LogMtlsConnector::from_rotating_stores(
        TRUST_DOMAIN,
        REGION,
        Some("shard-0".into()),
        wrong_shard_resolver,
        bundle_store,
    )
    .expect("build wrong-shard connector");
    match LogClient::connect_with_mtls(
        addr,
        Duration::from_secs(2),
        &wrong_shard_connector,
        DEFAULT_LOG_TLS_SERVER_NAME,
    ) {
        Err(_) => {}
        Ok(mut c) => {
            assert!(
                c.ping().is_err(),
                "wrong-shard Log peer must be rejected by LogServer"
            );
        }
    }

    // Live leaf rotation via `PemSvidReloader::reload_now()` takes effect on the next handshake
    // without interrupting existing connections or restarting `LogServer`.
    let leaf2 = issue_leaf(&auth, &SvidRole::log(REGION, "shard-0", "node-1"), now);
    let serial2 = leaf_serial(&leaf2);
    assert_ne!(serial1, serial2, "rotated leaf must have a fresh serial");
    write_svid_pem_files(&server_paths, &leaf2, &bundle).expect("write rotated server PEMs");
    reloader.reload_now().expect("reload_now");
    assert_eq!(reloader.reloads_succeeded(), 1);

    assert_eq!(peer_leaf_serial(&api_connector, addr), serial2);

    // Existing client connection and fresh client connection both keep working.
    let (s_id, term, idx) = client.ping().expect("existing client ping after rotation");
    assert_eq!(
        (s_id, term, idx),
        (0, LeaderTerm(1), create_outcome.log_index)
    );

    let mut fresh = LogClient::connect_with_mtls(
        addr,
        Duration::from_secs(3),
        &api_connector,
        DEFAULT_LOG_TLS_SERVER_NAME,
    )
    .expect("fresh mTLS client after rotation");
    assert_eq!(
        fresh.ping().expect("fresh ping"),
        (0, LeaderTerm(1), create_outcome.log_index)
    );

    server.shutdown();
}

#[test]
fn cli_binary_mtls_and_sighup_rotation() {
    let tmp = TempDir::new("rvisor-log-cli-mtls");
    let state_dir = tmp.path().join("state");
    let addr_file = tmp.path().join("log.addr");

    let now = now_unix_secs();
    let auth = bootstrap_authority(now);
    let bundle_store = auth.trust_bundle_store();
    let bundle = bundle_store.current();

    let server_paths = SvidPemPaths::new(
        tmp.path().join("server.crt"),
        tmp.path().join("server.key"),
        tmp.path().join("bundle.pem"),
        TRUST_DOMAIN,
    );
    // Shard 3 -> default `--tls-shard` is `shard-3`.
    let leaf1 = issue_leaf(&auth, &SvidRole::log(REGION, "shard-3", "node-1"), now);
    let serial1 = leaf_serial(&leaf1);
    write_svid_pem_files(&server_paths, &leaf1, &bundle).expect("write server PEMs");

    let child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-log"))
            .args([
                "--listen",
                "127.0.0.1:0",
                "--state-dir",
                state_dir.to_str().unwrap(),
                "--addr-file",
                addr_file.to_str().unwrap(),
                "--shard-id",
                "3",
                "--tls-cert",
                server_paths.cert_chain.to_str().unwrap(),
                "--tls-key",
                server_paths.private_key.to_str().unwrap(),
                "--tls-trust-bundle",
                server_paths.trust_bundle.to_str().unwrap(),
                "--tls-trust-domain",
                TRUST_DOMAIN,
                "--tls-region",
                REGION,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-infra-log"),
    );

    let addr = wait_for_addr_file(&addr_file, Duration::from_secs(5));

    let api_leaf = issue_leaf(&auth, &SvidRole::api(REGION, "api-1"), now);
    let api_resolver = Arc::new(RotatingSvidStore::new(&api_leaf).expect("api resolver"));
    let api_connector = LogMtlsConnector::from_rotating_stores(
        TRUST_DOMAIN,
        REGION,
        Some("shard-3".into()),
        api_resolver,
        bundle_store,
    )
    .expect("build API connector");

    assert_eq!(peer_leaf_serial(&api_connector, addr), serial1);

    let mut client = LogClient::connect_with_mtls(
        addr,
        Duration::from_secs(3),
        &api_connector,
        DEFAULT_LOG_TLS_SERVER_NAME,
    )
    .expect("connect mTLS to binary");
    assert_eq!(client.ping().expect("ping"), (3, LeaderTerm(1), 0));

    let created = client
        .append_create(None, make_create([0xBB; 16]), 1_700_000_000_000)
        .expect("append_create rpc")
        .expect("append_create committed");
    assert_eq!(created.job_id.shard, 3);

    // Plaintext connection fails cleanly without killing the server.
    if let Ok(mut plain) = LogClient::connect(addr, Duration::from_secs(1)) {
        assert!(
            plain.ping().is_err(),
            "plaintext client must fail against mTLS binary"
        );
    }

    #[cfg(unix)]
    {
        let leaf2 = issue_leaf(&auth, &SvidRole::log(REGION, "shard-3", "node-1"), now);
        let serial2 = leaf_serial(&leaf2);
        assert_ne!(serial1, serial2);
        write_svid_pem_files(&server_paths, &leaf2, &bundle)
            .expect("overwrite rotated server PEMs");

        let status = Command::new("kill")
            .args(["-HUP", &child.id().to_string()])
            .status()
            .expect("send SIGHUP to child");
        assert!(status.success(), "kill -HUP failed: {status}");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut observed_serial = Vec::new();
        while Instant::now() < deadline {
            observed_serial = peer_leaf_serial(&api_connector, addr);
            if observed_serial == serial2 {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(
            observed_serial, serial2,
            "server must present rotated leaf serial after SIGHUP"
        );

        let mut after_rotation = LogClient::connect_with_mtls(
            addr,
            Duration::from_secs(3),
            &api_connector,
            DEFAULT_LOG_TLS_SERVER_NAME,
        )
        .expect("connect mTLS after SIGHUP rotation");
        let (shard_id, leader_term, log_index) = after_rotation.ping().expect("ping after SIGHUP");
        assert_eq!((shard_id, leader_term), (3, LeaderTerm(1)));
        assert_eq!(log_index, created.log_index);
    }

    drop(child);
}

#[test]
fn cli_binary_rejects_partial_tls_flags() {
    let tmp = TempDir::new("rvisor-log-cli-partial-tls");
    let state_dir = tmp.path().join("state");

    let output = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-log"))
        .args([
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--tls-cert",
            "/nonexistent/cert.pem",
            "--tls-key",
            "/nonexistent/key.pem",
        ])
        .output()
        .expect("run rvisor-infra-log with partial tls flags");

    assert!(
        !output.status.success(),
        "partial --tls-* flags must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("partial TLS configuration"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn cli_binary_rejects_tls_shard_without_tls_flags() {
    let tmp = TempDir::new("rvisor-log-cli-shard-only");
    let state_dir = tmp.path().join("state");

    let output = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-log"))
        .args([
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--tls-shard",
            "shard-0",
        ])
        .output()
        .expect("run rvisor-infra-log with --tls-shard only");

    assert!(
        !output.status.success(),
        "--tls-shard without --tls-* must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--tls-shard requires"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn cli_binary_rejects_non_log_leaf_svid() {
    let tmp = TempDir::new("rvisor-log-cli-wrong-role");
    let state_dir = tmp.path().join("state");

    let now = now_unix_secs();
    let auth = bootstrap_authority(now);
    let bundle = auth.trust_bundle_store().current();
    let paths = SvidPemPaths::new(
        tmp.path().join("api.crt"),
        tmp.path().join("api.key"),
        tmp.path().join("bundle.pem"),
        TRUST_DOMAIN,
    );
    let api_leaf = issue_leaf(&auth, &SvidRole::api(REGION, "api-1"), now);
    write_svid_pem_files(&paths, &api_leaf, &bundle).expect("write api PEMs");

    let output = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-log"))
        .args([
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--tls-cert",
            paths.cert_chain.to_str().unwrap(),
            "--tls-key",
            paths.private_key.to_str().unwrap(),
            "--tls-trust-bundle",
            paths.trust_bundle.to_str().unwrap(),
            "--tls-trust-domain",
            TRUST_DOMAIN,
            "--tls-region",
            REGION,
        ])
        .output()
        .expect("run rvisor-infra-log with non-Log leaf SVID");

    assert!(
        !output.status.success(),
        "non-Log leaf SVID must be rejected at startup"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("expected Log"),
        "unexpected stderr: {stderr}"
    );
}
