#![forbid(unsafe_code)]

//! Multi-process binary integration tests for `rvisor-infra-data` CLI `--tls-*` mTLS 1.3
//! across client-facing `RVDT`, intra-region Raft peer transport, cross-region
//! `--remote-region` links, and zero-downtime `SIGHUP` certificate/trust-bundle rotation.

use std::fs;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rustls::ClientConfig;
use rvisor_infra_data::{
    Consistency, CreateOrOpenReq, DEFAULT_DATA_SVID_SHARD, DEFAULT_TLS_SERVER_NAME, DataClient,
    DataError, ObjectKind,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, LeafSvid,
    MtlsTcpConnector, PeerPolicy, RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TrustBundle,
    TwoLoopAuthority, build_mtls_client_config, now_unix_secs,
};

const BIN: &str = env!("CARGO_BIN_EXE_rvisor-infra-data");
const TRUST_DOMAIN: &str = "rvisor.test";
const REGION_US: &str = "us-west";
const REGION_EU: &str = "eu-west";

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-data-cli-mtls-{label}-{}-{n}",
            std::process::id()
        ));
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

/// RAII child process guard: kills and reaps the tracked child PID on drop.
struct ChildGuard {
    child: Child,
    exit: Option<ExitStatus>,
    stderr_path: PathBuf,
}

