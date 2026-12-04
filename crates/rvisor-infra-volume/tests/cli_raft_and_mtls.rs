#![forbid(unsafe_code)]

//! End-to-end integration and black-box CLI tests for `rvisor-infra-volume` multi-node Raft
//! (`VolumeRaftStateMachine` + `RVVR` snapshots) and `rvisor-infra-svid` mTLS 1.3 transport.

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rustls_pki_types::ServerName;
use rvisor_blob::{BlobSlice, BlobStore, LocalDirStore};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, DEFAULT_RAFT_TLS_SERVER_NAME, EntryKind, HardState,
    LogEntry as RaftLogEntry, NodeId, PersistRequest, RaftConfig, RaftNode, RaftWal, ReplicatedLog,
    WalDurability,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, LeafSvid,
    PeerPolicy, RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TrustBundleStore,
    TwoLoopAuthority, build_mtls_client_config, now_unix_secs,
};
use rvisor_infra_volume::{
    ExtentBacking, ExtentDelta, InodeId, LeaseMode, ROOT_INODE, RaftVolumeLog, SystemClock,
    VOLUME_PROTO_VERSION, VolumeClient, VolumeConfig, VolumeError, VolumeId, VolumeLog,
    VolumeRaftMtlsConfig, VolumeRaftStateMachine, VolumeRequest, VolumeRequestEnvelope,
    VolumeResponse, VolumeService, VolumeServiceConfig, load_svid_from_pem_files,
};
use rvisor_protocol::{JobId, PlacementEpoch};

const TRUST_DOMAIN: &str = "rvisor.internal";
const REGION: &str = "us-west-2";
const ELECTION_TIMEOUT: Duration = Duration::from_secs(12);
const CATCHUP_TIMEOUT: Duration = Duration::from_secs(12);
const IO_TIMEOUT: Duration = Duration::from_secs(5);

fn temp_dir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-vol-cli-raft-{label}-"))
        .tempdir()
        .expect("create temp dir")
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

