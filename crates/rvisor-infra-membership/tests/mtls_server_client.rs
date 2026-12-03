#![forbid(unsafe_code)]

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::{ClusterConfig, RaftConfig, WalDurability};
use rvisor_infra_membership::{
    DEFAULT_MEMBERSHIP_TLS_SERVER_NAME, Locality, MembershipClient, MembershipConfig,
    MembershipEvent, MembershipMtlsConfig, MembershipMtlsConnector, MembershipNode,
    MembershipServer, MembershipServerConfig, WorkerStatus,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_ROOT_TTL_SECS, PemSvidReloader, RotatingSvidStore,
    SvidId, SvidPemPaths, SvidRole, SvidRoleKind, TwoLoopAuthority, load_svid_from_pem_files,
    now_unix_secs, write_svid_pem_files,
};
use rvisor_protocol::{HostArch, HostProbe, JoinRequest};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-mem-mtls-{prefix}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    fn spawn(mut cmd: Command) -> Self {
        let child = cmd.spawn().expect("spawn rvisor-infra-membership binary");
        Self { child }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn bootstrap_authority(trust_domain: &str, now: i64) -> TwoLoopAuthority {
    TwoLoopAuthority::new(
        trust_domain,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap two-loop authority")
}

fn sample_join_request(identity: &str, listen_addr: &str) -> JoinRequest {
    JoinRequest {
        min_protocol_version: rvisor_protocol::MIN_SUPPORTED_PROTOCOL_VERSION,
        max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        identity: identity.to_owned(),
        listen_addr: listen_addr.to_owned(),
        tunnel_addr: String::new(),
        probe: HostProbe {
            arch: HostArch::X86_64,
            cpu_feature_fingerprint: [0x11; 32],
            total_memory_mib: 16_384,
            total_cpu_millis: 4_000,
            has_kvm: true,
            vivid: false,
            vivid_partial_restore: false,
            reclaimable: false,
            reclaim_notice_ms: 0,
            gpu_count: 0,
            kernel_major: 6,
            kernel_minor: 12,
            page_size_bytes: 4096,
            user_va_bits: 47,
            warden_build_digest: [0x22; 32],
            gpu_classes: Vec::new(),
        },
    }
}

fn spawn_single_node(state_dir: &Path) -> Arc<MembershipNode> {
    let bound = MembershipNode::bind_ephemeral().expect("bind ephemeral raft listener");
    let cluster = ClusterConfig::voters_only(vec![(1, bound.addr)]);
    let raft_cfg = RaftConfig::new(
        1,
        cluster,
        WalDurability::InMemory,
        Some(state_dir.to_path_buf()),
    );
    let node = Arc::new(
        MembershipNode::spawn(MembershipConfig::default(), raft_cfg, Some(bound))
            .expect("spawn single-node membership"),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !node.is_leader() {
        assert!(
            Instant::now() < deadline,
            "single-node membership did not elect leader in time"
        );
        thread::sleep(Duration::from_millis(10));
    }
    node
}

fn wait_for_addr_file(path: &Path, timeout: Duration) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(contents) = fs::read_to_string(path) {
            let trimmed = contents.trim();
            if !trimmed.is_empty() {
                return trimmed
                    .parse::<SocketAddr>()
                    .unwrap_or_else(|e| panic!("invalid addr file '{trimmed}': {e}"));
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for addr file {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn server_leaf_der_via_connector(addr: SocketAddr, connector: &MembershipMtlsConnector) -> Vec<u8> {
    let (stream, _peer) = connector
        .connect_with_server_name(addr, DEFAULT_MEMBERSHIP_TLS_SERVER_NAME)
        .expect("mTLS probe handshake");
    let (conn, _tcp) = stream.into_inner();
    conn.peer_certificates()
        .expect("peer certificates present")
        .first()
        .expect("non-empty peer cert chain")
        .as_ref()
        .to_vec()
}

// ============================================================================
// 1. In-Process MembershipServer::bind_with_mtls + MembershipClient::connect_with_mtls
// ============================================================================

#[test]
fn in_process_mtls_server_client_full_rpc_rejections_and_hot_reload() {
    let tmp = TempDir::new("inproc");
    let now = now_unix_secs();
    let trust_domain = "rvisor.internal";
    let region = "us-east-1";
    let auth = bootstrap_authority(trust_domain, now);
    let bundle = auth.trust_bundle_store().current();

    // Write initial server PEM bundle to disk and load via PemSvidReloader.
    let server_paths = SvidPemPaths::new(
        tmp.path().join("server-cert.pem"),
        tmp.path().join("server-key.pem"),
        tmp.path().join("trust-bundle.pem"),
        trust_domain,
    );
    let server_id =
        SvidId::from_role(trust_domain, &SvidRole::membership(region, "mem-1")).unwrap();
    let leaf1 = auth.issue_leaf(&server_id, now - 60, 3600).unwrap();
    write_svid_pem_files(&server_paths, &leaf1, &bundle).unwrap();

    let loaded = load_svid_from_pem_files(&server_paths).unwrap();
    let reloader = PemSvidReloader::from_loaded(server_paths.clone(), &loaded)
        .with_expected_role(SvidRoleKind::Membership);

    let node = spawn_single_node(&tmp.path().join("raft"));
    let mtls_cfg = MembershipMtlsConfig::from_rotating_stores(
        trust_domain,
        region,
        Arc::clone(&loaded.resolver),
        loaded.trust_bundle.clone(),
    );
    let server = MembershipServer::bind_with_mtls(
        "127.0.0.1:0".parse().unwrap(),
        Arc::clone(&node),
        MembershipServerConfig::default(),
        mtls_cfg,
    )
    .expect("bind mTLS MembershipServer");
    let addr = server.local_addr();

    // Authorized Worker client connector.
    let worker_id = SvidId::from_role(trust_domain, &SvidRole::worker(region, "w-1")).unwrap();
    let worker_leaf = auth.issue_leaf(&worker_id, now - 60, 3600).unwrap();
    let worker_connector = MembershipMtlsConnector::from_rotating_stores(
        trust_domain,
        region,
        Arc::new(RotatingSvidStore::new(&worker_leaf).unwrap()),
        auth.trust_bundle_store(),
    )
    .unwrap();

    // Authorized Scheduler client connector (for subscribe_events).
    let sched_id = SvidId::from_role(trust_domain, &SvidRole::scheduler(region, "s-1")).unwrap();
    let sched_leaf = auth.issue_leaf(&sched_id, now - 60, 3600).unwrap();
    let sched_connector = MembershipMtlsConnector::from_rotating_stores(
        trust_domain,
        region,
        Arc::new(RotatingSvidStore::new(&sched_leaf).unwrap()),
        auth.trust_bundle_store(),
    )
    .unwrap();

    // Subscribe to events over mTLS before worker joins.
    let sched_client = MembershipClient::connect_with_mtls(
        addr,
        Duration::from_secs(5),
        &sched_connector,
        DEFAULT_MEMBERSHIP_TLS_SERVER_NAME,
    )
    .expect("scheduler mTLS connect");
    let mut event_stream = sched_client
        .subscribe_events(false)
        .expect("subscribe_events over mTLS");

    // Full RPC lifecycle over mTLS 1.3: ping, join, list_workers, renew_lease, cordon, uncordon, drain.
    let mut client = MembershipClient::connect_with_mtls(
        addr,
        Duration::from_secs(5),
        &worker_connector,
        DEFAULT_MEMBERSHIP_TLS_SERVER_NAME,
    )
    .expect("worker mTLS connect");

    let pong = client.ping().expect("ping over mTLS");
    assert!(pong.is_leader);
    assert_eq!(pong.node_id, 1);

    let join_out = client
        .join_with_locality(
            sample_join_request("i-worker-mtls-1", "10.0.1.10:9100"),
            Locality::new(region, "us-east-1a", "vpc-1"),
        )
        .expect("join over mTLS");
    let wid = join_out.record.worker_id;
    let lease_term = join_out.record.lease_term;

    // Verify subscriber received WorkerJoined over mTLS!
    let ev = event_stream
        .recv_timeout(Duration::from_secs(5))
        .expect("receive WorkerJoined over mTLS");
    assert!(
        matches!(ev, MembershipEvent::WorkerJoined(ref rec) if rec.worker_id == wid),
        "expected WorkerJoined for {wid}, got {ev:?}"
    );
    event_stream.close();

    let workers = client.list_workers(false).expect("list_workers over mTLS");
    assert_eq!(workers.len(), 1);
    assert_eq!(workers[0].worker_id, wid);

    let renew_out = client
        .renew_lease(wid, lease_term, false, 0)
        .expect("renew_lease over mTLS");
    assert_eq!(renew_out.worker_id, wid);
    assert_eq!(renew_out.lease_term, lease_term);

    let cordoned = client
        .mark_cordoned(wid, lease_term)
        .expect("mark_cordoned over mTLS");
    assert_eq!(cordoned.status, WorkerStatus::Cordoned);

    let uncordoned = client
        .uncordon_worker(wid, lease_term)
        .expect("uncordon_worker over mTLS");
    assert_eq!(uncordoned.status, WorkerStatus::Active);

    let draining = client
        .mark_draining(wid, lease_term, 120_000)
        .expect("mark_draining over mTLS");
    assert_eq!(
        draining.status,
        WorkerStatus::Draining {
            drain_until_ms: 120_000
        }
    );

    // Plaintext client is rejected cleanly without disturbing the server.
    let mut plain =
        MembershipClient::connect_timeout(addr, Duration::from_secs(2)).expect("raw TCP connects");
    assert!(
        plain.ping().is_err(),
        "plaintext RVMB RPC must be rejected by mTLS server"
    );

    // Unauthorized role (Edge) is rejected cleanly.
    let edge_id = SvidId::from_role(trust_domain, &SvidRole::edge(region, "edge-1")).unwrap();
    let edge_leaf = auth.issue_leaf(&edge_id, now - 60, 3600).unwrap();
    let edge_connector = MembershipMtlsConnector::new(
        trust_domain,
        region,
        Arc::new(RotatingSvidStore::new(&edge_leaf).unwrap()),
        auth.trust_bundle_store(),
    )
    .unwrap();
    let edge_attempt = MembershipClient::connect_with_mtls(
        addr,
        Duration::from_secs(2),
        &edge_connector,
        DEFAULT_MEMBERSHIP_TLS_SERVER_NAME,
    )
    .and_then(|mut c| c.ping());
    assert!(
        edge_attempt.is_err(),
        "unauthorized Edge SVID must be rejected"
    );

    // Wrong region (eu-west-1) is rejected cleanly.
    let wrong_region_id =
        SvidId::from_role(trust_domain, &SvidRole::worker("eu-west-1", "w-eu")).unwrap();
    let wrong_region_leaf = auth.issue_leaf(&wrong_region_id, now - 60, 3600).unwrap();
    let wrong_region_connector = MembershipMtlsConnector::new(
        trust_domain,
        region,
        Arc::new(RotatingSvidStore::new(&wrong_region_leaf).unwrap()),
        auth.trust_bundle_store(),
    )
    .unwrap();
    let wrong_region_attempt = MembershipClient::connect_with_mtls(
        addr,
        Duration::from_secs(2),
        &wrong_region_connector,
        DEFAULT_MEMBERSHIP_TLS_SERVER_NAME,
    )
    .and_then(|mut c| c.ping());
    assert!(
        wrong_region_attempt.is_err(),
        "wrong-region SVID must be rejected"
    );

    // Verify server leaf #1 DER before rotation.
    let der1 = server_leaf_der_via_connector(addr, &worker_connector);
    assert_eq!(der1, leaf1.cert_chain_der[0].as_ref());

    // Live PemSvidReloader::reload_now() leaf rotation!
    let leaf2 = auth.issue_leaf(&server_id, now - 30, 7200).unwrap();
    assert_ne!(
        leaf1.cert_chain_der[0].as_ref(),
        leaf2.cert_chain_der[0].as_ref(),
        "rotated leaf must have distinct certificate DER/serial"
    );
    write_svid_pem_files(&server_paths, &leaf2, &bundle).unwrap();
    reloader.reload_now().expect("reload rotated leaf SVID");
    assert_eq!(reloader.reloads_succeeded(), 1);

    // Fresh handshake presents rotated leaf #2, and RPC continues succeeding.
    let der2 = server_leaf_der_via_connector(addr, &worker_connector);
    assert_eq!(der2, leaf2.cert_chain_der[0].as_ref());

    let mut fresh_client = MembershipClient::connect_with_mtls(
        addr,
        Duration::from_secs(5),
        &worker_connector,
        DEFAULT_MEMBERSHIP_TLS_SERVER_NAME,
    )
    .expect("post-rotation mTLS connect");
    let listed = fresh_client
        .list_workers(false)
        .expect("post-rotation list_workers");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].worker_id, wid);

    server.shutdown();
    node.shutdown();
}

// ============================================================================
// 2. Black-Box rvisor-infra-membership Binary + mTLS + SIGHUP Hot Rotation
// ============================================================================

#[test]
fn binary_mtls_rpc_plaintext_rejection_and_sighup_rotation() {
    let tmp = TempDir::new("bin");
    let now = now_unix_secs();
    let trust_domain = "rvisor.internal";
    let region = "us-west-2";
    let auth = bootstrap_authority(trust_domain, now);
    let bundle = auth.trust_bundle_store().current();

    let server_paths = SvidPemPaths::new(
        tmp.path().join("mem-cert.pem"),
        tmp.path().join("mem-key.pem"),
        tmp.path().join("bundle.pem"),
        trust_domain,
    );
    let server_id =
        SvidId::from_role(trust_domain, &SvidRole::membership(region, "mem-bin-1")).unwrap();
    let leaf1 = auth.issue_leaf(&server_id, now - 60, 3600).unwrap();
    write_svid_pem_files(&server_paths, &leaf1, &bundle).unwrap();

    let state_dir = tmp.path().join("state");
    let addr_file = tmp.path().join("membership.addr");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-membership"));
    cmd.args([
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        state_dir.to_str().unwrap(),
        "--addr-file",
        addr_file.to_str().unwrap(),
        "--tls-cert",
        server_paths.cert_chain.to_str().unwrap(),
        "--tls-key",
        server_paths.private_key.to_str().unwrap(),
        "--tls-trust-bundle",
        server_paths.trust_bundle.to_str().unwrap(),
        "--tls-trust-domain",
        trust_domain,
        "--tls-region",
        region,
    ])
    .stdout(Stdio::null())
    .stderr(Stdio::null());

    let child = ChildGuard::spawn(cmd);
    let addr = wait_for_addr_file(&addr_file, Duration::from_secs(10));

    // Worker client connector.
    let worker_id = SvidId::from_role(trust_domain, &SvidRole::worker(region, "w-bin-1")).unwrap();
    let worker_leaf = auth.issue_leaf(&worker_id, now - 60, 3600).unwrap();
    let worker_connector = MembershipMtlsConnector::from_rotating_stores(
        trust_domain,
        region,
        Arc::new(RotatingSvidStore::new(&worker_leaf).unwrap()),
        auth.trust_bundle_store(),
    )
    .unwrap();

    // Wait for single-node Raft leader election via mTLS ping.
    let leader_deadline = Instant::now() + Duration::from_secs(10);
    let mut client = loop {
        let mut c = MembershipClient::connect_with_mtls(
            addr,
            Duration::from_secs(5),
            &worker_connector,
            DEFAULT_MEMBERSHIP_TLS_SERVER_NAME,
        )
        .expect("mTLS connect to binary");
        let pong = c.ping().expect("mTLS ping to binary");
        if pong.is_leader {
            break c;
        }
        assert!(
            Instant::now() < leader_deadline,
            "binary membership node did not become leader"
        );
        thread::sleep(Duration::from_millis(25));
    };

    // Initial list_workers is empty, then join succeeds.
    assert!(client.list_workers(false).unwrap().is_empty());
    let joined = client
        .join(sample_join_request("i-bin-worker-1", "10.0.2.10:9100"))
        .expect("join against mTLS binary");
    let listed = client.list_workers(false).expect("list_workers after join");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].worker_id, joined.record.worker_id);

    // Plaintext client fails cleanly against mTLS binary.
    let mut plain =
        MembershipClient::connect_timeout(addr, Duration::from_secs(2)).expect("raw TCP connect");
    assert!(
        plain.ping().is_err(),
        "plaintext client must fail against mTLS binary"
    );

    // Verify initial leaf #1 presented by binary.
    let observed_der1 = server_leaf_der_via_connector(addr, &worker_connector);
    assert_eq!(observed_der1, leaf1.cert_chain_der[0].as_ref());

    // On Unix: rotate leaf #2 on disk, send SIGHUP to child PID, verify new leaf serial presented.
    #[cfg(unix)]
    {
        let leaf2 = auth.issue_leaf(&server_id, now - 30, 7200).unwrap();
        assert_ne!(
            leaf1.cert_chain_der[0].as_ref(),
            leaf2.cert_chain_der[0].as_ref()
        );
        write_svid_pem_files(&server_paths, &leaf2, &bundle).unwrap();

        let status = Command::new("kill")
            .args(["-HUP", &child.pid().to_string()])
            .status()
            .expect("send SIGHUP to child PID");
        assert!(status.success(), "kill -HUP failed: {status}");

        let rotate_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let observed = server_leaf_der_via_connector(addr, &worker_connector);
            if observed == leaf2.cert_chain_der[0].as_ref() {
                break;
            }
            assert!(
                Instant::now() < rotate_deadline,
                "binary did not present rotated leaf #2 after SIGHUP"
            );
            thread::sleep(Duration::from_millis(25));
        }

        // Subsequent mTLS RPC continues working seamlessly after SIGHUP rotation.
        let mut post_client = MembershipClient::connect_with_mtls(
            addr,
            Duration::from_secs(5),
            &worker_connector,
            DEFAULT_MEMBERSHIP_TLS_SERVER_NAME,
        )
        .expect("post-SIGHUP mTLS connect");
        let workers = post_client
            .list_workers(false)
            .expect("post-SIGHUP list_workers");
        assert_eq!(workers.len(), 1);
        assert_eq!(workers[0].worker_id, joined.record.worker_id);
    }

    drop(child);
}

// ============================================================================
// 3. Binary Fail-Closed Validation (Partial TLS Flags & Wrong Leaf Role)
// ============================================================================

#[test]
fn binary_fails_closed_on_partial_tls_flags_and_wrong_leaf_role() {
    let tmp = TempDir::new("failclosed");

    // Case 1: Partial --tls-* flags must exit non-zero.
    let partial_out = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-membership"))
        .args([
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            tmp.path().join("s1").to_str().unwrap(),
            "--tls-cert",
            tmp.path().join("missing.pem").to_str().unwrap(),
        ])
        .output()
        .expect("run binary with partial TLS flags");
    assert!(
        !partial_out.status.success(),
        "partial --tls-* flags must fail closed"
    );

    // Case 2: Valid PEMs with non-Membership role (Worker) must exit non-zero.
    let now = now_unix_secs();
    let trust_domain = "rvisor.internal";
    let region = "us-east-1";
    let auth = bootstrap_authority(trust_domain, now);
    let wrong_paths = SvidPemPaths::new(
        tmp.path().join("worker-cert.pem"),
        tmp.path().join("worker-key.pem"),
        tmp.path().join("bundle.pem"),
        trust_domain,
    );
    let worker_id = SvidId::from_role(trust_domain, &SvidRole::worker(region, "w-wrong")).unwrap();
    let worker_leaf = auth.issue_leaf(&worker_id, now - 60, 3600).unwrap();
    write_svid_pem_files(
        &wrong_paths,
        &worker_leaf,
        &auth.trust_bundle_store().current(),
    )
    .unwrap();

    let wrong_role_out = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-membership"))
        .args([
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            tmp.path().join("s2").to_str().unwrap(),
            "--tls-cert",
            wrong_paths.cert_chain.to_str().unwrap(),
            "--tls-key",
            wrong_paths.private_key.to_str().unwrap(),
            "--tls-trust-bundle",
            wrong_paths.trust_bundle.to_str().unwrap(),
            "--tls-trust-domain",
            trust_domain,
            "--tls-region",
            region,
        ])
        .output()
        .expect("run binary with wrong leaf role");
    assert!(
        !wrong_role_out.status.success(),
        "non-Membership leaf SVID must fail closed"
    );
}