impl ChildGuard {
    fn spawn(mut cmd: Command, stderr_path: PathBuf) -> Self {
        let log = fs::File::create(&stderr_path).expect("create stderr log file");
        let child = cmd
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("spawn rvisor-infra-data");
        Self {
            child,
            exit: None,
            stderr_path,
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn try_exited(&mut self) -> Option<ExitStatus> {
        if self.exit.is_none() {
            self.exit = self.child.try_wait().expect("try_wait");
        }
        self.exit
    }

    fn kill_and_wait(&mut self) {
        if self.try_exited().is_none() {
            let _ = self.child.kill();
            self.exit = self.child.wait().ok();
        }
    }

    #[cfg(unix)]
    fn send_sighup(&self) {
        let status = Command::new("kill")
            .arg("-HUP")
            .arg(self.pid().to_string())
            .status()
            .expect("send SIGHUP to tracked child pid");
        assert!(
            status.success(),
            "kill -HUP {} failed: {status}",
            self.pid()
        );
    }

    #[cfg(unix)]
    fn send_sigterm_and_wait(&mut self, timeout: Duration) -> ExitStatus {
        let status = Command::new("kill")
            .arg("-TERM")
            .arg(self.pid().to_string())
            .status()
            .expect("send SIGTERM to tracked child pid");
        assert!(
            status.success(),
            "kill -TERM {} failed: {status}",
            self.pid()
        );
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(exit) = self.try_exited() {
                return exit;
            }
            thread::sleep(Duration::from_millis(15));
        }
        panic!(
            "child {} did not exit within {timeout:?} after SIGTERM;\nstderr:\n{}",
            self.pid(),
            self.stderr_contents()
        );
    }

    fn stderr_contents(&self) -> String {
        fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i < input.len() {
        let b0 = input[i];
        let b1 = if i + 1 < input.len() { input[i + 1] } else { 0 };
        let b2 = if i + 2 < input.len() { input[i + 2] } else { 0 };
        let triple = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if i + 1 < input.len() {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < input.len() {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

fn encode_pem(label: &str, der: &[u8]) -> String {
    let b64 = base64_encode(der);
    let mut pem = format!("-----BEGIN {label}-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(chunk).unwrap());
        pem.push('\n');
    }
    pem.push_str(&format!("-----END {label}-----\n"));
    pem
}

fn atomic_write(path: &Path, contents: &str) {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, contents).expect("write temp file");
    fs::rename(&tmp, path).expect("atomic rename temp file");
}

struct PemFiles {
    cert_path: PathBuf,
    key_path: PathBuf,
    ca_path: PathBuf,
}

fn write_pem_files(dir: &Path, name: &str, leaf: &LeafSvid, bundle: &TrustBundle) -> PemFiles {
    let cert_path = dir.join(format!("{name}.crt.pem"));
    let key_path = dir.join(format!("{name}.key.pem"));
    let ca_path = dir.join(format!("{name}.ca.pem"));

    let mut chain_pem = String::new();
    for cert in &leaf.cert_chain_der {
        chain_pem.push_str(&encode_pem("CERTIFICATE", cert.as_ref()));
    }
    atomic_write(&cert_path, &chain_pem);
    atomic_write(
        &key_path,
        &encode_pem("PRIVATE KEY", &leaf.private_key_pkcs8_der),
    );

    let mut ca_pem = String::new();
    for anchor in bundle.anchors() {
        ca_pem.push_str(&encode_pem("CERTIFICATE", &anchor.raw_der));
    }
    atomic_write(&ca_path, &ca_pem);

    PemFiles {
        cert_path,
        key_path,
        ca_path,
    }
}

fn new_authority(trust_domain: &str) -> TwoLoopAuthority {
    let now = now_unix_secs();
    TwoLoopAuthority::new(
        trust_domain,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap TwoLoopAuthority")
}

fn issue_leaf(authority: &TwoLoopAuthority, role: &SvidRole) -> LeafSvid {
    let now = now_unix_secs();
    let svid_id = SvidId::from_role(authority.trust_domain(), role).expect("SvidId::from_role");
    authority
        .issue_leaf(&svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue_leaf")
}

fn build_client_tls(
    authority: &TwoLoopAuthority,
    role: &SvidRole,
    trust_bundle_override: Option<rvisor_infra_svid::TrustBundleStore>,
) -> Arc<ClientConfig> {
    let leaf = issue_leaf(authority, role);
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).expect("RotatingSvidStore::new"));
    let bundle = trust_bundle_override.unwrap_or_else(|| authority.trust_bundle_store());
    build_mtls_client_config(
        resolver,
        bundle,
        PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, [SvidRoleKind::Log]),
    )
    .expect("build_mtls_client_config")
}

fn wait_addr_file(path: &Path, timeout: Duration, procs: &mut [ChildGuard]) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(s) = fs::read_to_string(path) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.parse::<SocketAddr>().unwrap_or_else(|e| {
                    panic!("invalid addr '{trimmed}' in {}: {e}", path.display())
                });
            }
        }
        for (idx, p) in procs.iter_mut().enumerate() {
            if let Some(status) = p.try_exited() {
                panic!(
                    "child process {idx} exited prematurely ({status}) while waiting for {}:\n{}",
                    path.display(),
                    p.stderr_contents()
                );
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for addr file {}", path.display());
}

fn probe_leaf_der(connector: &MtlsTcpConnector, addr: SocketAddr) -> Result<Vec<u8>, String> {
    let stream = connector
        .connect(addr, DEFAULT_TLS_SERVER_NAME)
        .map_err(|e| format!("{e}"))?;
    let (conn, _sock) = stream.into_inner();
    let leaf = conn
        .peer_certificates()
        .and_then(|c| c.first())
        .ok_or_else(|| "no peer certificate presented".to_owned())?;
    Ok(leaf.as_ref().to_vec())
}

struct RaftClusterProcs {
    procs: Vec<ChildGuard>,
    client_addrs: Vec<SocketAddr>,
    raft_addrs: Vec<SocketAddr>,
    pem_files: Vec<PemFiles>,
}

fn spawn_3node_mtls_raft_cluster(
    dir: &Path,
    authority: &TwoLoopAuthority,
    client_roles_flag: Option<&str>,
) -> RaftClusterProcs {
    let bundle = authority.trust_bundle_store().current();
    let mut pem_files = Vec::with_capacity(3);
    let mut client_addr_files = Vec::with_capacity(3);
    let mut raft_addr_files = Vec::with_capacity(3);

    for id in 1..=3u64 {
        let leaf = issue_leaf(
            authority,
            &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, format!("node-{id}")),
        );
        pem_files.push(write_pem_files(dir, &format!("node-{id}"), &leaf, &bundle));
        client_addr_files.push(dir.join(format!("node-{id}.client.addr")));
        raft_addr_files.push(dir.join(format!("node-{id}.raft.addr")));
    }

    let mut procs = Vec::with_capacity(3);
    for idx in 0..3usize {
        let id = (idx + 1) as u64;
        let state_dir = dir.join(format!("state-{id}"));
        let mut cmd = Command::new(BIN);
        cmd.arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--state-dir")
            .arg(&state_dir)
            .arg("--durability")
            .arg("buffered")
            .arg("--region")
            .arg(REGION_US)
            .arg("--region-id")
            .arg("1")
            .arg("--addr-file")
            .arg(&client_addr_files[idx])
            .arg("--node-id")
            .arg(id.to_string())
            .arg("--raft-listen")
            .arg("127.0.0.1:0")
            .arg("--raft-addr-file")
            .arg(&raft_addr_files[idx])
            .arg("--tls-cert")
            .arg(&pem_files[idx].cert_path)
            .arg("--tls-key")
            .arg(&pem_files[idx].key_path)
            .arg("--tls-trust-bundle")
            .arg(&pem_files[idx].ca_path)
            .arg("--tls-trust-domain")
            .arg(TRUST_DOMAIN);
        if let Some(roles) = client_roles_flag {
            cmd.arg("--tls-client-roles").arg(roles);
        }
        for peer_idx in 0..3usize {
            if peer_idx == idx {
                continue;
            }
            let pid = (peer_idx + 1) as u64;
            cmd.arg("--raft-peer").arg(format!(
                "{pid}=@{},@{}",
                raft_addr_files[peer_idx].display(),
                client_addr_files[peer_idx].display()
            ));
        }
        procs.push(ChildGuard::spawn(
            cmd,
            dir.join(format!("node-{id}.stderr")),
        ));
    }

    let mut client_addrs = Vec::with_capacity(3);
    let mut raft_addrs = Vec::with_capacity(3);
    for idx in 0..3usize {
        raft_addrs.push(wait_addr_file(
            &raft_addr_files[idx],
            Duration::from_secs(20),
            &mut procs,
        ));
        client_addrs.push(wait_addr_file(
            &client_addr_files[idx],
            Duration::from_secs(20),
            &mut procs,
        ));
    }

    RaftClusterProcs {
        procs,
        client_addrs,
        raft_addrs,
        pem_files,
    }
}

/// Find the current leader by trying a `create_or_open` write across alive nodes, following
/// `NotLeader` redirects when hitting a follower. Returns `(leader_index_0based, object_id)`.
fn discover_leader_and_dict(
    addrs: &[SocketAddr],
    alive: &[bool],
    client_tls: &Arc<ClientConfig>,
    namespace: &str,
    name: &str,
    timeout: Duration,
) -> (usize, u64) {
    let deadline = Instant::now() + timeout;
    let req = CreateOrOpenReq::named(ObjectKind::Dict, namespace, name);
    while Instant::now() < deadline {
        for (idx, &addr) in addrs.iter().enumerate() {
            if !alive[idx] {
                continue;
            }
            let Ok(mut client) =
                DataClient::connect_tcp_tls_default_name(addr, Arc::clone(client_tls))
            else {
                continue;
            };
            match client.create_or_open(&req) {
                Ok(resp) => return (idx, resp.object_id),
                Err(DataError::NotLeader {
                    leader_addr: hint, ..
                }) if !hint.is_empty() => {
                    if let Ok(hint_sa) = hint.parse::<SocketAddr>()
                        && let Some(pos) = addrs.iter().position(|&a| a == hint_sa)
                        && alive[pos]
                        && let Ok(mut lc) = DataClient::connect_tcp_tls_default_name(
                            hint_sa,
                            Arc::clone(client_tls),
                        )
                        && let Ok(resp) = lc.create_or_open(&req)
                    {
                        return (pos, resp.object_id);
                    }
                }
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for Raft leader election over mTLS");
}

// ============================================================================
// 1. Fail-closed CLI startup validation
// ============================================================================

#[test]
fn cli_mtls_startup_validation_fails_closed() {
    let dir = TempDir::new("startup-fail-closed");
    let authority = new_authority(TRUST_DOMAIN);
    let bundle = authority.trust_bundle_store().current();

    let log_leaf1 = issue_leaf(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "n1"),
    );
    let log_leaf2 = issue_leaf(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "n2"),
    );
    let worker_leaf = issue_leaf(&authority, &SvidRole::worker(REGION_US, "w1"));

    let p1 = write_pem_files(dir.path(), "n1", &log_leaf1, &bundle);
    let p2 = write_pem_files(dir.path(), "n2", &log_leaf2, &bundle);
    let pw = write_pem_files(dir.path(), "w1", &worker_leaf, &bundle);

    // 1. Partial --tls-* flags
    let out = Command::new(BIN)
        .arg("--tls-cert")
        .arg(&p1.cert_path)
        .output()
        .expect("run partial tls");
    assert!(
        !out.status.success(),
        "partial --tls-* flags must exit non-zero"
    );

    // 2. unix:// --listen combined with --tls-*
    let sock = dir.path().join("data.sock");
    let out = Command::new(BIN)
        .arg("--listen")
        .arg(format!("unix://{}", sock.display()))
        .arg("--tls-cert")
        .arg(&p1.cert_path)
        .arg("--tls-key")
        .arg(&p1.key_path)
        .arg("--tls-trust-bundle")
        .arg(&p1.ca_path)
        .arg("--tls-trust-domain")
        .arg(TRUST_DOMAIN)
        .output()
        .expect("run unix + tls");
    assert!(
        !out.status.success(),
        "unix:// --listen + --tls-* must exit non-zero"
    );

    // 3. Mismatched cert/key PEM
    let out = Command::new(BIN)
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--tls-cert")
        .arg(&p1.cert_path)
        .arg("--tls-key")
        .arg(&p2.key_path)
        .arg("--tls-trust-bundle")
        .arg(&p1.ca_path)
        .arg("--tls-trust-domain")
        .arg(TRUST_DOMAIN)
        .output()
        .expect("run mismatched key");
    assert!(
        !out.status.success(),
        "mismatched cert/key PEM must exit non-zero"
    );

    // 4. Wrong-role (worker) cert in --node-id Raft mode
    let out = Command::new(BIN)
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--region")
        .arg(REGION_US)
        .arg("--node-id")
        .arg("1")
        .arg("--durability")
        .arg("memory")
        .arg("--tls-cert")
        .arg(&pw.cert_path)
        .arg("--tls-key")
        .arg(&pw.key_path)
        .arg("--tls-trust-bundle")
        .arg(&pw.ca_path)
        .arg("--tls-trust-domain")
        .arg(TRUST_DOMAIN)
        .output()
        .expect("run worker cert in raft mode");
    assert!(
        !out.status.success(),
        "worker cert in --node-id Raft mode must exit non-zero"
    );

    // 5. Raft mode without --state-dir and without explicit --durability memory fails loudly.
    for args in [&["--node-id", "1"][..], &["--raft-node-id=1"][..]] {
        let out = Command::new(BIN)
            .args(args)
            .output()
            .expect("run raft mode without state-dir or durability");
        assert!(
            !out.status.success(),
            "Raft mode with {args:?} must exit non-zero"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("--state-dir") && stderr.contains("--durability memory"),
            "stderr must explain required --state-dir or --durability memory: {stderr}"
        );
    }

    // 6. -V and --version print `rvisor-infra-data <BINARY_VERSION_TAG>` and exit 0.
    let expected_version = format!(
        "rvisor-infra-data {}\n",
        rvisor_protocol::BINARY_VERSION_TAG
    );
    for flag in ["-V", "--version"] {
        let out = Command::new(BIN).arg(flag).output().expect("run --version");
        assert!(
            out.status.success(),
            "{flag} must exit 0: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected_version);
    }
}

// ============================================================================
// 2. 3-node Raft full mTLS failover & security matrix
// ============================================================================

#[test]
fn cli_3node_raft_full_mtls_failover_and_security_matrix() {
    let dir = TempDir::new("3node-failover-security");
    let authority = new_authority(TRUST_DOMAIN);
    let foreign_authority = new_authority(TRUST_DOMAIN);

    let mut cluster = spawn_3node_mtls_raft_cluster(dir.path(), &authority, Some("worker,log"));

    let worker_tls = build_client_tls(&authority, &SvidRole::worker(REGION_US, "w1"), None);
    let alive = [true, true, true];
    let (leader_idx, dict_id) = discover_leader_and_dict(
        &cluster.client_addrs,
        &alive,
        &worker_tls,
        "cli-mtls",
        "d1",
        Duration::from_secs(20),
    );
    let follower_idx = (leader_idx + 1) % 3;

    // 1. Hitting a follower returns NotLeader with the leader's client addr; following it works.
    let mut follower_client = DataClient::connect_tcp_tls_default_name(
        cluster.client_addrs[follower_idx],
        Arc::clone(&worker_tls),
    )
    .expect("connect follower over mTLS");
    let redirect = follower_client.dict_put(dict_id, &[("k-init", "v-init")], false);
    match redirect {
        Err(DataError::NotLeader {
            leader_addr: hint, ..
        }) => {
            let hint_sa: SocketAddr = hint.parse().expect("valid leader redirect addr");
            assert_eq!(hint_sa, cluster.client_addrs[leader_idx]);
        }
        other => panic!("expected NotLeader redirect from follower, got {other:?}"),
    }

    let mut leader_client = DataClient::connect_tcp_tls_default_name(
        cluster.client_addrs[leader_idx],
        Arc::clone(&worker_tls),
    )
    .expect("connect leader over mTLS");
    leader_client
        .dict_put(dict_id, &[("k1", "v1"), ("k2", "v2")], false)
        .expect("dict_put on leader");

    // Verify replication to all 3 nodes (stale-ok reads on followers).
    let deadline = Instant::now() + Duration::from_secs(10);
    for (idx, &addr) in cluster.client_addrs.iter().enumerate() {
        loop {
            let mut c = DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&worker_tls))
                .expect("connect replica");
            if let Ok(vals) = c.dict_get(dict_id, &["k1", "k2"], true)
                && vals[0].as_ref().map(|v| v.value.as_slice()) == Some(b"v1".as_slice())
                && vals[1].as_ref().map(|v| v.value.as_slice()) == Some(b"v2".as_slice())
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for replica {idx} to replicate k1/k2"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    // 2. Plaintext TCP client is rejected by the live mTLS binary.
    if let Ok(mut plain) = DataClient::connect_tcp(cluster.client_addrs[leader_idx]) {
        let _ = plain.set_timeouts(Some(Duration::from_secs(2)), Some(Duration::from_secs(2)));
        assert!(
            plain.ping(1).is_err(),
            "plaintext TCP client must be rejected by live mTLS server"
        );
    }

    // 3. Untrusted-CA client SVID is rejected.
    let foreign_worker_tls = build_client_tls(
        &foreign_authority,
        &SvidRole::worker(REGION_US, "w-foreign"),
        Some(authority.trust_bundle_store()),
    );
    let foreign_res = DataClient::connect_tcp_tls_default_name(
        cluster.client_addrs[leader_idx],
        foreign_worker_tls,
    );
    match foreign_res {
        Err(_) => {}
        Ok(mut c) => {
            let _ = c.set_timeouts(Some(Duration::from_secs(2)), Some(Duration::from_secs(2)));
            assert!(
                c.ping(1).is_err(),
                "untrusted-CA client must be rejected on RVDT port"
            );
        }
    }

    // 4. Disallowed role (Api SVID, not in `--tls-client-roles worker,log`) is rejected on RVDT port.
    let api_tls = build_client_tls(&authority, &SvidRole::api(REGION_US, "api-1"), None);
    let api_res =
        DataClient::connect_tcp_tls_default_name(cluster.client_addrs[leader_idx], api_tls);
    match api_res {
        Err(_) => {}
        Ok(mut c) => {
            let _ = c.set_timeouts(Some(Duration::from_secs(2)), Some(Duration::from_secs(2)));
            assert!(
                c.ping(1).is_err(),
                "disallowed Api role must be rejected on RVDT port"
            );
        }
    }

    // 5. Wrong-shard Raft peer (`SvidRole::log("us-west", "0", "rogue")`) connecting to the live
    //    binary's Raft peer port is rejected at TLS/post-handshake verification.
    let rogue_raft_tls =
        build_client_tls(&authority, &SvidRole::log(REGION_US, "0", "rogue"), None);
    let rogue_connector = MtlsTcpConnector::new(rogue_raft_tls)
        .with_connect_timeout(Duration::from_secs(2))
        .with_handshake_timeout(Duration::from_secs(2));
    match rogue_connector.connect(cluster.raft_addrs[leader_idx], DEFAULT_TLS_SERVER_NAME) {
        Err(_) => {
            // Rejected during TLS handshake.
        }
        Ok(mut stream) => {
            // Post-handshake peer_verifier rejects shard="0" and closes the connection.
            let _ = stream
                .get_ref()
                .set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream
                .get_ref()
                .set_write_timeout(Some(Duration::from_secs(2)));
            let _ = stream.write_all(&[0u8; 4]);
            let _ = stream.flush();
            let mut buf = [0u8; 16];
            match stream.read(&mut buf) {
                Ok(0) => {} // Clean EOF / close_notify from server rejection
                Err(e)
                    if !matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                other => panic!(
                    "expected wrong-shard Raft peer to be rejected and closed, got {other:?}"
                ),
            }
        }
    }

    // 6. Kill the current leader (SIGKILL); remaining 2 processes elect a new leader over mTLS
    //    and preserve all committed keys + accept new writes.
    drop(leader_client);
    drop(follower_client);
    cluster.procs[leader_idx].kill_and_wait();

    let mut alive_after = [true, true, true];
    alive_after[leader_idx] = false;
    let (new_leader_idx, _) = discover_leader_and_dict(
        &cluster.client_addrs,
        &alive_after,
        &worker_tls,
        "cli-mtls",
        "d1",
        Duration::from_secs(20),
    );
    assert_ne!(new_leader_idx, leader_idx);

    let mut new_leader_client = DataClient::connect_tcp_tls_default_name(
        cluster.client_addrs[new_leader_idx],
        Arc::clone(&worker_tls),
    )
    .expect("connect new leader over mTLS");
    let got = new_leader_client
        .dict_get(dict_id, &["k1", "k2"], false)
        .expect("linearizable read on new leader");
    assert_eq!(
        got[0].as_ref().map(|v| v.value.as_slice()),
        Some(b"v1".as_slice())
    );
    assert_eq!(
        got[1].as_ref().map(|v| v.value.as_slice()),
        Some(b"v2".as_slice())
    );

    new_leader_client
        .dict_put(dict_id, &[("post-kill", "survived")], false)
        .expect("write on new leader after SIGKILL failover");
    let got2 = new_leader_client
        .dict_get(dict_id, &["post-kill"], false)
        .expect("read post-kill key");
    assert_eq!(
        got2[0].as_ref().map(|v| v.value.as_slice()),
        Some(b"survived".as_slice())
    );
}

// ============================================================================
// 3. Zero-downtime SIGHUP SVID rotation on live 3-node mTLS Raft cluster
// ============================================================================

#[cfg(unix)]
#[test]
fn cli_sighup_zero_downtime_svid_rotation_on_live_raft_cluster() {
    let dir = TempDir::new("sighup-rotation");
    let authority = new_authority(TRUST_DOMAIN);
    let bundle = authority.trust_bundle_store().current();

    let mut cluster = spawn_3node_mtls_raft_cluster(dir.path(), &authority, None);

    let worker_tls = build_client_tls(&authority, &SvidRole::worker(REGION_US, "w-rot"), None);
    let alive = [true, true, true];
    let (leader_idx, dict_id) = discover_leader_and_dict(
        &cluster.client_addrs,
        &alive,
        &worker_tls,
        "sighup-rot",
        "d1",
        Duration::from_secs(20),
    );
    let leader_node_id = (leader_idx + 1) as u64;
    let leader_client_addr = cluster.client_addrs[leader_idx];
    let leader_raft_addr = cluster.raft_addrs[leader_idx];

    // Probe connector using a valid Log/data SVID so it is accepted on BOTH RVDT and Raft ports.
    let probe_tls = build_client_tls(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "probe-1"),
        None,
    );
    let probe = MtlsTcpConnector::new(probe_tls)
        .with_connect_timeout(Duration::from_secs(3))
        .with_handshake_timeout(Duration::from_secs(3));

    let initial_rvdt_der =
        probe_leaf_der(&probe, leader_client_addr).expect("initial RVDT leaf probe");
    let initial_raft_der =
        probe_leaf_der(&probe, leader_raft_addr).expect("initial Raft leaf probe");
    assert_eq!(
        initial_rvdt_der, initial_raft_der,
        "RVDT and Raft ports must share the initial leaf SVID"
    );

    // Pre-rotation write
    let mut client =
        DataClient::connect_tcp_tls_default_name(leader_client_addr, Arc::clone(&worker_tls))
            .expect("connect leader pre-rotation");
    client
        .dict_put(dict_id, &[("phase", "before-sighup")], false)
        .expect("pre-rotation write");

    // Issue a fresh leaf SVID for the leader node, atomically replace its PEM files, and SIGHUP.
    let rotated_leaf = issue_leaf(
        &authority,
        &SvidRole::log(
            REGION_US,
            DEFAULT_DATA_SVID_SHARD,
            format!("node-{leader_node_id}"),
        ),
    );
    let expected_new_der = rotated_leaf.cert_chain_der[0].as_ref().to_vec();
    assert_ne!(
        expected_new_der, initial_rvdt_der,
        "freshly issued leaf SVID must differ from initial leaf"
    );

    let mut new_chain_pem = String::new();
    for cert in &rotated_leaf.cert_chain_der {
        new_chain_pem.push_str(&encode_pem("CERTIFICATE", cert.as_ref()));
    }
    atomic_write(&cluster.pem_files[leader_idx].cert_path, &new_chain_pem);
    atomic_write(
        &cluster.pem_files[leader_idx].key_path,
        &encode_pem("PRIVATE KEY", &rotated_leaf.private_key_pkcs8_der),
    );
    let mut ca_pem = String::new();
    for anchor in bundle.anchors() {
        ca_pem.push_str(&encode_pem("CERTIFICATE", &anchor.raw_der));
    }
    atomic_write(&cluster.pem_files[leader_idx].ca_path, &ca_pem);

    cluster.procs[leader_idx].send_sighup();

    // Poll BOTH RVDT and Raft peer ports until both present the exact new leaf DER bytes,
    // while continuing to execute Raft writes on the existing connection.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut rotated_both = false;
    let mut iter = 0u32;
    let mut writes_during_rotation = 0u32;
    while Instant::now() < deadline {
        let k = format!("during-{iter}");
        client
            .dict_put(dict_id, &[(k.as_str(), "ok")], false)
            .expect("writes on existing connection must succeed during SIGHUP rotation");
        writes_during_rotation += 1;
        iter += 1;

        let rvdt_der = probe_leaf_der(&probe, leader_client_addr).ok();
        let raft_der = probe_leaf_der(&probe, leader_raft_addr).ok();
        if rvdt_der.as_deref() == Some(expected_new_der.as_slice())
            && raft_der.as_deref() == Some(expected_new_der.as_slice())
            && cluster.procs[leader_idx]
                .stderr_contents()
                .contains("on SIGHUP")
        {
            rotated_both = true;
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert!(
        rotated_both,
        "timed out waiting for SIGHUP rotation on both RVDT and Raft peer listeners;\nstderr:\n{}",
        cluster.procs[leader_idx].stderr_contents()
    );
    assert!(
        writes_during_rotation >= 1,
        "expected at least one successful write during SIGHUP rotation"
    );

    // Post-rotation write on a brand new TLS connection
    let mut fresh_client =
        DataClient::connect_tcp_tls_default_name(leader_client_addr, Arc::clone(&worker_tls))
            .expect("connect leader post-rotation");
    fresh_client
        .dict_put(dict_id, &[("phase", "after-sighup")], false)
        .expect("post-rotation write");

    // Fail-safe reload: corrupt the cert PEM on disk, send SIGHUP, and verify the process stays
    // alive, logs the reload failure, and keeps serving `expected_new_der` on both listeners.
    atomic_write(
        &cluster.pem_files[leader_idx].cert_path,
        "-----BEGIN CERTIFICATE-----\nCORRUPT\n-----END CERTIFICATE-----\n",
    );
    cluster.procs[leader_idx].send_sighup();
    let fail_deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_reload_failure = false;
    while Instant::now() < fail_deadline {
        if cluster.procs[leader_idx]
            .stderr_contents()
            .contains("SIGHUP TLS reload failed")
        {
            saw_reload_failure = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        saw_reload_failure,
        "expected leader stderr to log failed SIGHUP reload;\nstderr:\n{}",
        cluster.procs[leader_idx].stderr_contents()
    );

    assert!(
        cluster.procs[leader_idx].try_exited().is_none(),
        "leader process must stay alive after failed SIGHUP reload"
    );
    assert_eq!(
        probe_leaf_der(&probe, leader_client_addr).expect("RVDT probe after bad SIGHUP"),
        expected_new_der,
        "RVDT listener must retain last valid leaf cert after failed SIGHUP"
    );
    assert_eq!(
        probe_leaf_der(&probe, leader_raft_addr).expect("Raft probe after bad SIGHUP"),
        expected_new_der,
        "Raft listener must retain last valid leaf cert after failed SIGHUP"
    );
    fresh_client
        .dict_put(dict_id, &[("after-bad-sighup", "still-works")], false)
        .expect("writes must still succeed after failed SIGHUP reload");
}

// ============================================================================
// 4. Two-region `--remote-region` cross-region mTLS 1.3 CRDT sync
// ============================================================================

#[test]
fn cli_two_region_remote_region_mtls() {
    let dir = TempDir::new("two-region-mtls");
    let authority = new_authority(TRUST_DOMAIN);
    let bundle = authority.trust_bundle_store().current();

    let eu_leaf = issue_leaf(
        &authority,
        &SvidRole::log(REGION_EU, DEFAULT_DATA_SVID_SHARD, "eu-1"),
    );
    let us_leaf = issue_leaf(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "us-1"),
    );
    let eu_pems = write_pem_files(dir.path(), "eu", &eu_leaf, &bundle);
    let us_pems = write_pem_files(dir.path(), "us", &us_leaf, &bundle);

    let eu_addr_file = dir.path().join("eu.addr");
    let us_addr_file = dir.path().join("us.addr");

    // Start eu-west first so us-west knows its bound TCP address.
    let mut eu_cmd = Command::new(BIN);
    eu_cmd
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--region")
        .arg(REGION_EU)
        .arg("--region-id")
        .arg("2")
        .arg("--addr-file")
        .arg(&eu_addr_file)
        .arg("--tls-cert")
        .arg(&eu_pems.cert_path)
        .arg("--tls-key")
        .arg(&eu_pems.key_path)
        .arg("--tls-trust-bundle")
        .arg(&eu_pems.ca_path)
        .arg("--tls-trust-domain")
        .arg(TRUST_DOMAIN);
    let mut procs = vec![ChildGuard::spawn(eu_cmd, dir.path().join("eu.stderr"))];
    let eu_addr = wait_addr_file(&eu_addr_file, Duration::from_secs(15), &mut procs);

    // Start us-west wired to eu-west via `--remote-region`.
    let mut us_cmd = Command::new(BIN);
    us_cmd
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--region")
        .arg(REGION_US)
        .arg("--region-id")
        .arg("1")
        .arg("--remote-region")
        .arg(format!("{REGION_EU}={eu_addr}"))
        .arg("--addr-file")
        .arg(&us_addr_file)
        .arg("--tls-cert")
        .arg(&us_pems.cert_path)
        .arg("--tls-key")
        .arg(&us_pems.key_path)
        .arg("--tls-trust-bundle")
        .arg(&us_pems.ca_path)
        .arg("--tls-trust-domain")
        .arg(TRUST_DOMAIN);
    procs.push(ChildGuard::spawn(us_cmd, dir.path().join("us.stderr")));
    let us_addr = wait_addr_file(&us_addr_file, Duration::from_secs(15), &mut procs);

    let worker_us_tls = build_client_tls(&authority, &SvidRole::worker(REGION_US, "w-us"), None);
    let worker_eu_tls = build_client_tls(&authority, &SvidRole::worker(REGION_EU, "w-eu"), None);

    let mut c_us =
        DataClient::connect_tcp_tls_default_name(us_addr, worker_us_tls).expect("connect us-west");
    let mut c_eu =
        DataClient::connect_tcp_tls_default_name(eu_addr, worker_eu_tls).expect("connect eu-west");

    let mut req = CreateOrOpenReq::named(ObjectKind::Dict, "xreg-cli", "shared");
    req.consistency = Consistency::Regional;
    let d_us = c_us.create_or_open(&req).expect("create regional dict us");
    let d_eu = c_eu.create_or_open(&req).expect("create regional dict eu");

    c_us.dict_put(d_us.object_id, &[("hello", "from-us-over-mtls")], false)
        .expect("put on us-west");

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let got = c_eu
            .dict_get(d_eu.object_id, &["hello"], false)
            .expect("get on eu-west");
        if got[0].as_ref().map(|v| v.value.as_slice()) == Some(b"from-us-over-mtls".as_slice()) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for cross-region mTLS CRDT replication to eu-west;\nus stderr:\n{}\neu stderr:\n{}",
            procs[1].stderr_contents(),
            procs[0].stderr_contents()
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
#[test]
fn cli_interval_reload_and_wrong_shard_or_region_refused() {
    let dir = TempDir::new("interval-reload-refuse");
    let authority = new_authority(TRUST_DOMAIN);
    let bundle = authority.trust_bundle_store().current();

    let initial_leaf = issue_leaf(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-1"),
    );
    let initial_der = initial_leaf.cert_chain_der[0].as_ref().to_vec();
    let pems = write_pem_files(dir.path(), "node-1", &initial_leaf, &bundle);

    let client_addr_file = dir.path().join("node-1.client.addr");
    let raft_addr_file = dir.path().join("node-1.raft.addr");
    let state_dir = dir.path().join("state-1");

    let mut cmd = Command::new(BIN);
    cmd.arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--state-dir")
        .arg(&state_dir)
        .arg("--durability")
        .arg("buffered")
        .arg("--region")
        .arg(REGION_US)
        .arg("--region-id")
        .arg("1")
        .arg("--addr-file")
        .arg(&client_addr_file)
        .arg("--node-id")
        .arg("1")
        .arg("--raft-listen")
        .arg("127.0.0.1:0")
        .arg("--raft-addr-file")
        .arg(&raft_addr_file)
        .arg("--tls-cert")
        .arg(&pems.cert_path)
        .arg("--tls-key")
        .arg(&pems.key_path)
        .arg("--tls-trust-bundle")
        .arg(&pems.ca_path)
        .arg("--tls-trust-domain")
        .arg(TRUST_DOMAIN)
        .arg("--tls-reload-interval-ms")
        .arg("50");

    let mut procs = vec![ChildGuard::spawn(cmd, dir.path().join("node-1.stderr"))];
    let raft_addr = wait_addr_file(&raft_addr_file, Duration::from_secs(20), &mut procs);
    let client_addr = wait_addr_file(&client_addr_file, Duration::from_secs(20), &mut procs);

    let worker_tls = build_client_tls(&authority, &SvidRole::worker(REGION_US, "w-int"), None);
    let (_, dict_id) = discover_leader_and_dict(
        &[client_addr],
        &[true],
        &worker_tls,
        "interval-rot",
        "d1",
        Duration::from_secs(20),
    );

    let probe_tls = build_client_tls(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "probe-int"),
        None,
    );
    let probe = MtlsTcpConnector::new(probe_tls)
        .with_connect_timeout(Duration::from_secs(3))
        .with_handshake_timeout(Duration::from_secs(3));

    assert_eq!(
        probe_leaf_der(&probe, client_addr).expect("initial RVDT leaf probe"),
        initial_der
    );
    assert_eq!(
        probe_leaf_der(&probe, raft_addr).expect("initial Raft leaf probe"),
        initial_der
    );

    let mut client = DataClient::connect_tcp_tls_default_name(client_addr, Arc::clone(&worker_tls))
        .expect("connect leader");
    client
        .dict_put(dict_id, &[("phase", "initial")], false)
        .expect("initial write");

    thread::sleep(Duration::from_millis(400));
    assert!(
        !procs[0].stderr_contents().contains("reloaded TLS SVID"),
        "ticks over unchanged files must not reload;\nstderr:\n{}",
        procs[0].stderr_contents()
    );

    let rotated_leaf = issue_leaf(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-1"),
    );
    let rotated_der = rotated_leaf.cert_chain_der[0].as_ref().to_vec();
    assert_ne!(rotated_der, initial_der);
    let _ = write_pem_files(dir.path(), "node-1", &rotated_leaf, &bundle);

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut rotated_both = false;
    while Instant::now() < deadline {
        let rvdt = probe_leaf_der(&probe, client_addr).ok();
        let raft = probe_leaf_der(&probe, raft_addr).ok();
        if rvdt.as_deref() == Some(rotated_der.as_slice())
            && raft.as_deref() == Some(rotated_der.as_slice())
        {
            rotated_both = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        rotated_both,
        "timed out waiting for interval-driven reload without SIGHUP;\nstderr:\n{}",
        procs[0].stderr_contents()
    );
    client
        .dict_put(dict_id, &[("phase", "after-interval")], false)
        .expect("write after interval reload");
    let count = |proc: &ChildGuard, needle: &str| proc.stderr_contents().matches(needle).count();
    thread::sleep(Duration::from_millis(400));
    let reloads = count(&procs[0], "reloaded TLS SVID");
    thread::sleep(Duration::from_millis(400));
    assert!(
        reloads >= 1 && count(&procs[0], "reloaded TLS SVID") == reloads,
        "a rotation must stop reloading once the files are unchanged;\nstderr:\n{}",
        procs[0].stderr_contents()
    );

    let wrong_shard_leaf = issue_leaf(&authority, &SvidRole::log(REGION_US, "0", "node-1"));
    let _ = write_pem_files(dir.path(), "node-1", &wrong_shard_leaf, &bundle);
    let shard_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < shard_deadline {
        if procs[0].stderr_contents().contains("unexpected log shard") {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        procs[0].stderr_contents().contains("unexpected log shard"),
        "expected wrong-shard reload refusal in stderr;\nstderr:\n{}",
        procs[0].stderr_contents()
    );
    assert!(procs[0].try_exited().is_none());
    thread::sleep(Duration::from_millis(400));
    let refusals = count(&procs[0], "unexpected log shard");
    thread::sleep(Duration::from_millis(400));
    assert_eq!(
        count(&procs[0], "unexpected log shard"),
        refusals,
        "a repeated periodic failure must not be logged on every tick;\nstderr:\n{}",
        procs[0].stderr_contents()
    );
    assert_eq!(
        probe_leaf_der(&probe, client_addr).expect("RVDT probe after wrong-shard reload"),
        rotated_der
    );
    assert_eq!(
        probe_leaf_der(&probe, raft_addr).expect("Raft probe after wrong-shard reload"),
        rotated_der
    );

    let wrong_region_leaf = issue_leaf(
        &authority,
        &SvidRole::log(REGION_EU, DEFAULT_DATA_SVID_SHARD, "node-1"),
    );
    let _ = write_pem_files(dir.path(), "node-1", &wrong_region_leaf, &bundle);
    let region_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < region_deadline {
        if procs[0].stderr_contents().contains("unexpected region") {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        procs[0].stderr_contents().contains("unexpected region"),
        "expected wrong-region reload refusal in stderr;\nstderr:\n{}",
        procs[0].stderr_contents()
    );
    assert!(procs[0].try_exited().is_none());
    assert_eq!(
        probe_leaf_der(&probe, client_addr).expect("RVDT probe after wrong-region reload"),
        rotated_der
    );
    assert_eq!(
        probe_leaf_der(&probe, raft_addr).expect("Raft probe after wrong-region reload"),
        rotated_der
    );

    client
        .dict_put(dict_id, &[("phase", "after-refused")], false)
        .expect("write after refused reloads");
}

#[cfg(unix)]
#[test]
fn cli_sighup_unchanged_zero_interval_and_prompt_sigterm_shutdown() {
    let dir = TempDir::new("sighup-zero-interval-shutdown");
    let authority = new_authority(TRUST_DOMAIN);
    let bundle = authority.trust_bundle_store().current();

    let leaf_1 = issue_leaf(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-1"),
    );
    let leaf_1_der = leaf_1.cert_chain_der[0].as_ref().to_vec();
    let pems = write_pem_files(dir.path(), "node-1", &leaf_1, &bundle);

    let probe_tls = build_client_tls(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "probe-z"),
        None,
    );
    let probe = MtlsTcpConnector::new(probe_tls)
        .with_connect_timeout(Duration::from_secs(3))
        .with_handshake_timeout(Duration::from_secs(3));

    let spawn_single = |label: &str, interval_ms: &str| {
        let addr_file = dir.path().join(format!("{label}.addr"));
        let mut cmd = Command::new(BIN);
        cmd.args(["--listen", "127.0.0.1:0", "--region", REGION_US])
            .arg("--addr-file")
            .arg(&addr_file)
            .arg("--tls-cert")
            .arg(&pems.cert_path)
            .arg("--tls-key")
            .arg(&pems.key_path)
            .arg("--tls-trust-bundle")
            .arg(&pems.ca_path)
            .args([
                "--tls-trust-domain",
                TRUST_DOMAIN,
                "--tls-reload-interval-ms",
                interval_ms,
            ]);
        let mut procs = vec![ChildGuard::spawn(
            cmd,
            dir.path().join(format!("{label}.stderr")),
        )];
        let addr = wait_addr_file(&addr_file, Duration::from_secs(15), &mut procs);
        (procs.pop().unwrap(), addr)
    };

    // 1. Long interval (60s): SIGHUP reloads unchanged files, and SIGTERM exits 0 promptly.
    let (mut long_proc, _) = spawn_single("long", "60000");
    long_proc.send_sighup();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !long_proc.stderr_contents().contains("on SIGHUP") {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        long_proc.stderr_contents().contains("on SIGHUP"),
        "SIGHUP on unchanged files must still attempt reload;\nstderr:\n{}",
        long_proc.stderr_contents()
    );
    let exit = long_proc.send_sigterm_and_wait(Duration::from_secs(10));
    assert!(exit.success(), "expected clean SIGTERM exit, got {exit}");

    // 2. Interval disabled (0): replacing files does not trigger periodic reload; SIGHUP does.
    let (mut zero_proc, zero_addr) = spawn_single("zero", "0");
    assert_eq!(
        probe_leaf_der(&probe, zero_addr).expect("initial leaf"),
        leaf_1_der
    );
    let leaf_2 = issue_leaf(
        &authority,
        &SvidRole::log(REGION_US, DEFAULT_DATA_SVID_SHARD, "node-1"),
    );
    let leaf_2_der = leaf_2.cert_chain_der[0].as_ref().to_vec();
    assert_ne!(leaf_2_der, leaf_1_der);
    let _ = write_pem_files(dir.path(), "node-1", &leaf_2, &bundle);

    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        probe_leaf_der(&probe, zero_addr).expect("still leaf 1 without SIGHUP"),
        leaf_1_der
    );
    assert!(!zero_proc.stderr_contents().contains("reloaded TLS SVID"));

    zero_proc.send_sighup();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_leaf_2 = false;
    while Instant::now() < deadline {
        if probe_leaf_der(&probe, zero_addr).ok().as_deref() == Some(leaf_2_der.as_slice())
            && zero_proc.stderr_contents().contains("on SIGHUP")
        {
            saw_leaf_2 = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        saw_leaf_2,
        "SIGHUP must rotate even when --tls-reload-interval-ms=0;\nstderr:\n{}",
        zero_proc.stderr_contents()
    );
    let exit = zero_proc.send_sigterm_and_wait(Duration::from_secs(10));
    assert!(exit.success(), "expected clean SIGTERM exit, got {exit}");
}