fn encode_pem(label: &str, der: &[u8]) -> String {
    let b64 = rvisor_common::base64::encode_std(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for line in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(line).expect("ascii base64"));
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

fn write_leaf_pem_files(
    dir: &Path,
    prefix: &str,
    leaf: &LeafSvid,
    authority: &TwoLoopAuthority,
) -> (PathBuf, PathBuf, PathBuf) {
    let cert_path = dir.join(format!("{prefix}.cert.pem"));
    let key_path = dir.join(format!("{prefix}.key.pem"));
    let bundle_path = dir.join(format!("{prefix}.trust.pem"));

    let mut cert_pem = String::new();
    for cert in &leaf.cert_chain_der {
        cert_pem.push_str(&encode_pem("CERTIFICATE", cert.as_ref()));
    }
    fs::write(&cert_path, cert_pem).expect("write cert pem");
    fs::write(
        &key_path,
        encode_pem("PRIVATE KEY", &leaf.private_key_pkcs8_der),
    )
    .expect("write key pem");

    let mut bundle_pem = String::new();
    let bundle = authority.trust_bundle_store().current();
    for anchor in bundle.anchors() {
        bundle_pem.push_str(&encode_pem("CERTIFICATE", &anchor.raw_der));
    }
    fs::write(&bundle_path, bundle_pem).expect("write trust bundle pem");
    (cert_path, key_path, bundle_path)
}

fn wait_addr_file(path: &Path, timeout: Duration) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(s) = fs::read_to_string(path) {
            let trimmed = s.trim();
            if let Ok(addr) = trimmed.parse::<SocketAddr>() {
                return addr;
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

fn job(n: u64) -> JobId {
    JobId::new(0, n)
}

fn new_authority(now: i64) -> TwoLoopAuthority {
    TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap TwoLoopAuthority")
}

fn call_any_leader(
    addrs: &[SocketAddr],
    tls: Option<(&ServerName<'static>, &Arc<rustls::ClientConfig>)>,
    env: VolumeRequestEnvelope,
    timeout: Duration,
) -> (SocketAddr, VolumeResponse) {
    let deadline = Instant::now() + timeout;
    let mut hint: Option<SocketAddr> = None;
    loop {
        let mut candidates: Vec<SocketAddr> = Vec::with_capacity(addrs.len() + 1);
        if let Some(h) = hint.take() {
            candidates.push(h);
        }
        for &a in addrs {
            if !candidates.contains(&a) {
                candidates.push(a);
            }
        }
        for addr in candidates {
            let client_res = match tls {
                Some((sni, cfg)) => VolumeClient::connect_tcp_tls_timeout(
                    addr,
                    IO_TIMEOUT,
                    sni.clone(),
                    Arc::clone(cfg),
                ),
                None => VolumeClient::connect_tcp_timeout(addr, IO_TIMEOUT),
            };
            let Ok(mut client) = client_res else {
                continue;
            };
            match client.call(env.session_id, env.seq, env.request.clone()) {
                Ok(resp) => return (addr, resp),
                Err(VolumeError::NotLeader { leader_hint, .. }) => {
                    if let Some(h_str) = leader_hint
                        && let Ok(parsed) = h_str.parse::<SocketAddr>()
                    {
                        hint = Some(parsed);
                    }
                }
                Err(VolumeError::Io(_)) => continue,
                Err(other) => panic!("unexpected volume RPC error from {addr}: {other:?}"),
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for a leader among {addrs:?}"
        );
        thread::sleep(Duration::from_millis(40));
    }
}

// ---------------------------------------------------------------------------
// Test 1: PEM loader validation (valid load + fail-closed error paths)
// ---------------------------------------------------------------------------

#[test]
fn svid_pem_loader_validates_chain_key_and_trust_domain() {
    let dir = temp_dir("pem-loader");
    let now = now_unix_secs();
    let authority = new_authority(now);
    let other_authority = new_authority(now);

    let id1 = SvidId::from_role(TRUST_DOMAIN, &SvidRole::log(REGION, "vol-0", "node-1")).unwrap();
    let id2 = SvidId::from_role(TRUST_DOMAIN, &SvidRole::log(REGION, "vol-0", "node-2")).unwrap();
    let leaf1 = authority
        .issue_leaf(&id1, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let leaf2 = authority
        .issue_leaf(&id2, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();

    let (cert1, key1, bundle1) = write_leaf_pem_files(dir.path(), "n1", &leaf1, &authority);
    let (_cert2, key2, _bundle2) = write_leaf_pem_files(dir.path(), "n2", &leaf2, &authority);
    let (_cert_other, _key_other, wrong_bundle) =
        write_leaf_pem_files(dir.path(), "other", &leaf1, &other_authority);

    // Valid PEM triple loads cleanly and preserves SPIFFE identity.
    let mat = load_svid_from_pem_files(&cert1, &key1, &bundle1, TRUST_DOMAIN).unwrap();
    assert_eq!(mat.svid_id, id1);
    assert_eq!(mat.resolver.current_svid_id(), id1);

    // Mismatched private key fails closed.
    let err = load_svid_from_pem_files(&cert1, &key2, &bundle1, TRUST_DOMAIN).unwrap_err();
    assert!(
        err.to_string().contains("does not match leaf certificate"),
        "expected key mismatch error, got: {err}"
    );

    // Wrong trust domain fails closed.
    let err = load_svid_from_pem_files(&cert1, &key1, &bundle1, "other.internal").unwrap_err();
    assert!(
        err.to_string().contains("trust domain"),
        "expected trust domain mismatch, got: {err}"
    );

    // Untrusted root anchor fails closed.
    let err = load_svid_from_pem_files(&cert1, &key1, &wrong_bundle, TRUST_DOMAIN).unwrap_err();
    assert!(
        err.to_string().contains("trust-bundle verification"),
        "expected trust bundle failure, got: {err}"
    );

    // Empty expected_cluster fails closed in VolumeRaftMtlsConfig validation.
    let empty_cluster_cfg = VolumeRaftMtlsConfig::new(
        mat.resolver.clone(),
        mat.trust_bundle.clone(),
        TRUST_DOMAIN,
        REGION,
    )
    .with_cluster("");
    assert!(empty_cluster_cfg.build_raft_peer_mtls().is_err());
    assert!(
        empty_cluster_cfg
            .build_rvvm_server_tls([SvidRoleKind::Worker])
            .is_err()
    );
}

// ---------------------------------------------------------------------------
// Test 2: 3-node Raft peer mTLS 1.3 + RVVR InstallSnapshot + failover + rogue rejection
// ---------------------------------------------------------------------------

#[test]
fn raft_peer_mtls_cluster_compaction_install_snapshot_failover_and_rogue_rejection() {
    let dir = temp_dir("raft-peer-mtls");
    let now = now_unix_secs();
    let authority = new_authority(now);
    let trust_bundle: TrustBundleStore = authority.trust_bundle_store();
    let blob_store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(dir.path().join("blobs")).unwrap());

    let make_peer_mtls = |cluster: &str, node_name: &str| {
        let svid =
            SvidId::from_role(TRUST_DOMAIN, &SvidRole::log(REGION, cluster, node_name)).unwrap();
        let leaf = authority
            .issue_leaf(&svid, now, DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        let resolver = Arc::new(RotatingSvidStore::new(&leaf).unwrap());
        VolumeRaftMtlsConfig::new(resolver, trust_bundle.clone(), TRUST_DOMAIN, REGION)
            .with_cluster(cluster)
            .build_raft_peer_mtls()
            .unwrap()
    };

    let mut peer_mtls_cfgs = Vec::new();
    let mut bound_nodes = Vec::new();
    let mut members = Vec::new();
    for id in 1..=3u64 {
        let mtls = make_peer_mtls("vol-mtls", &format!("node-{id}"));
        let bound = BoundRaftNode::<VolumeRaftStateMachine>::bind_ephemeral_with_mtls(mtls.clone())
            .expect("bind mTLS raft node");
        assert!(bound.is_mtls());
        members.push((id, bound.addr));
        peer_mtls_cfgs.push((id, mtls));
        bound_nodes.push((id, bound));
    }
    let cluster_cfg = ClusterConfig::try_voters_only(members.clone()).unwrap();

    let mut nodes: HashMap<NodeId, Arc<RaftNode<VolumeRaftStateMachine>>> = HashMap::new();
    let mut peer_hints: HashMap<NodeId, String> = HashMap::new();
    for ((id, bound), (_, mtls)) in bound_nodes.into_iter().zip(peer_mtls_cfgs.iter()) {
        let state_dir = dir.path().join(format!("node-{id}"));
        fs::create_dir_all(&state_dir).unwrap();
        let mut cfg = RaftConfig::new(
            id,
            cluster_cfg.clone(),
            WalDurability::WriteOnly,
            Some(state_dir),
        )
        .with_peer_mtls(mtls.clone());
        cfg.lease_reads = true;
        let node =
            Arc::new(RaftNode::spawn(cfg, VolumeRaftStateMachine::new(), Some(bound)).unwrap());
        peer_hints.insert(id, format!("vol-node-{id}.internal:9000"));
        nodes.insert(id, node);
    }

    // Wait for initial leader over mTLS 1.3.
    let deadline = Instant::now() + ELECTION_TIMEOUT;
    let leader1_id = loop {
        if let Some((&id, node)) = nodes.iter().find(|(_, n)| n.is_leader())
            && node.read_index().is_ok()
        {
            break id;
        }
        assert!(
            Instant::now() < deadline,
            "mTLS Raft cluster did not elect a leader"
        );
        thread::sleep(Duration::from_millis(25));
    };
    let follower_ids: Vec<NodeId> = (1..=3).filter(|&id| id != leader1_id).collect();
    let follower_a_id = follower_ids[0];
    let follower_b_id = follower_ids[1];

    // Build VolumeService on every node with peer_addrs hints.
    let mut logs: HashMap<NodeId, Arc<RaftVolumeLog<RaftNode<VolumeRaftStateMachine>>>> =
        HashMap::new();
    let mut svcs: HashMap<NodeId, Arc<VolumeService>> = HashMap::new();
    for (&id, node) in &nodes {
        let rl = Arc::new(
            RaftVolumeLog::from_node(Arc::clone(node)).with_peer_addrs(peer_hints.clone()),
        );
        let svc = Arc::new(
            VolumeService::open(
                Arc::clone(&blob_store),
                Arc::clone(&rl) as Arc<dyn VolumeLog>,
                Arc::new(SystemClock),
                None,
                VolumeServiceConfig::default(),
            )
            .unwrap(),
        );
        logs.insert(id, rl);
        svcs.insert(id, svc);
    }

    // Follower must reject BOTH read-only GetVolumeInfo AND mutating CreateVolume with NotLeader + hint.
    let want_hint = peer_hints[&leader1_id].clone();
    for req in [
        VolumeRequest::GetVolumeInfo { volume_id: 1 },
        VolumeRequest::CreateVolume {
            volume_id: 1,
            config: VolumeConfig::default(),
        },
    ] {
        let hint_deadline = Instant::now() + ELECTION_TIMEOUT;
        loop {
            match svcs[&follower_a_id].execute(VolumeRequestEnvelope {
                session_id: 0,
                seq: 1,
                request: req.clone(),
            }) {
                Err(VolumeError::NotLeader {
                    leader_hint: Some(hint),
                    ..
                }) => {
                    assert_eq!(hint, want_hint);
                    break;
                }
                Err(VolumeError::NotLeader {
                    leader_hint: None, ..
                }) if Instant::now() < hint_deadline => {
                    thread::sleep(Duration::from_millis(25));
                }
                other => panic!("expected NotLeader with hint {want_hint}, got {other:?}"),
            }
        }
    }

    assert!(matches!(
        svcs[&follower_a_id].on_leader_change(),
        Err(VolumeError::NotLeader { .. })
    ));
    assert!(matches!(
        svcs[&follower_a_id].tick_timeouts(),
        Err(VolumeError::NotLeader { .. })
    ));

    // Write initial volume + file on Leader 1.
    let vol_id: VolumeId = 77;
    svcs[&leader1_id]
        .create_volume(vol_id, VolumeConfig::default())
        .unwrap();
    let (sess, _, _) = svcs[&leader1_id]
        .open_session(vol_id, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();

    // Stop Follower B, write 6 files, and compact the Raft log on Leader 1 so Follower B
    // MUST catch up via InstallSnapshot over mTLS 1.3 upon restart.
    nodes.remove(&follower_b_id).unwrap().kill();
    logs.remove(&follower_b_id);
    svcs.remove(&follower_b_id);

    let mut seq = 0u64;
    let mut last_ino: InodeId = ROOT_INODE;
    for i in 0..6u8 {
        seq += 1;
        let attr = match svcs[&leader1_id]
            .execute(VolumeRequestEnvelope {
                session_id: sess,
                seq,
                request: VolumeRequest::Create {
                    parent: ROOT_INODE,
                    name: format!("mtls_{i}.bin"),
                    mode: 0o644,
                    uid: 0,
                    gid: 0,
                    exclusive: true,
                },
            })
            .unwrap()
        {
            VolumeResponse::Attr { attr } => attr,
            other => panic!("unexpected create resp: {other:?}"),
        };
        last_ino = attr.inode;
        seq += 1;
        let epoch = match svcs[&leader1_id]
            .execute(VolumeRequestEnvelope {
                session_id: sess,
                seq,
                request: VolumeRequest::AcquireLease {
                    inode: last_ino,
                    mode: LeaseMode::Exclusive,
                },
            })
            .unwrap()
        {
            VolumeResponse::LeaseGranted { epoch, .. } => epoch,
            other => panic!("unexpected lease resp: {other:?}"),
        };
        let payload = vec![0xB0 + i; 4096];
        let (blob_id, _) = blob_store.put_data(&payload).unwrap();
        seq += 1;
        svcs[&leader1_id]
            .execute(VolumeRequestEnvelope {
                session_id: sess,
                seq,
                request: VolumeRequest::Publish {
                    inode: last_ino,
                    lease_epoch: epoch,
                    deltas: vec![ExtentDelta {
                        file_offset: 0,
                        len: 4096,
                        backing: ExtentBacking::Blob(BlobSlice {
                            blob_id,
                            offset: 0,
                            len: 4096,
                        }),
                    }],
                    mtime_unix_ms: 1_000 + u64::from(i),
                    expected_base_versions: None,
                },
            })
            .unwrap();
        seq += 1;
        svcs[&leader1_id]
            .execute(VolumeRequestEnvelope {
                session_id: sess,
                seq,
                request: VolumeRequest::ReleaseLease {
                    inode: last_ino,
                    epoch,
                },
            })
            .unwrap();
    }

    let compact_idx = logs[&leader1_id].applied_index();
    logs[&leader1_id].compact_up_to(compact_idx).unwrap();
    let leader_snap_deadline = Instant::now() + CATCHUP_TIMEOUT;
    while logs[&leader1_id].snapshot_index() < compact_idx {
        assert!(
            Instant::now() < leader_snap_deadline,
            "leader {leader1_id} did not publish snapshot_index >= {compact_idx} (snapshot_index={})",
            logs[&leader1_id].snapshot_index()
        );
        thread::sleep(Duration::from_millis(10));
    }

    // Restart Follower B with its mTLS identity at its original Raft address -> must catch up
    // via InstallSnapshot over mTLS 1.3!
    let follower_b_addr = members
        .iter()
        .find(|&&(id, _)| id == follower_b_id)
        .unwrap()
        .1;
    let follower_b_mtls = peer_mtls_cfgs
        .iter()
        .find(|(id, _)| *id == follower_b_id)
        .unwrap()
        .1
        .clone();
    let bound_b = BoundRaftNode::<VolumeRaftStateMachine>::bind_with_mtls(
        follower_b_addr,
        follower_b_mtls.clone(),
    )
    .expect("rebind follower B mTLS");
    let mut cfg_b = RaftConfig::new(
        follower_b_id,
        cluster_cfg.clone(),
        WalDurability::WriteOnly,
        Some(dir.path().join(format!("node-{follower_b_id}"))),
    )
    .with_peer_mtls(follower_b_mtls);
    cfg_b.lease_reads = true;
    let node_b =
        Arc::new(RaftNode::spawn(cfg_b, VolumeRaftStateMachine::new(), Some(bound_b)).unwrap());
    let catchup_deadline = Instant::now() + CATCHUP_TIMEOUT;
    while node_b.applied_index() < compact_idx || node_b.snapshot_index() < compact_idx {
        assert!(
            Instant::now() < catchup_deadline,
            "follower B did not catch up via mTLS InstallSnapshot (applied={}, snapshot_index={}, want={compact_idx})",
            node_b.applied_index(),
            node_b.snapshot_index()
        );
        thread::sleep(Duration::from_millis(25));
    }

    // Rogue node carrying a wrong-cluster SVID ("vol-other") must NOT be able to replicate or
    // receive entries from the mTLS cluster.
    let rogue_mtls = make_peer_mtls("vol-other", "rogue-1");
    let rogue_bound =
        BoundRaftNode::<VolumeRaftStateMachine>::bind_ephemeral_with_mtls(rogue_mtls.clone())
            .unwrap();
    let mut rogue_members = members.clone();
    rogue_members.push((99, rogue_bound.addr));
    let rogue_cluster = ClusterConfig::try_voters_only(rogue_members).unwrap();
    let rogue_cfg = RaftConfig::new(99, rogue_cluster, WalDurability::InMemory, None)
        .with_peer_mtls(rogue_mtls);
    let rogue_node =
        RaftNode::spawn(rogue_cfg, VolumeRaftStateMachine::new(), Some(rogue_bound)).unwrap();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        rogue_node.applied_index(),
        0,
        "rogue wrong-cluster node must never receive Raft state over mTLS"
    );
    assert!(!rogue_node.is_leader());
    rogue_node.kill();

    // Transfer leadership to Follower B and verify pre-opened VolumeService catches up
    // automatically on the very first execute() call!
    let log_b =
        Arc::new(RaftVolumeLog::from_node(Arc::clone(&node_b)).with_peer_addrs(peer_hints.clone()));
    let svc_b = Arc::new(
        VolumeService::open(
            Arc::clone(&blob_store),
            Arc::clone(&log_b) as Arc<dyn VolumeLog>,
            Arc::new(SystemClock),
            None,
            VolumeServiceConfig::default(),
        )
        .unwrap(),
    );
    logs[&leader1_id]
        .transfer_leadership(Some(follower_b_id), ELECTION_TIMEOUT)
        .unwrap();
    let deadline = Instant::now() + ELECTION_TIMEOUT;
    while !node_b.is_leader() || node_b.read_index().is_err() {
        assert!(
            Instant::now() < deadline,
            "follower B did not become leader"
        );
        thread::sleep(Duration::from_millis(25));
    }
    let info = svc_b
        .execute(VolumeRequestEnvelope {
            session_id: 0,
            seq: 1,
            request: VolumeRequest::GetVolumeInfo { volume_id: vol_id },
        })
        .unwrap();
    assert!(matches!(info, VolumeResponse::VolumeInfo { volume_id, .. } if volume_id == vol_id));
    assert_eq!(
        svc_b.read_file_bytes(vol_id, last_ino).unwrap(),
        vec![0xB5; 4096]
    );

    // Regression test: transfer leadership to pre-opened Follower A (still sitting at
    // last_applied_index == 0) and call on_leader_change() + tick_timeouts() BEFORE any
    // execute(). Both must sync prior-term state first rather than jumping last_applied_index
    // past unapplied entries.
    assert_eq!(svcs[&follower_a_id].last_applied_index(), 0);
    log_b
        .transfer_leadership(Some(follower_a_id), ELECTION_TIMEOUT)
        .unwrap();
    let deadline_a = Instant::now() + ELECTION_TIMEOUT;
    while !nodes[&follower_a_id].is_leader() || nodes[&follower_a_id].read_index().is_err() {
        assert!(
            Instant::now() < deadline_a,
            "follower A did not become leader"
        );
        thread::sleep(Duration::from_millis(25));
    }
    svcs[&follower_a_id]
        .on_leader_change()
        .expect("on_leader_change must sync and succeed on new leader");
    svcs[&follower_a_id]
        .tick_timeouts()
        .expect("tick_timeouts must succeed on new leader");
    let info_a = svcs[&follower_a_id]
        .execute(VolumeRequestEnvelope {
            session_id: 0,
            seq: 1,
            request: VolumeRequest::GetVolumeInfo { volume_id: vol_id },
        })
        .expect("prior-term volume must survive on_leader_change before first execute");
    assert!(matches!(info_a, VolumeResponse::VolumeInfo { volume_id, .. } if volume_id == vol_id));
    assert_eq!(
        svcs[&follower_a_id]
            .read_file_bytes(vol_id, last_ino)
            .unwrap(),
        vec![0xB5; 4096]
    );

    node_b.kill();
    for (_, n) in nodes {
        n.kill();
    }
}

// ---------------------------------------------------------------------------
// Test 3: Black-box 3-process `rvisor-infra-volume` CLI Raft cluster + auto compaction + failover
// ---------------------------------------------------------------------------

#[test]
fn cli_three_node_raft_cluster_compaction_leader_failover_and_restart() {
    let dir = temp_dir("cli-3node-raft");
    let blob_dir = dir.path().join("blobs");
    fs::create_dir_all(&blob_dir).unwrap();
    let bin = env!("CARGO_BIN_EXE_rvisor-infra-volume");

    let raft_files: Vec<PathBuf> = (1..=3)
        .map(|i| dir.path().join(format!("raft-{i}.addr")))
        .collect();
    let client_files: Vec<PathBuf> = (1..=3)
        .map(|i| dir.path().join(format!("client-{i}.addr")))
        .collect();
    let state_dirs: Vec<PathBuf> = (1..=3)
        .map(|i| dir.path().join(format!("state-{i}")))
        .collect();

    let spawn_node = |idx: usize, keep_raft_addr: Option<SocketAddr>| -> ChildGuard {
        let id = (idx + 1) as u64;
        let mut cmd = Command::new(bin);
        cmd.arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--state-dir")
            .arg(&state_dirs[idx])
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--addr-file")
            .arg(&client_files[idx])
            .arg("--raft-node-id")
            .arg(id.to_string())
            .arg("--raft-listen")
            .arg(
                keep_raft_addr
                    .map(|a| a.to_string())
                    .unwrap_or_else(|| "127.0.0.1:0".into()),
            )
            .arg("--raft-addr-file")
            .arg(&raft_files[idx])
            .arg("--durability")
            .arg("buffered")
            .arg("--raft-compact-every")
            .arg("4")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for other in 0..3 {
            if other == idx {
                continue;
            }
            cmd.arg("--raft-peer").arg(format!(
                "{}=@{},@{}",
                other + 1,
                raft_files[other].display(),
                client_files[other].display()
            ));
        }
        ChildGuard::new(cmd.spawn().expect("spawn rvisor-infra-volume"))
    };

    let mut procs: Vec<Option<ChildGuard>> = (0..3).map(|i| Some(spawn_node(i, None))).collect();
    let raft_addrs: Vec<SocketAddr> = raft_files
        .iter()
        .map(|p| wait_addr_file(p, ELECTION_TIMEOUT))
        .collect();
    let client_addrs: Vec<SocketAddr> = client_files
        .iter()
        .map(|p| wait_addr_file(p, ELECTION_TIMEOUT))
        .collect();

    // Give background peer client-addr resolver threads a brief moment to populate peer hints.
    let vol_id: VolumeId = 501;
    let (leader1_addr, resp) = call_any_leader(
        &client_addrs,
        None,
        VolumeRequestEnvelope {
            session_id: 0,
            seq: 1,
            request: VolumeRequest::CreateVolume {
                volume_id: vol_id,
                config: VolumeConfig::default(),
            },
        },
        ELECTION_TIMEOUT,
    );
    assert!(matches!(resp, VolumeResponse::VolumeCreated { volume_id, .. } if volume_id == vol_id));
    let leader1_idx = client_addrs
        .iter()
        .position(|&a| a == leader1_addr)
        .expect("leader1 in client_addrs");

    // Verify a follower rejects read-only GetVolumeInfo with NotLeader carrying leader1_addr!
    let follower_idx = (leader1_idx + 1) % 3;
    let hint_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut fc = VolumeClient::connect_tcp_timeout(client_addrs[follower_idx], IO_TIMEOUT)
            .expect("connect follower");
        match fc.call(0, 1, VolumeRequest::GetVolumeInfo { volume_id: vol_id }) {
            Err(VolumeError::NotLeader {
                leader_hint: Some(hint),
                ..
            }) if hint == leader1_addr.to_string() => break,
            Err(VolumeError::NotLeader { .. }) if Instant::now() < hint_deadline => {
                thread::sleep(Duration::from_millis(25));
            }
            other => {
                panic!("expected NotLeader with hint {leader1_addr} from follower, got: {other:?}")
            }
        }
    }

    // Open session and create + publish 5 files so `--raft-compact-every 4` triggers RVVR
    // snapshot compaction on disk.
    let (_, sess_resp) = call_any_leader(
        &client_addrs,
        None,
        VolumeRequestEnvelope {
            session_id: 0,
            seq: 2,
            request: VolumeRequest::OpenSession {
                volume_id: vol_id,
                tenant_id: 0,
                job_id: job(10),
                placement_epoch: PlacementEpoch(1),
                client_instance: 0,
                held_leases: vec![],
            },
        },
        ELECTION_TIMEOUT,
    );
    let session_id = match sess_resp {
        VolumeResponse::SessionOpened { session_id, .. } => session_id,
        other => panic!("expected SessionOpened, got {other:?}"),
    };

    let store = LocalDirStore::open(&blob_dir).unwrap();
    let mut seq = 0u64;
    let mut last_ino = ROOT_INODE;
    for i in 0..5u8 {
        seq += 1;
        let (_, r) = call_any_leader(
            &client_addrs,
            None,
            VolumeRequestEnvelope {
                session_id,
                seq,
                request: VolumeRequest::Create {
                    parent: ROOT_INODE,
                    name: format!("cli_{i}.dat"),
                    mode: 0o644,
                    uid: 0,
                    gid: 0,
                    exclusive: true,
                },
            },
            ELECTION_TIMEOUT,
        );
        last_ino = match r {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("expected Attr, got {other:?}"),
        };
        seq += 1;
        let (_, r) = call_any_leader(
            &client_addrs,
            None,
            VolumeRequestEnvelope {
                session_id,
                seq,
                request: VolumeRequest::AcquireLease {
                    inode: last_ino,
                    mode: LeaseMode::Exclusive,
                },
            },
            ELECTION_TIMEOUT,
        );
        let epoch = match r {
            VolumeResponse::LeaseGranted { epoch, .. } => epoch,
            other => panic!("expected LeaseGranted, got {other:?}"),
        };
        let (blob_id, _) = store.put_data(&vec![0xC0 + i; 4096]).unwrap();
        seq += 1;
        let _ = call_any_leader(
            &client_addrs,
            None,
            VolumeRequestEnvelope {
                session_id,
                seq,
                request: VolumeRequest::Publish {
                    inode: last_ino,
                    lease_epoch: epoch,
                    deltas: vec![ExtentDelta {
                        file_offset: 0,
                        len: 4096,
                        backing: ExtentBacking::Blob(BlobSlice {
                            blob_id,
                            offset: 0,
                            len: 4096,
                        }),
                    }],
                    mtime_unix_ms: 2_000 + u64::from(i),
                    expected_base_versions: None,
                },
            },
            ELECTION_TIMEOUT,
        );
        seq += 1;
        let _ = call_any_leader(
            &client_addrs,
            None,
            VolumeRequestEnvelope {
                session_id,
                seq,
                request: VolumeRequest::ReleaseLease {
                    inode: last_ino,
                    epoch,
                },
            },
            ELECTION_TIMEOUT,
        );
    }

    // Confirm background `--raft-compact-every 4` wrote an RVVR snapshot file on disk.
    let snap_path = state_dirs[leader1_idx].join("raft").join("raft.snap");
    let snap_deadline = Instant::now() + CATCHUP_TIMEOUT;
    while !snap_path.exists() {
        assert!(
            Instant::now() < snap_deadline,
            "expected automatic RVVR raft.snap compaction at {}",
            snap_path.display()
        );
        thread::sleep(Duration::from_millis(30));
    }

    // Kill Leader 1 and confirm one of the 2 surviving processes takes over leadership,
    // automatically catches up its long-running VolumeService, and serves both reads and writes!
    procs[leader1_idx].take().unwrap().kill_and_wait();
    let survivors: Vec<SocketAddr> = client_addrs
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != leader1_idx)
        .map(|(_, &a)| a)
        .collect();

    let (leader2_addr, info_resp) = call_any_leader(
        &survivors,
        None,
        VolumeRequestEnvelope {
            session_id: 0,
            seq: 100,
            request: VolumeRequest::GetVolumeInfo { volume_id: vol_id },
        },
        ELECTION_TIMEOUT,
    );
    assert!(survivors.contains(&leader2_addr));
    assert!(matches!(
        info_resp,
        VolumeResponse::VolumeInfo { volume_id, used_inodes, .. }
            if volume_id == vol_id && used_inodes >= 6
    ));

    // Verify we can read the last file's attribute AND create a post-failover file on Leader 2.
    let (_, attr_resp) = call_any_leader(
        &survivors,
        None,
        VolumeRequestEnvelope {
            session_id,
            seq: 101,
            request: VolumeRequest::Getattr { inode: last_ino },
        },
        ELECTION_TIMEOUT,
    );
    assert!(matches!(attr_resp, VolumeResponse::Getattr { attr, .. } if attr.size == 4096));

    seq += 1;
    let (_, post_create) = call_any_leader(
        &survivors,
        None,
        VolumeRequestEnvelope {
            session_id,
            seq,
            request: VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "post_failover.dat".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        },
        ELECTION_TIMEOUT,
    );
    assert!(matches!(post_create, VolumeResponse::Attr { .. }));

    // Restart the killed node from its on-disk state_dir at its original Raft address and confirm
    // it publishes a fresh client addr file and runs cleanly alongside the cluster.
    let _ = fs::remove_file(&client_files[leader1_idx]);
    procs[leader1_idx] = Some(spawn_node(leader1_idx, Some(raft_addrs[leader1_idx])));
    let rejoined_client = wait_addr_file(&client_files[leader1_idx], ELECTION_TIMEOUT);
    let mut rc = VolumeClient::connect_tcp_timeout(rejoined_client, IO_TIMEOUT)
        .expect("connect rejoined node");
    let rejoined_res = rc.call(0, 1, VolumeRequest::GetVolumeInfo { volume_id: vol_id });
    assert!(
        matches!(
            rejoined_res,
            Ok(VolumeResponse::VolumeInfo { volume_id, .. }) if volume_id == vol_id
        ) || matches!(rejoined_res, Err(VolumeError::NotLeader { .. })),
        "unexpected response from rejoined node: {rejoined_res:?}"
    );
}

// ---------------------------------------------------------------------------
// Test 4: Black-box 3-process `rvisor-infra-volume` CLI Raft + end-to-end SVID mTLS 1.3
// ---------------------------------------------------------------------------

#[test]
fn cli_three_node_raft_cluster_with_end_to_end_svid_mtls() {
    let dir = temp_dir("cli-3node-mtls");
    let blob_dir = dir.path().join("blobs");
    let pki_dir = dir.path().join("pki");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&pki_dir).unwrap();

    let now = now_unix_secs();
    let authority = new_authority(now);
    let trust_bundle = authority.trust_bundle_store();

    // Issue SVID PEMs for 3 volume cluster nodes.
    let mut node_pems = Vec::new();
    for id in 1..=3u64 {
        let svid = SvidId::from_role(
            TRUST_DOMAIN,
            &SvidRole::log(REGION, "vol-mtls", format!("node-{id}")),
        )
        .unwrap();
        let leaf = authority
            .issue_leaf(&svid, now, DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        node_pems.push(write_leaf_pem_files(
            &pki_dir,
            &format!("node-{id}"),
            &leaf,
            &authority,
        ));
    }

    // Issue authorized worker client SVID and unauthorized edge client SVID.
    let worker_svid =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-1")).unwrap();
    let worker_leaf = authority
        .issue_leaf(&worker_svid, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let worker_tls = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&worker_leaf).unwrap()),
        trust_bundle.clone(),
        PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Log]),
    )
    .unwrap();

    let edge_svid = SvidId::from_role(TRUST_DOMAIN, &SvidRole::edge(REGION, "edge-1")).unwrap();
    let edge_leaf = authority
        .issue_leaf(&edge_svid, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let edge_tls = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&edge_leaf).unwrap()),
        trust_bundle,
        PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Log]),
    )
    .unwrap();

    let sni = ServerName::try_from(DEFAULT_RAFT_TLS_SERVER_NAME).unwrap();
    let bin = env!("CARGO_BIN_EXE_rvisor-infra-volume");
    let raft_files: Vec<PathBuf> = (1..=3)
        .map(|i| dir.path().join(format!("raft-{i}.addr")))
        .collect();
    let client_files: Vec<PathBuf> = (1..=3)
        .map(|i| dir.path().join(format!("client-{i}.addr")))
        .collect();
    let state_dirs: Vec<PathBuf> = (1..=3)
        .map(|i| dir.path().join(format!("state-{i}")))
        .collect();

    let mut procs: Vec<Option<ChildGuard>> = (0..3)
        .map(|idx| {
            let (ref cert, ref key, ref bundle) = node_pems[idx];
            let mut cmd = Command::new(bin);
            cmd.arg("--blob-dir")
                .arg(&blob_dir)
                .arg("--state-dir")
                .arg(&state_dirs[idx])
                .arg("--listen")
                .arg("127.0.0.1:0")
                .arg("--addr-file")
                .arg(&client_files[idx])
                .arg("--raft-node-id")
                .arg((idx + 1).to_string())
                .arg("--raft-listen")
                .arg("127.0.0.1:0")
                .arg("--raft-addr-file")
                .arg(&raft_files[idx])
                .arg("--durability")
                .arg("buffered")
                .arg("--raft-compact-every")
                .arg("4")
                .arg("--tls-cert")
                .arg(cert)
                .arg("--tls-key")
                .arg(key)
                .arg("--tls-trust-bundle")
                .arg(bundle)
                .arg("--tls-trust-domain")
                .arg(TRUST_DOMAIN)
                .arg("--tls-region")
                .arg(REGION)
                .arg("--tls-cluster")
                .arg("vol-mtls")
                .arg("--tls-client-roles")
                .arg("worker")
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            for other in 0..3 {
                if other == idx {
                    continue;
                }
                cmd.arg("--raft-peer").arg(format!(
                    "{}=@{},@{}",
                    other + 1,
                    raft_files[other].display(),
                    client_files[other].display()
                ));
            }
            Some(ChildGuard::new(
                cmd.spawn().expect("spawn mTLS rvisor-infra-volume"),
            ))
        })
        .collect();

    let client_addrs: Vec<SocketAddr> = client_files
        .iter()
        .map(|p| wait_addr_file(p, ELECTION_TIMEOUT))
        .collect();

    // 1. Plaintext client MUST be rejected by mTLS RVVM listener.
    let mut plain_client =
        VolumeClient::connect_tcp_timeout(client_addrs[0], IO_TIMEOUT).expect("raw tcp connect");
    assert!(
        plain_client
            .call(0, 1, VolumeRequest::GetVolumeInfo { volume_id: 1 })
            .is_err(),
        "plaintext RVVM client must fail against mTLS server"
    );

    // 2. Wrong-role (`Edge`) mTLS client MUST be rejected (only `worker` allowed).
    let edge_res = VolumeClient::connect_tcp_tls_timeout(
        client_addrs[0],
        IO_TIMEOUT,
        sni.clone(),
        Arc::clone(&edge_tls),
    )
    .and_then(|mut c| c.call(0, 1, VolumeRequest::GetVolumeInfo { volume_id: 1 }));
    assert!(
        edge_res.is_err(),
        "unauthorized Edge SVID must be rejected by --tls-client-roles worker"
    );

    // 3. Authorized `Worker` mTLS client creates a volume, writes data, kills the leader, and
    // verifies failover over end-to-end mTLS 1.3 (both RVVM and Raft peer links!).
    let vol_id: VolumeId = 808;
    let (leader1_addr, resp) = call_any_leader(
        &client_addrs,
        Some((&sni, &worker_tls)),
        VolumeRequestEnvelope {
            session_id: 0,
            seq: 1,
            request: VolumeRequest::CreateVolume {
                volume_id: vol_id,
                config: VolumeConfig::default(),
            },
        },
        ELECTION_TIMEOUT,
    );
    assert!(matches!(resp, VolumeResponse::VolumeCreated { volume_id, .. } if volume_id == vol_id));
    let leader1_idx = client_addrs
        .iter()
        .position(|&a| a == leader1_addr)
        .unwrap();

    let (_, sess_resp) = call_any_leader(
        &client_addrs,
        Some((&sni, &worker_tls)),
        VolumeRequestEnvelope {
            session_id: 0,
            seq: 2,
            request: VolumeRequest::OpenSession {
                volume_id: vol_id,
                tenant_id: 0,
                job_id: job(88),
                placement_epoch: PlacementEpoch(1),
                client_instance: 0,
                held_leases: vec![],
            },
        },
        ELECTION_TIMEOUT,
    );
    let session_id = match sess_resp {
        VolumeResponse::SessionOpened { session_id, .. } => session_id,
        other => panic!("expected SessionOpened, got {other:?}"),
    };

    let (_, created) = call_any_leader(
        &client_addrs,
        Some((&sni, &worker_tls)),
        VolumeRequestEnvelope {
            session_id,
            seq: 1,
            request: VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "secret.bin".into(),
                mode: 0o600,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        },
        ELECTION_TIMEOUT,
    );
    let ino = match created {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };

    // Kill leader 1 and read back `secret.bin` from surviving mTLS leader!
    procs[leader1_idx].take().unwrap().kill_and_wait();
    let survivors: Vec<SocketAddr> = client_addrs
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != leader1_idx)
        .map(|(_, &a)| a)
        .collect();

    let (_, attr_after_failover) = call_any_leader(
        &survivors,
        Some((&sni, &worker_tls)),
        VolumeRequestEnvelope {
            session_id,
            seq: 2,
            request: VolumeRequest::Getattr { inode: ino },
        },
        ELECTION_TIMEOUT,
    );
    assert!(matches!(
        attr_after_failover,
        VolumeResponse::Getattr { attr, .. } if attr.inode == ino && (attr.mode & 0o777) == 0o600
    ));
}

