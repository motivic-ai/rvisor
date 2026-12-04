#![forbid(unsafe_code)]

//! Black-box multi-process Raft CLI tests for `rvisor-infra-log`:
//! - 3-process plaintext cluster: leader election, `NotLeader` + `leader_rpc` redirect,
//!   `SIGKILL` leader failover, zero-loss/zero-duplicate preservation, and graceful `SIGTERM`.
//! - 3-process mTLS 1.3 cluster: shared `PemSvidReloader` across RPC + Raft peer listeners,
//!   fail-closed plaintext rejection on both ports, live `SIGHUP` leaf rotation, and
//!   `SIGKILL` leader failover under mTLS.
//! - Black-box fail-closed CLI validation for partial/conflicting `--raft-*` flags.

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::DEFAULT_RAFT_TLS_SERVER_NAME;
use rvisor_infra_log::{
    CreateOutcome, DEFAULT_LOG_TLS_SERVER_NAME, JobState, LogClient, LogMtlsConnector,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, LeafSvid,
    ParsedCert, RotatingSvidStore, SvidId, SvidPemPaths, SvidRole, TwoLoopAuthority, now_unix_secs,
    write_svid_pem_files,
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

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn id(&self) -> u32 {
        self.0.as_ref().expect("child still alive").id()
    }

    fn kill_and_wait(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn is_alive(&self) -> bool {
        self.0.is_some()
    }

    #[cfg(unix)]
    fn wait_exit_after_sigterm(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let mut child = self.0.take().expect("child still alive");
        let status = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .expect("send SIGTERM to child");
        assert!(status.success(), "kill -TERM failed: {status}");

        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(exit) = child.try_wait().expect("try_wait") {
                return exit;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!("child did not exit within {timeout:?} after SIGTERM");
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

fn reserve_distinct_loopback_addrs(count: usize) -> Vec<SocketAddr> {
    let listeners: Vec<TcpListener> = (0..count)
        .map(|_| TcpListener::bind("127.0.0.1:0").expect("bind ephemeral loopback port"))
        .collect();
    listeners
        .iter()
        .map(|l| l.local_addr().expect("local_addr"))
        .collect()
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
        thread::sleep(Duration::from_millis(15));
    }
    panic!(
        "timed out waiting for addr file {} to contain a SocketAddr",
        path.display()
    );
}

fn make_create(seed: u8) -> JobCreateRequest {
    let mut req_id: RequestId = [0u8; 16];
    req_id[0] = seed;
    req_id[15] = seed.wrapping_mul(37).wrapping_add(1);
    JobCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 42,
        request_id: req_id,
        manifest_digest: [0x11; 32],
        spec_digest: [0x22; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        deadline_unix_ms: 1_900_000_000_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 7,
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

fn parse_leader_rpc_hint(err_msg: &str) -> Option<SocketAddr> {
    let (_, rest) = err_msg.split_once("leader_rpc=")?;
    let addr_str = rest.split([')', ',', ' ']).next()?;
    addr_str.parse::<SocketAddr>().ok()
}

fn connect_client(
    addr: SocketAddr,
    mtls: Option<&LogMtlsConnector>,
) -> Result<LogClient, rvisor_infra_log::rpc::RpcError> {
    match mtls {
        Some(conn) => LogClient::connect_with_mtls(
            addr,
            Duration::from_secs(2),
            conn,
            DEFAULT_LOG_TLS_SERVER_NAME,
        ),
        None => LogClient::connect(addr, Duration::from_secs(2)),
    }
}

/// Submit a create request to the cluster, starting from `preferred_idx`, following
/// `NotLeader` + `leader_rpc=<addr>` redirects until committed.
///
/// Returns `(leader_idx, outcome, saw_redirect_hint)`.
fn submit_create_following_leader(
    rpc_addrs: &[SocketAddr],
    alive: &[bool],
    mtls: Option<&LogMtlsConnector>,
    start_idx: usize,
    req: JobCreateRequest,
    timeout: Duration,
) -> (usize, CreateOutcome, bool) {
    let deadline = Instant::now() + timeout;
    let mut target_idx = start_idx % rpc_addrs.len();
    let mut saw_redirect_hint = false;

    while Instant::now() < deadline {
        if !alive[target_idx] {
            target_idx = (target_idx + 1) % rpc_addrs.len();
            continue;
        }
        if let Ok(mut client) = connect_client(rpc_addrs[target_idx], mtls) {
            match client.append_create(None, req, 1_700_000_000_000) {
                Ok(Ok(outcome)) => return (target_idx, outcome, saw_redirect_hint),
                Ok(Err(err_msg)) if err_msg.contains("not leader") => {
                    if let Some(hint_addr) = parse_leader_rpc_hint(&err_msg)
                        && let Some(hint_idx) = rpc_addrs.iter().position(|a| *a == hint_addr)
                    {
                        saw_redirect_hint = true;
                        target_idx = hint_idx;
                        continue;
                    }
                }
                Ok(Err(_)) | Err(_) => {}
            }
        }
        target_idx = (target_idx + 1) % rpc_addrs.len();
        thread::sleep(Duration::from_millis(40));
    }
    panic!("timed out submitting create to Raft cluster within {timeout:?}");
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

fn peer_leaf_serial_with_sni(
    connector: &LogMtlsConnector,
    addr: SocketAddr,
    server_name: &str,
) -> Vec<u8> {
    let (stream, _peer) = connector
        .connect_with_server_name(addr, server_name)
        .expect("connect mTLS to inspect server leaf serial");
    let (conn, _tcp) = stream.into_inner();
    let certs = conn
        .peer_certificates()
        .expect("peer certificates present after mTLS handshake");
    ParsedCert::from_der(certs[0].as_ref())
        .expect("parse peer leaf DER")
        .serial
}

fn peer_leaf_serial(connector: &LogMtlsConnector, addr: SocketAddr) -> Vec<u8> {
    peer_leaf_serial_with_sni(connector, addr, DEFAULT_LOG_TLS_SERVER_NAME)
}

#[test]
fn cli_raft_three_process_leader_kill_failover() {
    let tmp = TempDir::new("rvisor-log-cli-raft-plain");
    let ports = reserve_distinct_loopback_addrs(6);
    let raft_addrs = [ports[0], ports[1], ports[2]];
    let rpc_addrs = [ports[3], ports[4], ports[5]];

    let peer_args: Vec<String> = (0..3)
        .map(|i| format!("{}={}={}", i + 1, raft_addrs[i], rpc_addrs[i]))
        .collect();

    let mut children = Vec::with_capacity(3);
    let mut rpc_addr_files = Vec::with_capacity(3);
    let mut raft_addr_files = Vec::with_capacity(3);

    for i in 0..3 {
        let state_dir = tmp.path().join(format!("node-{}", i + 1));
        let rpc_addr_file = tmp.path().join(format!("node-{}.rpc.addr", i + 1));
        let raft_addr_file = tmp.path().join(format!("node-{}.raft.addr", i + 1));

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-log"));
        cmd.args([
            "--listen",
            &rpc_addrs[i].to_string(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--addr-file",
            rpc_addr_file.to_str().unwrap(),
            "--shard-id",
            "2",
            "--sync-mode",
            "buffered",
            "--raft-node-id",
            &(i + 1).to_string(),
            "--raft-listen",
            &raft_addrs[i].to_string(),
            "--raft-addr-file",
            raft_addr_file.to_str().unwrap(),
        ]);
        for p in &peer_args {
            cmd.args(["--raft-peer", p]);
        }
        let child = cmd
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn rvisor-infra-log Raft node");
        children.push(ChildGuard::new(child));
        rpc_addr_files.push(rpc_addr_file);
        raft_addr_files.push(raft_addr_file);
    }

    for i in 0..3 {
        assert_eq!(
            wait_for_addr_file(&rpc_addr_files[i], Duration::from_secs(5)),
            rpc_addrs[i]
        );
        assert_eq!(
            wait_for_addr_file(&raft_addr_files[i], Duration::from_secs(5)),
            raft_addrs[i]
        );
    }

    let mut alive = [true, true, true];
    let mut committed_jobs: Vec<(JobCreateRequest, JobId)> = Vec::new();

    // Commit 5 jobs before leader kill.
    let (leader_idx, first_out, _) = submit_create_following_leader(
        &rpc_addrs,
        &alive,
        None,
        0,
        make_create(1),
        Duration::from_secs(10),
    );
    assert!(!first_out.deduplicated);
    assert_eq!(first_out.job_id.shard, 2);
    committed_jobs.push((make_create(1), first_out.job_id));

    // Explicitly hit a follower to verify `not leader` + `leader_rpc=` redirect hint!
    let follower_idx = (leader_idx + 1) % 3;
    let (redirected_leader, second_out, saw_hint) = submit_create_following_leader(
        &rpc_addrs,
        &alive,
        None,
        follower_idx,
        make_create(2),
        Duration::from_secs(10),
    );
    assert!(
        saw_hint,
        "follower must return a NotLeader error containing leader_rpc=<addr>"
    );
    assert_eq!(redirected_leader, leader_idx);
    assert!(!second_out.deduplicated);
    committed_jobs.push((make_create(2), second_out.job_id));

    for seed in 3..=5u8 {
        let req = make_create(seed);
        let (_, out, _) = submit_create_following_leader(
            &rpc_addrs,
            &alive,
            None,
            leader_idx,
            req,
            Duration::from_secs(10),
        );
        assert!(!out.deduplicated);
        committed_jobs.push((req, out.job_id));
    }

    // Verify term on leader before kill, and verify that linearizable read RPCs
    // sent to a follower return NotLeader + leader_rpc rather than stale/empty data.
    let mut leader_client =
        LogClient::connect(rpc_addrs[leader_idx], Duration::from_secs(2)).expect("connect leader");
    let (shard_id, term_before_kill, _) = leader_client.ping().expect("ping leader");
    assert_eq!(shard_id, 2);
    assert!(term_before_kill >= LeaderTerm(1));
    let expected_hint = format!("leader_rpc={}", rpc_addrs[leader_idx]);
    let mut follower_client = LogClient::connect(rpc_addrs[follower_idx], Duration::from_secs(2))
        .expect("connect follower");
    let assert_not_leader = |op: &str, res: Result<(), rvisor_infra_log::rpc::RpcError>| {
        let err = res
            .expect_err(&format!(
                "{op} on follower must return an error, never a fabricated reply"
            ))
            .to_string();
        assert!(
            err.contains("not leader"),
            "{op} on follower must report not leader, got: {err}"
        );
        assert!(
            err.contains(&expected_hint),
            "{op} on follower must include {expected_hint}, got: {err}"
        );
    };
    assert_not_leader(
        "query_job",
        follower_client.query_job(first_out.job_id).map(|_| ()),
    );
    assert_not_leader("list_jobs", follower_client.list_jobs().map(|_| ()));
    assert_not_leader(
        "live_job_roots",
        follower_client.live_job_roots().map(|_| ()),
    );
    assert_not_leader(
        "manifest_owned",
        follower_client.manifest_owned(42, [0x11; 32]).map(|_| ()),
    );
    assert_not_leader(
        "poll_pending_creates",
        follower_client.poll_pending_creates(0, 50).map(|_| ()),
    );
    assert_not_leader(
        "wait_ready",
        follower_client.wait_ready(first_out.job_id, 50).map(|_| ()),
    );
    drop(follower_client);
    drop(leader_client);

    // SIGKILL the current leader process!
    children[leader_idx].kill_and_wait();
    alive[leader_idx] = false;

    // Submit 5 more jobs after failover; surviving 2-node quorum must elect a new leader.
    let mut new_leader_idx = None;
    for seed in 6..=10u8 {
        let req = make_create(seed);
        let start = (leader_idx + 1) % 3;
        let (elected_idx, out, _) = submit_create_following_leader(
            &rpc_addrs,
            &alive,
            None,
            start,
            req,
            Duration::from_secs(15),
        );
        assert_ne!(elected_idx, leader_idx, "killed leader cannot serve writes");
        assert!(!out.deduplicated);
        assert_eq!(out.job_id.shard, 2);
        new_leader_idx = Some(elected_idx);
        committed_jobs.push((req, out.job_id));
    }
    let new_leader_idx = new_leader_idx.expect("new leader elected");

    let mut new_leader_client =
        LogClient::connect(rpc_addrs[new_leader_idx], Duration::from_secs(2))
            .expect("connect new leader");
    let (new_shard, term_after_kill, _) = new_leader_client.ping().expect("ping new leader");
    assert_eq!(new_shard, 2);
    assert!(
        term_after_kill > term_before_kill,
        "new leader term ({term_after_kill:?}) must exceed killed leader term ({term_before_kill:?})"
    );

    // Verify zero loss & zero duplicates across all 10 jobs!
    let mut seen_ids = HashSet::new();
    for (req, expected_id) in &committed_jobs {
        assert!(
            seen_ids.insert(*expected_id),
            "duplicate JobId allocated: {expected_id:?}"
        );
        let q = new_leader_client
            .query_job(*expected_id)
            .expect("query_job on new leader");
        assert!(q.found, "job {expected_id:?} lost after leader kill");
        assert_eq!(q.state, JobState::Pending);
        assert_eq!(
            q.create_request.expect("create_request").request_id,
            req.request_id
        );
    }

    // Re-submitting an earlier RequestId from before the leader kill must deduplicate identically.
    let (orig_req, orig_id) = committed_jobs[0];
    let dedup = new_leader_client
        .append_create(None, orig_req, 1_700_000_000_000)
        .expect("dedup rpc")
        .expect("dedup committed");
    assert!(dedup.deduplicated, "retry must be deduplicated");
    assert_eq!(dedup.job_id, orig_id);

    let all_jobs = new_leader_client.list_jobs().expect("list_jobs");
    assert_eq!(all_jobs.len(), 10);
    drop(new_leader_client);

    // Graceful SIGTERM shutdown on surviving nodes.
    #[cfg(unix)]
    for child in &mut children {
        if child.is_alive() {
            let status = child.wait_exit_after_sigterm(Duration::from_secs(5));
            assert!(
                status.success(),
                "surviving Raft node must exit 0 on SIGTERM, got {status}"
            );
        }
    }
}

#[test]
fn cli_raft_three_process_mtls_rotation_and_leader_kill() {
    let tmp = TempDir::new("rvisor-log-cli-raft-mtls");
    let now = now_unix_secs();
    let auth = bootstrap_authority(now);
    let bundle_store = auth.trust_bundle_store();
    let bundle = bundle_store.current();

    let ports = reserve_distinct_loopback_addrs(6);
    let raft_addrs = [ports[0], ports[1], ports[2]];
    let rpc_addrs = [ports[3], ports[4], ports[5]];
    let peer_args: Vec<String> = (0..3)
        .map(|i| format!("{}={}={}", i + 1, raft_addrs[i], rpc_addrs[i]))
        .collect();

    let mut pem_paths = Vec::with_capacity(3);
    let mut initial_serials = Vec::with_capacity(3);
    let mut children = Vec::with_capacity(3);
    let mut rpc_addr_files = Vec::with_capacity(3);

    for i in 0..3 {
        let node_id = i + 1;
        let paths = SvidPemPaths::new(
            tmp.path().join(format!("node-{node_id}.crt")),
            tmp.path().join(format!("node-{node_id}.key")),
            tmp.path().join(format!("bundle-{node_id}.pem")),
            TRUST_DOMAIN,
        );
        // Shard 5 -> default `--tls-shard` is `shard-5`.
        let leaf = issue_leaf(
            &auth,
            &SvidRole::log(REGION, "shard-5", format!("node-{node_id}")),
            now,
        );
        initial_serials.push(leaf_serial(&leaf));
        write_svid_pem_files(&paths, &leaf, &bundle).expect("write node PEMs");

        let state_dir = tmp.path().join(format!("state-{node_id}"));
        let rpc_addr_file = tmp.path().join(format!("node-{node_id}.rpc.addr"));

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-log"));
        cmd.args([
            "--listen",
            &rpc_addrs[i].to_string(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--addr-file",
            rpc_addr_file.to_str().unwrap(),
            "--shard-id",
            "5",
            "--sync-mode",
            "buffered",
            "--raft-node-id",
            &node_id.to_string(),
            "--raft-listen",
            &raft_addrs[i].to_string(),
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
        ]);
        for p in &peer_args {
            cmd.args(["--raft-peer", p]);
        }
        let child = cmd
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn mTLS Raft node");
        children.push(ChildGuard::new(child));
        pem_paths.push(paths);
        rpc_addr_files.push(rpc_addr_file);
    }

    for i in 0..3 {
        assert_eq!(
            wait_for_addr_file(&rpc_addr_files[i], Duration::from_secs(5)),
            rpc_addrs[i]
        );
    }

    // Fail-closed: plaintext RPC client must fail against mTLS RPC port.
    if let Ok(mut plain_rpc) = LogClient::connect(rpc_addrs[0], Duration::from_secs(1)) {
        assert!(
            plain_rpc.ping().is_err(),
            "plaintext RPC client must fail against mTLS Raft log server"
        );
    }

    // Fail-closed: plaintext RVRF frame must fail against mTLS Raft port.
    let probe_frame = rvisor_infra_log::raft::RaftRpc::PreVote {
        next_term: LeaderTerm(1),
        candidate_id: 99,
        last_log_index: 0,
        last_log_term: LeaderTerm(0),
    }
    .encode_frame()
    .expect("encode RVRF probe frame");
    if let Ok(mut plain_raft) = TcpStream::connect_timeout(&raft_addrs[0], Duration::from_secs(1)) {
        let _ = plain_raft.set_read_timeout(Some(Duration::from_millis(500)));
        let _ = plain_raft.set_write_timeout(Some(Duration::from_millis(500)));
        let _ = plain_raft.write_all(&probe_frame);
        let mut reply = [0u8; 4];
        let res = plain_raft.read_exact(&mut reply);
        assert!(
            res.is_err() || &reply != b"RVRF",
            "plaintext RVRF frame against mTLS Raft port must fail closed"
        );
    }

    let api_leaf = issue_leaf(&auth, &SvidRole::api(REGION, "api-1"), now);
    let api_resolver = Arc::new(RotatingSvidStore::new(&api_leaf).expect("api resolver"));
    let api_connector = LogMtlsConnector::from_rotating_stores(
        TRUST_DOMAIN,
        REGION,
        Some("shard-5".into()),
        api_resolver,
        bundle_store.clone(),
    )
    .expect("build API connector");

    // Prove API SVIDs are rejected on the Raft peer port (`LogPeerRole::raft_peers_only()`).
    match api_connector.connect_with_server_name(raft_addrs[0], DEFAULT_RAFT_TLS_SERVER_NAME) {
        Err(_) => {}
        Ok((mut stream, _)) => {
            let _ = stream
                .get_ref()
                .set_read_timeout(Some(Duration::from_millis(500)));
            let _ = stream
                .get_ref()
                .set_write_timeout(Some(Duration::from_millis(500)));
            let _ = stream.write_all(&probe_frame);
            let mut reply = [0u8; 4];
            let res = stream.read_exact(&mut reply);
            assert!(
                res.is_err(),
                "API SVID must be rejected by Raft peer listener, but read succeeded: {reply:?}"
            );
        }
    }

    // A same-shard Log peer connector to verify the Raft peer listener's leaf SVID directly.
    let probe_log_leaf = issue_leaf(&auth, &SvidRole::log(REGION, "shard-5", "probe-0"), now);
    let probe_log_resolver =
        Arc::new(RotatingSvidStore::new(&probe_log_leaf).expect("probe log resolver"));
    let raft_probe_connector = LogMtlsConnector::from_rotating_stores(
        TRUST_DOMAIN,
        REGION,
        Some("shard-5".into()),
        probe_log_resolver,
        bundle_store,
    )
    .expect("build Raft peer probe connector");

    for i in 0..3 {
        assert_eq!(
            peer_leaf_serial(&api_connector, rpc_addrs[i]),
            initial_serials[i]
        );
        assert_eq!(
            peer_leaf_serial_with_sni(
                &raft_probe_connector,
                raft_addrs[i],
                DEFAULT_RAFT_TLS_SERVER_NAME
            ),
            initial_serials[i]
        );
    }

    let mut alive = [true, true, true];
    let mut committed: Vec<(JobCreateRequest, JobId)> = Vec::new();

    // Commit 3 jobs over mTLS Raft + mTLS RPC.
    let mut leader_idx = 0;
    for seed in 1..=3u8 {
        let req = make_create(seed);
        let (elected, out, _) = submit_create_following_leader(
            &rpc_addrs,
            &alive,
            Some(&api_connector),
            0,
            req,
            Duration::from_secs(10),
        );
        leader_idx = elected;
        assert!(!out.deduplicated);
        assert_eq!(out.job_id.shard, 5);
        committed.push((req, out.job_id));
    }

    // Rotate leaf SVIDs on all 3 nodes via SIGHUP (shared PemSvidReloader -> RPC + Raft).
    #[cfg(unix)]
    {
        let mut rotated_serials = Vec::with_capacity(3);
        for i in 0..3 {
            let node_id = i + 1;
            let next_leaf = issue_leaf(
                &auth,
                &SvidRole::log(REGION, "shard-5", format!("node-{node_id}")),
                now,
            );
            let next_serial = leaf_serial(&next_leaf);
            assert_ne!(next_serial, initial_serials[i]);
            write_svid_pem_files(&pem_paths[i], &next_leaf, &bundle).expect("write rotated PEMs");
            rotated_serials.push(next_serial);

            let status = Command::new("kill")
                .args(["-HUP", &children[i].id().to_string()])
                .status()
                .expect("send SIGHUP");
            assert!(status.success(), "kill -HUP failed: {status}");
        }

        for i in 0..3 {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut observed = Vec::new();
            while Instant::now() < deadline {
                observed = peer_leaf_serial(&api_connector, rpc_addrs[i]);
                if observed == rotated_serials[i] {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            assert_eq!(
                observed,
                rotated_serials[i],
                "node {} RPC listener must serve rotated leaf serial after SIGHUP",
                i + 1
            );
            // Verify the Raft peer listener shares the exact same rotated RotatingSvidStore!
            assert_eq!(
                peer_leaf_serial_with_sni(
                    &raft_probe_connector,
                    raft_addrs[i],
                    DEFAULT_RAFT_TLS_SERVER_NAME
                ),
                rotated_serials[i],
                "node {} Raft peer listener must serve rotated leaf serial after SIGHUP",
                i + 1
            );
        }

        // Commit 2 more jobs after SIGHUP rotation.
        for seed in 4..=5u8 {
            let req = make_create(seed);
            let (elected, out, _) = submit_create_following_leader(
                &rpc_addrs,
                &alive,
                Some(&api_connector),
                leader_idx,
                req,
                Duration::from_secs(10),
            );
            leader_idx = elected;
            assert!(!out.deduplicated);
            committed.push((req, out.job_id));
        }
    }

    // Kill the current mTLS leader and verify failover + zero loss under mTLS!
    children[leader_idx].kill_and_wait();
    alive[leader_idx] = false;

    let mut new_leader_idx = None;
    for seed in 6..=8u8 {
        let req = make_create(seed);
        let (elected, out, _) = submit_create_following_leader(
            &rpc_addrs,
            &alive,
            Some(&api_connector),
            (leader_idx + 1) % 3,
            req,
            Duration::from_secs(15),
        );
        assert_ne!(elected, leader_idx);
        assert!(!out.deduplicated);
        new_leader_idx = Some(elected);
        committed.push((req, out.job_id));
    }
    let new_leader_idx = new_leader_idx.expect("new mTLS leader elected");

    let mut client = connect_client(rpc_addrs[new_leader_idx], Some(&api_connector))
        .expect("connect to new mTLS leader");
    let mut seen_ids = HashSet::new();
    for (req, expected_id) in &committed {
        assert!(seen_ids.insert(*expected_id));
        let q = client.query_job(*expected_id).expect("query_job");
        assert!(q.found, "job {expected_id:?} lost after mTLS leader kill");
        assert_eq!(
            q.create_request.expect("create_request").request_id,
            req.request_id
        );
    }
    assert_eq!(
        client.list_jobs().expect("list_jobs").len(),
        committed.len()
    );
}

#[test]
fn cli_raft_binary_rejects_partial_and_conflicting_raft_flags() {
    let tmp = TempDir::new("rvisor-log-cli-raft-invalid");
    let state_dir = tmp.path().join("state");

    let partial = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-log"))
        .args([
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--raft-node-id",
            "1",
            "--raft-listen",
            "127.0.0.1:0",
        ])
        .output()
        .expect("run with partial raft flags");
    assert!(!partial.status.success());
    let stderr = String::from_utf8_lossy(&partial.stderr);
    assert!(
        stderr.contains("partial Raft configuration"),
        "unexpected stderr: {stderr}"
    );

    let conflict = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-log"))
        .args([
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--leader-term",
            "9",
            "--raft-node-id",
            "1",
            "--raft-listen",
            "127.0.0.1:0",
            "--raft-peer",
            "1=127.0.0.1:7001",
        ])
        .output()
        .expect("run with conflicting --leader-term");
    assert!(!conflict.status.success());
    let stderr = String::from_utf8_lossy(&conflict.stderr);
    assert!(
        stderr.contains("--leader-term"),
        "unexpected stderr: {stderr}"
    );
}