#[test]
fn volume_client_tls_handshake_bounds_trickling_and_eof_peers() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;

    let now = now_unix_secs();
    let authority = new_authority(now);
    let worker_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "w-stall")).unwrap();
    let worker_leaf = authority
        .issue_leaf(&worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let worker_tls = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&worker_leaf).unwrap()),
        authority.trust_bundle_store(),
        PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Log]),
    )
    .unwrap();
    let sni = ServerName::try_from("rvisor-volume.internal").unwrap();

    // 1. Trickling peer that sends 1 incomplete TLS record byte (0x16) and stalls.
    let stall_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stall_addr = stall_listener.local_addr().unwrap();
    stall_listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let stall_thread = thread::spawn(move || {
        let mut held = Vec::new();
        while !stop_bg.load(Ordering::Relaxed) {
            match stall_listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                    let mut buf = [0u8; 512];
                    let _ = s.read(&mut buf);
                    let _ = s.write_all(&[0x16]);
                    let _ = s.flush();
                    held.push(s);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        drop(held);
    });

    // 2. Immediate-EOF peer that accepts TCP and immediately closes without sending bytes.
    let eof_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let eof_addr = eof_listener.local_addr().unwrap();
    eof_listener.set_nonblocking(true).unwrap();
    let stop_eof = Arc::clone(&stop);
    let eof_thread = thread::spawn(move || {
        while !stop_eof.load(Ordering::Relaxed) {
            match eof_listener.accept() {
                Ok((s, _)) => drop(s),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    struct StopGuard {
        stop: Arc<AtomicBool>,
        joins: Vec<thread::JoinHandle<()>>,
    }
    impl Drop for StopGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            for j in self.joins.drain(..) {
                let _ = j.join();
            }
        }
    }
    let _guard = StopGuard {
        stop,
        joins: vec![stall_thread, eof_thread],
    };

    // Trickling peer must time out promptly within bounded timeout (not loop indefinitely).
    let start = Instant::now();
    let err = VolumeClient::connect_tcp_tls_timeout(
        stall_addr,
        Duration::from_millis(250),
        sni.clone(),
        Arc::clone(&worker_tls),
    )
    .err()
    .expect("trickling TLS peer must time out");
    let elapsed = start.elapsed();
    assert!(
        matches!(err, VolumeError::Io(ref io_e) if io_e.kind() == std::io::ErrorKind::TimedOut),
        "expected Io(TimedOut), got {err:?}"
    );
    assert!(
        elapsed < Duration::from_millis(1500),
        "trickling TLS handshake exceeded timeout bound: elapsed={elapsed:?}"
    );

    // Immediate-EOF peer must fail promptly with EOF/connection error (never spin).
    let start = Instant::now();
    let err =
        VolumeClient::connect_tcp_tls_timeout(eof_addr, Duration::from_secs(2), sni, worker_tls)
            .err()
            .expect("immediate-EOF peer must fail TLS handshake");
    assert!(matches!(err, VolumeError::Io(_)), "got {err:?}");
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "immediate-EOF peer spun instead of failing immediately"
    );
}

#[test]
fn cli_mtls_live_pem_hot_reload_survives_bad_write_and_full_root_rotation() {
    let dir = temp_dir("mtls-live-reload");
    let now = now_unix_secs();
    let mut authority = new_authority(now);

    let server_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::log(REGION, "vol-reload", "node-1")).unwrap();
    let worker_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "w-reload")).unwrap();
    let wrong_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::log(REGION, "vol-other", "node-99")).unwrap();

    // Generation 1 credentials (Root G1).
    let server_leaf_g1 = authority
        .issue_leaf(&server_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let worker_leaf_g1 = authority
        .issue_leaf(&worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let g1_bundle = authority.trust_bundle_store().current();
    let g1_client_tls = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&worker_leaf_g1).unwrap()),
        TrustBundleStore::new((*g1_bundle).clone()),
        PeerPolicy::exact(server_id.clone()),
    )
    .unwrap();

    let (cert_path, key_path, bundle_path) =
        write_leaf_pem_files(dir.path(), "server", &server_leaf_g1, &authority);

    // Direct API checks: Duration::ZERO rejected; wrong-identity reload rejected fail-closed.
    let direct_mat =
        load_svid_from_pem_files(&cert_path, &key_path, &bundle_path, TRUST_DOMAIN).unwrap();
    assert!(
        direct_mat
            .spawn_pem_reloader(
                cert_path.clone(),
                key_path.clone(),
                bundle_path.clone(),
                Duration::ZERO,
            )
            .is_err(),
        "Duration::ZERO reload interval must fail closed"
    );
    let wrong_leaf_check = authority
        .issue_leaf(&wrong_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let (wc, wk, wb) =
        write_leaf_pem_files(dir.path(), "wrong-check", &wrong_leaf_check, &authority);
    assert!(
        direct_mat.reload_from_pem_files(&wc, &wk, &wb).is_err(),
        "reload_from_pem_files must reject changed SPIFFE identity"
    );

    // Regression: rotation occurring between `load_svid_from_pem_files` and `spawn_pem_reloader`
    // must still be picked up on the first poll tick (never masked by a premature fingerprint).
    {
        let mut race_auth = new_authority(now);
        let race_leaf_g1 = race_auth
            .issue_leaf(&server_id, now, DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        let (rc, rk, rb) =
            write_leaf_pem_files(dir.path(), "race-check", &race_leaf_g1, &race_auth);
        let race_mat = load_svid_from_pem_files(&rc, &rk, &rb, TRUST_DOMAIN).unwrap();
        let g1_anchor_der = race_mat.trust_bundle.current().anchors()[0].raw_der.clone();

        // Rotate on disk BEFORE spawning the reloader.
        race_auth
            .rotate_root(now, DEFAULT_ROOT_TTL_SECS, DEFAULT_INTERMEDIATE_TTL_SECS)
            .unwrap();
        let race_leaf_g2 = race_auth
            .issue_leaf(&server_id, now, DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        race_auth.retire_previous_root();
        let _ = write_leaf_pem_files(dir.path(), "race-check", &race_leaf_g2, &race_auth);

        let _reloader = race_mat
            .spawn_pem_reloader(rc, rk, rb, Duration::from_millis(15))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let cur = race_mat.trust_bundle.current();
            if cur.anchors().len() == 1 && cur.anchors()[0].raw_der != g1_anchor_der {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "rotation before spawn_pem_reloader was lost"
            );
            thread::sleep(Duration::from_millis(15));
        }
    }
    let blob_dir = dir.path().join("blobs");
    let state_dir = dir.path().join("state");
    let addr_file = dir.path().join("client.addr");

    let child = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-volume"))
        .args([
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--listen",
            "127.0.0.1:0",
            "--addr-file",
            addr_file.to_str().unwrap(),
            "--tls-cert",
            cert_path.to_str().unwrap(),
            "--tls-key",
            key_path.to_str().unwrap(),
            "--tls-trust-bundle",
            bundle_path.to_str().unwrap(),
            "--tls-trust-domain",
            TRUST_DOMAIN,
            "--tls-region",
            REGION,
            "--tls-reload-interval-ms",
            "25",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rvisor-infra-volume");
    let _guard = ChildGuard::new(child);

    let addr = wait_addr_file(&addr_file, Duration::from_secs(10));
    let sni = ServerName::try_from("rvisor-volume.internal").unwrap();

    // 1. G1 client succeeds before rotation.
    let mut c1 = VolumeClient::connect_tcp_tls_timeout(
        addr,
        IO_TIMEOUT,
        sni.clone(),
        Arc::clone(&g1_client_tls),
    )
    .expect("G1 mTLS connect");
    let resp = c1
        .call(
            0,
            1,
            VolumeRequest::CreateVolume {
                volume_id: 701,
                config: VolumeConfig::default(),
            },
        )
        .expect("CreateVolume under G1");
    assert!(matches!(resp, VolumeResponse::VolumeCreated { .. }));
    drop(c1);

    // 2. Corrupt key write + wrong SPIFFE identity write must both fail safe (G1 stays active).
    let saved_key = fs::read(&key_path).unwrap();
    fs::write(
        &key_path,
        "-----BEGIN PRIVATE KEY-----\ncorrupt\n-----END PRIVATE KEY-----\n",
    )
    .unwrap();
    thread::sleep(Duration::from_millis(80));
    let mut c_still_g1 = VolumeClient::connect_tcp_tls_timeout(
        addr,
        IO_TIMEOUT,
        sni.clone(),
        Arc::clone(&g1_client_tls),
    )
    .expect("G1 stays active after corrupt key write");
    assert!(matches!(
        c_still_g1
            .call(
                0,
                2,
                VolumeRequest::CreateVolume {
                    volume_id: 702,
                    config: VolumeConfig::default(),
                },
            )
            .unwrap(),
        VolumeResponse::VolumeCreated { .. }
    ));
    drop(c_still_g1);
    fs::write(&key_path, &saved_key).unwrap();

    let wrong_leaf = authority
        .issue_leaf(&wrong_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let _ = write_leaf_pem_files(dir.path(), "server", &wrong_leaf, &authority);
    thread::sleep(Duration::from_millis(80));
    // Server must still serve its original G1 cert (identity invariance).
    let c_still_orig = VolumeClient::connect_tcp_tls_timeout(
        addr,
        IO_TIMEOUT,
        sni.clone(),
        Arc::clone(&g1_client_tls),
    )
    .expect("original G1 cert remains active when wrong SPIFFE ID is written");
    drop(c_still_orig);

    // 3. Full Loop 1 Root CA rotation + Loop 2 leaf renewal + G1 retirement without restart.
    authority
        .rotate_root(now, DEFAULT_ROOT_TTL_SECS, DEFAULT_INTERMEDIATE_TTL_SECS)
        .unwrap();
    let server_leaf_g2 = authority
        .issue_leaf(&server_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let worker_leaf_g2 = authority
        .issue_leaf(&worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    authority.retire_previous_root();

    let g2_bundle = authority.trust_bundle_store().current();
    assert_eq!(g2_bundle.anchors().len(), 1, "only G2 root remains");
    let g2_client_tls = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&worker_leaf_g2).unwrap()),
        TrustBundleStore::new((*g2_bundle).clone()),
        PeerPolicy::exact(server_id),
    )
    .unwrap();

    // Overwrite on-disk PEMs with G2 leaf + G2-only trust bundle.
    let _ = write_leaf_pem_files(dir.path(), "server", &server_leaf_g2, &authority);

    // Poll until the running daemon hot-reloads G2 (no restart).
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match VolumeClient::connect_tcp_tls_timeout(
            addr,
            Duration::from_millis(500),
            sni.clone(),
            Arc::clone(&g2_client_tls),
        ) {
            Ok(mut c2) => {
                let resp = c2
                    .call(
                        0,
                        3,
                        VolumeRequest::CreateVolume {
                            volume_id: 703,
                            config: VolumeConfig::default(),
                        },
                    )
                    .expect("CreateVolume under G2 after hot-reload");
                assert!(matches!(resp, VolumeResponse::VolumeCreated { .. }));
                break;
            }
            Err(_) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(30));
            }
            Err(e) => panic!("G2 client did not succeed after live PEM hot-reload: {e:?}"),
        }
    }

    // Retired G1 client must now be rejected by the hot-reloaded daemon.
    let g1_rejected =
        VolumeClient::connect_tcp_tls_timeout(addr, Duration::from_secs(2), sni, g1_client_tls);
    assert!(
        g1_rejected.is_err(),
        "retired G1 client must be rejected after G2 trust-bundle hot-reload"
    );
}

#[cfg(unix)]
fn atomic_write_file(path: &Path, content: &str) {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp-{}-{seq}", std::process::id()));
    fs::write(&tmp, content).expect("write temp pem file");
    fs::rename(&tmp, path).expect("atomic rename pem file");
}

#[cfg(unix)]
fn write_leaf_pem_files_atomic(
    cert_path: &Path,
    key_path: &Path,
    bundle_path: &Path,
    leaf: &LeafSvid,
    authority: &TwoLoopAuthority,
) {
    let mut cert_pem = String::new();
    for cert in &leaf.cert_chain_der {
        cert_pem.push_str(&encode_pem("CERTIFICATE", cert.as_ref()));
    }
    atomic_write_file(cert_path, &cert_pem);
    atomic_write_file(
        key_path,
        &encode_pem("PRIVATE KEY", &leaf.private_key_pkcs8_der),
    );
    let mut bundle_pem = String::new();
    let bundle = authority.trust_bundle_store().current();
    for anchor in bundle.anchors() {
        bundle_pem.push_str(&encode_pem("CERTIFICATE", &anchor.raw_der));
    }
    atomic_write_file(bundle_path, &bundle_pem);
}

#[cfg(unix)]
fn send_sighup(child: &Child) {
    let status = Command::new("kill")
        .args(["-HUP", &child.id().to_string()])
        .status()
        .expect("invoke kill -HUP");
    assert!(status.success(), "kill -HUP failed: {status}");
}

#[cfg(unix)]
fn wait_stderr_occurrences(stderr_path: &Path, needle: &str, min_count: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let content = fs::read_to_string(stderr_path).unwrap_or_default();
        if content.matches(needle).count() >= min_count {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {min_count} occurrence(s) of {needle:?} in {}; stderr:\n{content}",
            stderr_path.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
#[test]
fn cli_three_node_mtls_raft_sighup_rotation_and_fail_safe() {
    let dir = temp_dir("cli-3node-sighup");
    let blob_dir = dir.path().join("blobs");
    fs::create_dir_all(&blob_dir).unwrap();
    let bin = env!("CARGO_BIN_EXE_rvisor-infra-volume");
    let now = now_unix_secs();
    let mut authority = new_authority(now);

    let cluster_name = "vol-sighup";
    let node_svids: Vec<SvidId> = (1..=3)
        .map(|i| {
            SvidId::from_role(
                TRUST_DOMAIN,
                &SvidRole::log(REGION, cluster_name, format!("node-{i}")),
            )
            .unwrap()
        })
        .collect();
    let worker_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "w-sighup")).unwrap();
    let wrong_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::log(REGION, "vol-other", "node-99")).unwrap();

    // Generation 1 PEM files for all 3 Raft nodes.
    let mut pem_triples: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::with_capacity(3);
    for (idx, svid) in node_svids.iter().enumerate() {
        let leaf = authority
            .issue_leaf(svid, now, DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        pem_triples.push(write_leaf_pem_files(
            dir.path(),
            &format!("node-{}", idx + 1),
            &leaf,
            &authority,
        ));
    }

    let worker_leaf_g1 = authority
        .issue_leaf(&worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let g1_bundle = authority.trust_bundle_store().current();
    let g1_cluster_tls = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&worker_leaf_g1).unwrap()),
        TrustBundleStore::new((*g1_bundle).clone()),
        PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Log]),
    )
    .unwrap();

    let raft_files: Vec<PathBuf> = (1..=3)
        .map(|i| dir.path().join(format!("raft-{i}.addr")))
        .collect();
    let client_files: Vec<PathBuf> = (1..=3)
        .map(|i| dir.path().join(format!("client-{i}.addr")))
        .collect();
    let state_dirs: Vec<PathBuf> = (1..=3)
        .map(|i| dir.path().join(format!("state-{i}")))
        .collect();
    let stderr_files: Vec<PathBuf> = (1..=3)
        .map(|i| dir.path().join(format!("node-{i}.stderr")))
        .collect();

    // Spawn 3-node mTLS Raft cluster with `--tls-reload-interval-ms 0` (polling disabled!).
    let mut procs: Vec<ChildGuard> = (0..3)
        .map(|idx| {
            let id = (idx + 1) as u64;
            let (ref cert_p, ref key_p, ref bundle_p) = pem_triples[idx];
            let stderr_file = fs::File::create(&stderr_files[idx]).expect("create stderr file");
            let mut cmd = Command::new(bin);
            cmd.arg("--blob-dir")
                .arg(&blob_dir)
                .arg("--state-dir")
                .arg(&state_dirs[idx])
                .arg("--listen")
                .arg("127.0.0.1:0")
                .arg("--addr-file")
                .arg(&client_files[idx])
                .arg("--raft-node-id")
                .arg(id.to_string())
                .arg("--raft-listen")
                .arg("127.0.0.1:0")
                .arg("--raft-addr-file")
                .arg(&raft_files[idx])
                .arg("--durability")
                .arg("buffered")
                .arg("--tls-cert")
                .arg(cert_p)
                .arg("--tls-key")
                .arg(key_p)
                .arg("--tls-trust-bundle")
                .arg(bundle_p)
                .arg("--tls-trust-domain")
                .arg(TRUST_DOMAIN)
                .arg("--tls-region")
                .arg(REGION)
                .arg("--tls-cluster")
                .arg(cluster_name)
                .arg("--tls-reload-interval-ms")
                .arg("0")
                .stdout(Stdio::null())
                .stderr(Stdio::from(stderr_file));
            for other in 0..3 {
                if other == idx {
                    continue;
                }
                cmd.arg("--raft-peer").arg(format!(
                    "{}=@{},@{}",
                    other + 1,
                    raft_files[other].display(),
                    client_files[other].display()
                ));
            }
            ChildGuard::new(cmd.spawn().expect("spawn mTLS rvisor-infra-volume node"))
        })
        .collect();

    for p in &raft_files {
        let _ = wait_addr_file(p, ELECTION_TIMEOUT);
    }
    let client_addrs: Vec<SocketAddr> = client_files
        .iter()
        .map(|p| wait_addr_file(p, ELECTION_TIMEOUT))
        .collect();
    let sni = ServerName::try_from(DEFAULT_RAFT_TLS_SERVER_NAME).unwrap();

    // 1. Verify G1 works across Raft quorum and exact leader SPIFFE identity.
    let (leader_addr, resp) = call_any_leader(
        &client_addrs,
        Some((&sni, &g1_cluster_tls)),
        VolumeRequestEnvelope {
            session_id: 0,
            seq: 1,
            request: VolumeRequest::CreateVolume {
                volume_id: 801,
                config: VolumeConfig::default(),
            },
        },
        ELECTION_TIMEOUT,
    );
    assert!(matches!(
        resp,
        VolumeResponse::VolumeCreated { volume_id: 801, .. }
    ));
    let leader_idx = client_addrs
        .iter()
        .position(|&a| a == leader_addr)
        .expect("leader in client_addrs");

    let g1_exact_leader_tls = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&worker_leaf_g1).unwrap()),
        TrustBundleStore::new((*g1_bundle).clone()),
        PeerPolicy::exact(node_svids[leader_idx].clone()),
    )
    .unwrap();
    let mut c_g1 = VolumeClient::connect_tcp_tls_timeout(
        leader_addr,
        IO_TIMEOUT,
        sni.clone(),
        Arc::clone(&g1_exact_leader_tls),
    )
    .expect("G1 exact-policy connect to leader");
    assert!(matches!(
        c_g1.call(0, 2, VolumeRequest::GetVolumeInfo { volume_id: 801 })
            .expect("G1 GetVolumeInfo"),
        VolumeResponse::VolumeInfo { volume_id: 801, .. }
    ));
    drop(c_g1);

    // 2. Full Loop 1 Root CA rotation + Loop 2 leaf renewal + G1 retirement on all 3 nodes.
    authority
        .rotate_root(now, DEFAULT_ROOT_TTL_SECS, DEFAULT_INTERMEDIATE_TTL_SECS)
        .unwrap();
    let mut g2_node_leaves = Vec::with_capacity(3);
    for svid in &node_svids {
        g2_node_leaves.push(
            authority
                .issue_leaf(svid, now, DEFAULT_LEAF_TTL_SECS)
                .unwrap(),
        );
    }
    let worker_leaf_g2 = authority
        .issue_leaf(&worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    authority.retire_previous_root();

    let g2_bundle = authority.trust_bundle_store().current();
    assert_eq!(g2_bundle.anchors().len(), 1, "only G2 root remains");

    for idx in 0..3 {
        let (ref cert_p, ref key_p, ref bundle_p) = pem_triples[idx];
        write_leaf_pem_files_atomic(cert_p, key_p, bundle_p, &g2_node_leaves[idx], &authority);
    }

    // Send SIGHUP to all 3 nodes and wait for every node to log successful reload.
    for guard in &procs {
        send_sighup(guard.0.as_ref().expect("running node"));
    }
    for stderr_path in &stderr_files {
        wait_stderr_occurrences(
            stderr_path,
            "reloaded SVID PEM on SIGHUP",
            1,
            Duration::from_secs(5),
        );
    }
    for (idx, guard) in procs.iter_mut().enumerate() {
        assert!(
            guard
                .0
                .as_mut()
                .expect("child")
                .try_wait()
                .expect("try_wait")
                .is_none(),
            "node {} must stay alive after SIGHUP",
            idx + 1
        );
    }

    // Verify G2 works on both RVVM (PeerPolicy::exact) and Raft peer links (committed write).
    let g2_cluster_tls = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&worker_leaf_g2).unwrap()),
        TrustBundleStore::new((*g2_bundle).clone()),
        PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Log]),
    )
    .unwrap();
    let (g2_leader_addr, resp2) = call_any_leader(
        &client_addrs,
        Some((&sni, &g2_cluster_tls)),
        VolumeRequestEnvelope {
            session_id: 0,
            seq: 3,
            request: VolumeRequest::CreateVolume {
                volume_id: 802,
                config: VolumeConfig::default(),
            },
        },
        ELECTION_TIMEOUT,
    );
    assert!(matches!(
        resp2,
        VolumeResponse::VolumeCreated { volume_id: 802, .. }
    ));
    let g2_leader_idx = client_addrs
        .iter()
        .position(|&a| a == g2_leader_addr)
        .expect("g2 leader in client_addrs");

    let g2_exact_leader_tls = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&worker_leaf_g2).unwrap()),
        TrustBundleStore::new((*g2_bundle).clone()),
        PeerPolicy::exact(node_svids[g2_leader_idx].clone()),
    )
    .unwrap();
    let mut c_g2 = VolumeClient::connect_tcp_tls_timeout(
        g2_leader_addr,
        IO_TIMEOUT,
        sni.clone(),
        Arc::clone(&g2_exact_leader_tls),
    )
    .expect("G2 exact-policy connect to leader");
    assert!(matches!(
        c_g2.call(
            0,
            4,
            VolumeRequest::CreateVolume {
                volume_id: 803,
                config: VolumeConfig::default(),
            },
        )
        .expect("G2 committed CreateVolume"),
        VolumeResponse::VolumeCreated { volume_id: 803, .. }
    ));
    drop(c_g2);

    // Retired G1 client must now be rejected.
    assert!(
        VolumeClient::connect_tcp_tls_timeout(
            g2_leader_addr,
            Duration::from_secs(2),
            sni.clone(),
            g1_exact_leader_tls,
        )
        .is_err(),
        "retired G1 client must be rejected after SIGHUP rotation to G2"
    );

    // 3. Corrupt PEM on leader + SIGHUP -> stays alive, logs failure, keeps serving G2.
    let (ref l_cert, ref l_key, ref l_bundle) = pem_triples[g2_leader_idx];
    let saved_g2_key = fs::read_to_string(l_key).unwrap();
    atomic_write_file(
        l_key,
        "-----BEGIN PRIVATE KEY-----\ncorrupt-key\n-----END PRIVATE KEY-----\n",
    );
    send_sighup(procs[g2_leader_idx].0.as_ref().expect("leader child"));
    wait_stderr_occurrences(
        &stderr_files[g2_leader_idx],
        "SIGHUP SVID PEM reload failed",
        1,
        Duration::from_secs(5),
    );
    assert!(
        procs[g2_leader_idx]
            .0
            .as_mut()
            .expect("leader child")
            .try_wait()
            .expect("try_wait")
            .is_none(),
        "leader must stay alive after corrupt PEM SIGHUP"
    );
    let mut c_after_corrupt = VolumeClient::connect_tcp_tls_timeout(
        g2_leader_addr,
        IO_TIMEOUT,
        sni.clone(),
        Arc::clone(&g2_exact_leader_tls),
    )
    .expect("leader keeps serving G2 after corrupt PEM SIGHUP");
    assert!(matches!(
        c_after_corrupt
            .call(
                0,
                5,
                VolumeRequest::CreateVolume {
                    volume_id: 804,
                    config: VolumeConfig::default(),
                },
            )
            .expect("committed write after corrupt PEM SIGHUP"),
        VolumeResponse::VolumeCreated { volume_id: 804, .. }
    ));
    drop(c_after_corrupt);
    atomic_write_file(l_key, &saved_g2_key);

    // 4. Valid G2-signed PEM with WRONG SPIFFE ID on leader + SIGHUP -> rejected, keeps G2.
    let wrong_leaf_g2 = authority
        .issue_leaf(&wrong_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    write_leaf_pem_files_atomic(l_cert, l_key, l_bundle, &wrong_leaf_g2, &authority);
    send_sighup(procs[g2_leader_idx].0.as_ref().expect("leader child"));
    wait_stderr_occurrences(
        &stderr_files[g2_leader_idx],
        "SIGHUP SVID PEM reload failed",
        2,
        Duration::from_secs(5),
    );
    assert!(
        procs[g2_leader_idx]
            .0
            .as_mut()
            .expect("leader child")
            .try_wait()
            .expect("try_wait")
            .is_none(),
        "leader must stay alive after wrong-SPIFFE-ID SIGHUP"
    );
    let mut c_after_wrong =
        VolumeClient::connect_tcp_tls_timeout(g2_leader_addr, IO_TIMEOUT, sni, g2_exact_leader_tls)
            .expect("leader keeps serving exact G2 identity after wrong-SPIFFE-ID SIGHUP");
    assert!(matches!(
        c_after_wrong
            .call(
                0,
                6,
                VolumeRequest::CreateVolume {
                    volume_id: 805,
                    config: VolumeConfig::default(),
                },
            )
            .expect("committed write after wrong-SPIFFE-ID SIGHUP"),
        VolumeResponse::VolumeCreated { volume_id: 805, .. }
    ));
}

#[test]
fn raft_cli_refuses_v1_wal_state_dir_at_startup_before_listening() {
    let tmp = temp_dir("raft-v1-wal-refuse");
    let blob_dir = tmp.path().join("blobs");
    let state_dir = tmp.path().join("state");
    let raft_dir = state_dir.join("raft");
    fs::create_dir_all(&blob_dir).unwrap();

    // Seed a Raft WAL containing a legacy LOG_CMD_VERSION == 1 Normal entry at index 1.
    let mut v1_payload = Vec::new();
    v1_payload.extend_from_slice(&1u16.to_le_bytes()); // unsupported LOG_CMD_VERSION == 1
    v1_payload.push(1u8); // CreateVolume tag
    v1_payload.extend_from_slice(&42u64.to_le_bytes());
    {
        let (mut wal, _) = RaftWal::open_and_recover(&raft_dir, WalDurability::Fdatasync).unwrap();
        let req = PersistRequest {
            persist_id: 1,
            hard_state: Some(HardState {
                term: rvisor_protocol::LeaderTerm(1),
                voted_for: Some(1),
            }),
            truncate_after: None,
            entries: vec![RaftLogEntry {
                index: 1,
                term: rvisor_protocol::LeaderTerm(1),
                kind: EntryKind::Normal,
                payload: v1_payload,
            }],
            snapshot: None,
            snapshot_suffix: Vec::new(),
        };
        wal.apply_persist_group(&[req]).unwrap();
    }

    let vol_bin = env!("CARGO_BIN_EXE_rvisor-infra-volume");
    let mut child_guard = ChildGuard(Some(
        Command::new(vol_bin)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--state-dir")
            .arg(&state_dir)
            .arg("--raft-node-id")
            .arg("1")
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--raft-listen")
            .arg("127.0.0.1:0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-infra-volume binary"),
    ));

    let deadline = Instant::now() + Duration::from_secs(5);
    let exited = loop {
        if let Some(status) = child_guard
            .0
            .as_mut()
            .expect("child")
            .try_wait()
            .expect("try_wait")
        {
            break Some(status);
        }
        if Instant::now() >= deadline {
            break None;
        }
        thread::sleep(Duration::from_millis(20));
    };

    if exited.is_none() {
        let mut child = child_guard.0.take().expect("child");
        let _ = child.kill();
        let out = child.wait_with_output().unwrap();
        panic!(
            "rvisor-infra-volume did not refuse v1 Raft WAL at startup! stdout={:?} stderr={:?}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let out = child_guard
        .0
        .take()
        .expect("child")
        .wait_with_output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "expected non-zero exit for v1 Raft WAL, got status {:?}, stdout={stdout:?}, stderr={stderr:?}",
        out.status
    );
    assert!(
        !stdout.contains("listening="),
        "must refuse before printing listening=, got stdout={stdout:?}"
    );
    assert!(
        stderr.contains("index 1") && stderr.contains("version 1"),
        "stderr must name index 1 and version 1, got: {stderr:?}"
    );
}

#[test]
fn cli_raft_node_without_state_dir_fails_closed_unless_durability_memory() {
    let dir = temp_dir("raft-no-state-dir");
    let blob_dir = dir.path().join("blobs");
    let bin = env!("CARGO_BIN_EXE_rvisor-infra-volume");

    // 1. --raft-node-id without --state-dir and without --durability memory must fail closed.
    let out = Command::new(bin)
        .arg("--blob-dir")
        .arg(&blob_dir)
        .arg("--raft-node-id")
        .arg("1")
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--raft-listen")
        .arg("127.0.0.1:0")
        .stdin(Stdio::null())
        .output()
        .expect("run rvisor-infra-volume without --state-dir");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "expected non-zero exit when --state-dir is omitted without --durability memory, got {:?}",
        out.status
    );
    assert!(
        stderr.contains("--state-dir") && stderr.contains("--durability memory"),
        "stderr must explain --state-dir / --durability memory requirement, got: {stderr:?}"
    );

    // 2. Passing --durability memory explicitly allows Raft mode without --state-dir to start cleanly.
    let addr_file = dir.path().join("listen.addr");
    let raft_addr_file = dir.path().join("raft.addr");
    let _child = ChildGuard::new(
        Command::new(bin)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--raft-node-id")
            .arg("1")
            .arg("--durability")
            .arg("memory")
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--addr-file")
            .arg(&addr_file)
            .arg("--raft-listen")
            .arg("127.0.0.1:0")
            .arg("--raft-addr-file")
            .arg(&raft_addr_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn rvisor-infra-volume with --durability memory"),
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    let listen_addr: SocketAddr = loop {
        if let Ok(text) = fs::read_to_string(&addr_file)
            && let Ok(addr) = text.trim().parse::<SocketAddr>()
        {
            break addr;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for --durability memory Raft server addr file"
        );
        thread::sleep(Duration::from_millis(20));
    };

    let mut client = VolumeClient::connect_tcp(listen_addr).expect("connect to memory raft server");
    assert_eq!(client.handshake().unwrap(), VOLUME_PROTO_VERSION);
    let create_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match client.call(
            0,
            0,
            VolumeRequest::CreateVolume {
                volume_id: 501,
                config: VolumeConfig::default(),
            },
        ) {
            Ok(VolumeResponse::VolumeCreated { .. }) => break,
            Err(VolumeError::NotLeader { .. }) if Instant::now() < create_deadline => {
                thread::sleep(Duration::from_millis(25));
            }
            other => {
                panic!("unexpected CreateVolume result on --durability memory Raft node: {other:?}")
            }
        }
    }
}
