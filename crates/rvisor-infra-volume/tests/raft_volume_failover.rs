#![forbid(unsafe_code)]

//! Real 3-node `RaftVolumeLog` + `VolumeService` failover regression tests and
//! `--release` 3-trial local / remote multi-VM benchmark harness (M9 C1/V6).
//!
//! - Default suite (`cargo test -p rvisor-infra-volume --test raft_volume_failover`):
//!   1. `raft_3node_volume_commit_leader_failover_and_stale_leader_rejection`
//!   2. `raft_3node_volume_rejoined_node_catches_up_and_can_serve_after_second_failover`
//!   3. `raft_3node_volume_server_tcp_failover_client_retries_to_new_leader`
//! - Ignored benchmark (`cargo test --release -p rvisor-infra-volume --test raft_volume_failover -- --ignored --nocapture --test-threads=1`):
//!   - Local loopback mode (default when `RVISOR_VOLUME_BENCH_ADDR` and
//!     `RVISOR_VOLUME_CLUSTER_ADDRS` are unset): 3 interleaved trials comparing
//!     `LocalWalVolumeLog` vs 3-node `RaftVolumeLog` (`WalDurability::Fdatasync`),
//!     plus 3-trial leader-kill failover recovery latency.
//!   - Remote multi-VM mode (when `RVISOR_VOLUME_BENCH_ADDR` or
//!     `RVISOR_VOLUME_CLUSTER_ADDRS` is set): connects `VolumeClient` over TCP to
//!     the remote `VolumeServer`(s) and runs the same 3-trial commit workload.

use std::collections::HashMap;
use std::fs;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::{BlobSlice, BlobStore, LocalDirStore};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, NoopStateMachine, RaftConfig, RaftError, RaftNode,
    ReplicatedLog, WalDurability,
};
use rvisor_infra_volume::{
    BoundAddress, EXTENT_ALIGN, ExtentBacking, ExtentDelta, HeldLease, InodeId, LeaseMode,
    ListenEndpoint, LocalWalVolumeLog, ManualClock, ROOT_INODE, RaftVolumeLog, SessionId,
    SystemClock, VOLUME_PROTO_VERSION, VolumeClient, VolumeConfig, VolumeError, VolumeId,
    VolumeLog, VolumeRequest, VolumeRequestEnvelope, VolumeResponse, VolumeServer,
    VolumeServerHandle, VolumeService, VolumeServiceConfig,
};
use rvisor_protocol::{BlobClass, BlobId, BlobTag, HashAlgorithm, JobId, PlacementEpoch};

const ELECTION_TIMEOUT: Duration = Duration::from_secs(15);
const CATCHUP_TIMEOUT: Duration = Duration::from_secs(15);

// ---------------------------------------------------------------------------
// Isolation & RAII guards
// ---------------------------------------------------------------------------

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-raft-vol-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Real 3-node loopback TCP `RaftNode<NoopStateMachine>` cluster with RAII
/// shutdown and temp directory cleanup.
///
/// Field order matters: `nodes` is declared before `_temp_dir` so all Raft
/// threads stop and release WAL files before the directory is deleted.
struct RaftVolumeCluster {
    durability: WalDurability,
    addrs: HashMap<NodeId, SocketAddr>,
    nodes: HashMap<NodeId, Arc<RaftNode<NoopStateMachine>>>,
    blob_store: Arc<LocalDirStore>,
    temp_dir: TempDirGuard,
}

impl RaftVolumeCluster {
    fn start_3node(label: &str, durability: WalDurability) -> Self {
        let temp_dir = TempDirGuard::new(label);
        let blob_store = Arc::new(
            LocalDirStore::open(temp_dir.path().join("blobs")).expect("open shared LocalDirStore"),
        );

        let ids: [NodeId; 3] = [1, 2, 3];
        let mut bounds: Vec<BoundRaftNode<NoopStateMachine>> = Vec::with_capacity(3);
        let mut addr_list: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(3);
        let mut addrs = HashMap::new();
        for &id in &ids {
            let b = BoundRaftNode::bind_ephemeral().expect("bind ephemeral raft listener");
            addr_list.push((id, b.addr));
            addrs.insert(id, b.addr);
            bounds.push(b);
        }

        let cfg = ClusterConfig::voters_only(addr_list);
        let mut nodes = HashMap::new();
        for (id, b) in ids.into_iter().zip(bounds) {
            let state_dir = if durability == WalDurability::InMemory {
                None
            } else {
                Some(temp_dir.path().join(format!("node-{id}")))
            };
            let raft_cfg = RaftConfig::new(id, cfg.clone(), durability, state_dir);
            let node =
                RaftNode::spawn(raft_cfg, NoopStateMachine, Some(b)).expect("spawn raft node");
            nodes.insert(id, Arc::new(node));
        }

        let cluster = Self {
            durability,
            addrs,
            nodes,
            blob_store,
            temp_dir,
        };
        let leader = cluster
            .wait_for_leader(ELECTION_TIMEOUT, None)
            .expect("initial 3-node Raft leader elected");
        wait_read_index(&leader, ELECTION_TIMEOUT);
        cluster
    }

    fn cluster_config(&self) -> ClusterConfig {
        let mut pairs: Vec<(NodeId, SocketAddr)> =
            self.addrs.iter().map(|(&id, &addr)| (id, addr)).collect();
        pairs.sort_by_key(|(id, _)| *id);
        ClusterConfig::voters_only(pairs)
    }

    fn wait_for_leader(
        &self,
        timeout: Duration,
        exclude: Option<NodeId>,
    ) -> Option<Arc<RaftNode<NoopStateMachine>>> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let candidate = self
                .nodes
                .iter()
                .filter(|&(&id, n)| Some(id) != exclude && !n.is_stopped() && n.is_leader())
                .map(|(_, n)| n)
                .max_by_key(|n| n.leader_term())
                .cloned();
            if let Some(leader) = candidate {
                return Some(leader);
            }
            thread::sleep(Duration::from_millis(5));
        }
        None
    }

    fn follower_of(&self, leader_id: NodeId) -> Arc<RaftNode<NoopStateMachine>> {
        self.nodes
            .iter()
            .find(|&(&id, n)| id != leader_id && !n.is_stopped() && !n.is_leader())
            .map(|(_, n)| Arc::clone(n))
            .expect("at least one live follower")
    }

    /// Kill `node_id` and remove its `Arc` so its listener socket is released
    /// (allowing a clean restart on the exact same address later).
    fn kill_node(&mut self, node_id: NodeId) {
        if let Some(node) = self.nodes.remove(&node_id) {
            node.kill();
            drop(node);
        }
    }

    /// Restart a previously killed node from its original `state_dir` and TCP address.
    fn restart_node(&mut self, node_id: NodeId) -> Arc<RaftNode<NoopStateMachine>> {
        let addr = self.addrs[&node_id];
        let cfg = self.cluster_config();
        let state_dir = if self.durability == WalDurability::InMemory {
            None
        } else {
            Some(self.temp_dir.path().join(format!("node-{node_id}")))
        };

        // Brief retry on bind in case the kernel is still tearing down the closed listener.
        let deadline = Instant::now() + Duration::from_secs(5);
        let bound = loop {
            match BoundRaftNode::bind(addr) {
                Ok(b) => break b,
                Err(e) if Instant::now() < deadline => {
                    let _ = e;
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("failed to rebind restarted node {node_id} at {addr}: {e}"),
            }
        };

        let raft_cfg = RaftConfig::new(node_id, cfg, self.durability, state_dir);
        let node = Arc::new(
            RaftNode::spawn(raft_cfg, NoopStateMachine, Some(bound))
                .expect("restart raft node from persisted WAL"),
        );
        self.nodes.insert(node_id, Arc::clone(&node));
        node
    }

    fn wait_caught_up(&self, node_id: NodeId, min_index: u64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(node) = self.nodes.get(&node_id)
                && node.commit_index() >= min_index
                && node.applied_index() >= min_index
            {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let (ci, ai) = self
            .nodes
            .get(&node_id)
            .map(|n| (n.commit_index(), n.applied_index()))
            .unwrap_or((0, 0));
        panic!(
            "node {node_id} did not catch up to index {min_index} within {timeout:?} \
             (commit_index={ci}, applied_index={ai})"
        );
    }

    fn open_volume_service(
        &self,
        node: Arc<RaftNode<NoopStateMachine>>,
        clock: Arc<ManualClock>,
    ) -> VolumeService {
        let vol_log: Arc<dyn VolumeLog> = Arc::new(RaftVolumeLog::new(node));
        VolumeService::open(
            self.blob_store.clone(),
            vol_log,
            clock,
            None,
            VolumeServiceConfig::default(),
        )
        .expect("open VolumeService over RaftVolumeLog")
    }
}

impl Drop for RaftVolumeCluster {
    fn drop(&mut self) {
        for node in self.nodes.values() {
            node.shutdown();
        }
    }
}

/// Complete the Raft `read_index()` linearizable barrier on a newly elected leader
/// before opening `VolumeService` / calling `replay_from(1)` (per `RaftVolumeLog` contract).
fn wait_read_index(leader: &Arc<RaftNode<NoopStateMachine>>, timeout: Duration) -> u64 {
    let deadline = Instant::now() + timeout;
    loop {
        match leader.read_index_with_timeout(Duration::from_secs(2)) {
            Ok(idx) => return idx,
            Err(RaftError::NotLeader { .. } | RaftError::Timeout) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!(
                "leader {} failed read_index barrier within {timeout:?}: {e}",
                leader.node_id()
            ),
        }
    }
}

// ---------------------------------------------------------------------------
// Volume operation helpers
// ---------------------------------------------------------------------------

fn job(seq: u64) -> JobId {
    JobId::new(1, seq)
}

fn call_svc(
    svc: &VolumeService,
    session_id: SessionId,
    seq: u64,
    request: VolumeRequest,
) -> Result<VolumeResponse, VolumeError> {
    svc.execute(VolumeRequestEnvelope {
        session_id,
        seq,
        request,
    })
}

fn put_extent(store: &dyn BlobStore, file_offset: u64, bytes: &[u8]) -> ExtentDelta {
    let (blob_id, _) = store.put_data(bytes).expect("put_data");
    ExtentDelta {
        file_offset,
        len: bytes.len() as u64,
        backing: ExtentBacking::Blob(BlobSlice {
            blob_id,
            offset: 0,
            len: bytes.len() as u32,
        }),
    }
}

fn aligned_payload(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i % 251) as u8))
        .collect()
}

fn create_and_write_file(
    svc: &VolumeService,
    session_id: SessionId,
    seq: &mut u64,
    parent: InodeId,
    name: &str,
    data: &[u8],
    mtime_ms: u64,
) -> InodeId {
    *seq += 1;
    let ino = match call_svc(
        svc,
        session_id,
        *seq,
        VolumeRequest::Create {
            parent,
            name: name.into(),
            mode: 0o644,
            uid: 1000,
            gid: 1000,
            exclusive: true,
        },
    )
    .expect("create file")
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected Create response: {other:?}"),
    };

    *seq += 1;
    let epoch = match call_svc(
        svc,
        session_id,
        *seq,
        VolumeRequest::AcquireLease {
            inode: ino,
            mode: LeaseMode::Exclusive,
        },
    )
    .expect("acquire exclusive lease")
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected AcquireLease response: {other:?}"),
    };

    let delta = put_extent(svc.blob_store().as_ref(), 0, data);
    *seq += 1;
    match call_svc(
        svc,
        session_id,
        *seq,
        VolumeRequest::Publish {
            inode: ino,
            lease_epoch: epoch,
            deltas: vec![delta],
            mtime_unix_ms: mtime_ms,
            expected_base_versions: None,
        },
    )
    .expect("publish file data")
    {
        VolumeResponse::Publish { new_size, .. } => assert_eq!(new_size, data.len() as u64),
        other => panic!("unexpected Publish response: {other:?}"),
    }

    *seq += 1;
    call_svc(
        svc,
        session_id,
        *seq,
        VolumeRequest::ReleaseLease { inode: ino, epoch },
    )
    .expect("release exclusive lease");

    ino
}

fn mkdir_in(
    svc: &VolumeService,
    session_id: SessionId,
    seq: &mut u64,
    parent: InodeId,
    name: &str,
) -> InodeId {
    *seq += 1;
    match call_svc(
        svc,
        session_id,
        *seq,
        VolumeRequest::Mkdir {
            parent,
            name: name.into(),
            mode: 0o755,
            uid: 1000,
            gid: 1000,
        },
    )
    .expect("mkdir")
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected Mkdir response: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Test 1: 3-node RaftVolumeLog commit, leader failover & stale/follower rejection
// ---------------------------------------------------------------------------

#[test]
fn raft_3node_volume_commit_leader_failover_and_stale_leader_rejection() {
    let mut cluster = RaftVolumeCluster::start_3node("failover-basic", WalDurability::Fdatasync);
    let clock = Arc::new(ManualClock::new(10_000));

    let leader1 = cluster
        .wait_for_leader(ELECTION_TIMEOUT, None)
        .expect("initial leader");
    let leader1_id = leader1.node_id();
    let term1 = leader1.leader_term();

    // Follower must reject writes with VolumeError::NotLeader even before failover.
    let pre_follower = cluster.follower_of(leader1_id);
    let pre_follower_log = RaftVolumeLog::new(Arc::clone(&pre_follower));
    let pre_err = pre_follower_log
        .append(b"unauthorized-follower-write")
        .expect_err("follower must reject append");
    assert!(
        matches!(pre_err, VolumeError::NotLeader { .. }),
        "expected VolumeError::NotLeader on follower, got: {pre_err:?}"
    );

    let svc1 = cluster.open_volume_service(Arc::clone(&leader1), Arc::clone(&clock));
    let vol_id: VolumeId = 42;
    svc1.create_volume(vol_id, VolumeConfig::default())
        .expect("create volume on leader 1");

    let (sess1, opened_term1, _) = svc1
        .open_session(vol_id, 0, job(1), PlacementEpoch(1), vec![])
        .expect("open session on leader 1");
    assert_eq!(opened_term1, term1);

    let mut seq1 = 0u64;
    let docs_dir = mkdir_in(&svc1, sess1, &mut seq1, ROOT_INODE, "docs");
    let nested_dir = mkdir_in(&svc1, sess1, &mut seq1, docs_dir, "nested");

    let alpha_bytes = aligned_payload(0x11, EXTENT_ALIGN as usize);
    let beta_bytes = aligned_payload(0x22, (EXTENT_ALIGN * 2) as usize);
    let gamma_bytes = aligned_payload(0x33, EXTENT_ALIGN as usize);

    let alpha_ino = create_and_write_file(
        &svc1,
        sess1,
        &mut seq1,
        docs_dir,
        "alpha.txt",
        &alpha_bytes,
        10_100,
    );
    let beta_ino = create_and_write_file(
        &svc1,
        sess1,
        &mut seq1,
        nested_dir,
        "beta.bin",
        &beta_bytes,
        10_200,
    );
    let gamma_ino = create_and_write_file(
        &svc1,
        sess1,
        &mut seq1,
        ROOT_INODE,
        "gamma.dat",
        &gamma_bytes,
        10_300,
    );

    // Take an O(1) snapshot before acquiring active leases.
    let (snap1_id, snap1_root, _) = svc1
        .snapshot_volume(vol_id, false)
        .expect("snapshot on leader 1");

    // Acquire and verify an Exclusive lease on alpha_ino and a Shared lease on beta_ino.
    seq1 += 1;
    let alpha_lease_epoch = match call_svc(
        &svc1,
        sess1,
        seq1,
        VolumeRequest::AcquireLease {
            inode: alpha_ino,
            mode: LeaseMode::Exclusive,
        },
    )
    .expect("acquire exclusive lease on alpha")
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected lease response: {other:?}"),
    };
    seq1 += 1;
    let beta_lease_epoch = match call_svc(
        &svc1,
        sess1,
        seq1,
        VolumeRequest::AcquireLease {
            inode: beta_ino,
            mode: LeaseMode::SharedWrite,
        },
    )
    .expect("acquire shared lease on beta")
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected lease response: {other:?}"),
    };
    assert!(alpha_lease_epoch > 0);
    assert!(beta_lease_epoch > 0);

    // Verify writable shared mmap is allowed for the exclusive holder before failover.
    seq1 += 1;
    match call_svc(
        &svc1,
        sess1,
        seq1,
        VolumeRequest::CheckWritableSharedMmap { inode: alpha_ino },
    )
    .expect("check mmap before failover")
    {
        VolumeResponse::WritableSharedMmapAllowed {
            allowed,
            holder_epoch,
        } => {
            assert!(allowed);
            assert_eq!(holder_epoch, Some(alpha_lease_epoch));
        }
        other => panic!("unexpected mmap check response: {other:?}"),
    }

    // Kill leader 1 and wait for the surviving 2-node quorum to elect a new leader.
    drop(svc1);
    drop(leader1);
    cluster.kill_node(leader1_id);

    let leader2 = cluster
        .wait_for_leader(ELECTION_TIMEOUT, Some(leader1_id))
        .expect("surviving 2-node quorum elects new leader");
    let leader2_id = leader2.node_id();
    let term2 = leader2.leader_term();
    assert_ne!(leader2_id, leader1_id);
    assert!(
        term2 > term1,
        "new leader term {} must exceed old term {}",
        term2.0,
        term1.0
    );

    // Complete Raft read_index barrier before opening VolumeService on leader 2.
    wait_read_index(&leader2, ELECTION_TIMEOUT);
    let svc2 = cluster.open_volume_service(Arc::clone(&leader2), Arc::clone(&clock));
    let changed_term = svc2.on_leader_change().expect("on_leader_change");
    assert_eq!(changed_term, term2);

    // Verify volume, directories, files, extent bytes, snapshot, and leases survived intact!
    assert_eq!(
        svc2.read_file_bytes(vol_id, alpha_ino)
            .expect("read alpha after failover"),
        alpha_bytes
    );
    assert_eq!(
        svc2.read_file_bytes(vol_id, beta_ino)
            .expect("read beta after failover"),
        beta_bytes
    );
    assert_eq!(
        svc2.read_file_bytes(vol_id, gamma_ino)
            .expect("read gamma after failover"),
        gamma_bytes
    );
    assert_eq!(
        svc2.snapshot_root(vol_id, snap1_id)
            .expect("snapshot root after failover"),
        snap1_root
    );
    assert_eq!(
        svc2.read_snapshot_file_bytes(snap1_root, alpha_ino)
            .expect("read alpha from snapshot after failover"),
        alpha_bytes
    );
    assert_eq!(
        svc2.read_snapshot_file_bytes(snap1_root, beta_ino)
            .expect("read beta from snapshot after failover"),
        beta_bytes
    );

    // Reopen session on leader 2 with held leases -> verify leases survived failover unrevoked.
    let held = vec![
        HeldLease::File {
            inode: alpha_ino,
            mode: LeaseMode::Exclusive,
            epoch: alpha_lease_epoch,
        },
        HeldLease::File {
            inode: beta_ino,
            mode: LeaseMode::SharedWrite,
            epoch: beta_lease_epoch,
        },
    ];
    let (sess2, opened_term2, revoked) = svc2
        .open_session(vol_id, 0, job(1), PlacementEpoch(2), held)
        .expect("reopen session on leader 2");
    assert_eq!(opened_term2, term2);
    assert!(
        revoked.is_empty(),
        "valid held leases must survive failover without revocation: {revoked:?}"
    );

    // Verify directory tree structure via Lookup + Readdir.
    let mut seq2 = 0u64;
    seq2 += 1;
    match call_svc(
        &svc2,
        sess2,
        seq2,
        VolumeRequest::Lookup {
            parent: ROOT_INODE,
            name: "docs".into(),
        },
    )
    .expect("lookup docs")
    {
        VolumeResponse::Attr { attr } => assert_eq!(attr.inode, docs_dir),
        other => panic!("unexpected Lookup response: {other:?}"),
    }
    seq2 += 1;
    match call_svc(
        &svc2,
        sess2,
        seq2,
        VolumeRequest::Readdir { dir: nested_dir },
    )
    .expect("readdir nested")
    {
        VolumeResponse::Readdir { entries } => {
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].name, "beta.bin");
            assert_eq!(entries[0].inode, beta_ino);
        }
        other => panic!("unexpected Readdir response: {other:?}"),
    }

    // Commit additional writes, creates, and deletes on leader 2.
    let alpha_v2 = aligned_payload(0x77, EXTENT_ALIGN as usize);
    let delta_alpha = put_extent(&*cluster.blob_store, 0, &alpha_v2);
    seq2 += 1;
    call_svc(
        &svc2,
        sess2,
        seq2,
        VolumeRequest::Publish {
            inode: alpha_ino,
            lease_epoch: alpha_lease_epoch,
            deltas: vec![delta_alpha],
            mtime_unix_ms: 11_000,
            expected_base_versions: None,
        },
    )
    .expect("overwrite alpha on new leader");

    let delta_bytes = aligned_payload(0x44, EXTENT_ALIGN as usize);
    let delta_ino = create_and_write_file(
        &svc2,
        sess2,
        &mut seq2,
        docs_dir,
        "delta.txt",
        &delta_bytes,
        11_100,
    );

    seq2 += 1;
    call_svc(
        &svc2,
        sess2,
        seq2,
        VolumeRequest::Unlink {
            parent: ROOT_INODE,
            name: "gamma.dat".into(),
            is_dir: false,
        },
    )
    .expect("unlink gamma on new leader");

    assert_eq!(svc2.read_file_bytes(vol_id, alpha_ino).unwrap(), alpha_v2);
    assert_eq!(
        svc2.read_file_bytes(vol_id, delta_ino).unwrap(),
        delta_bytes
    );
    assert!(matches!(
        svc2.read_file_bytes(vol_id, gamma_ino),
        Err(VolumeError::NotFound(_))
    ));
    // Pre-failover snapshot still sees the original pre-overwrite alpha bytes!
    assert_eq!(
        svc2.read_snapshot_file_bytes(snap1_root, alpha_ino)
            .unwrap(),
        alpha_bytes
    );

    // Surviving non-leader follower must reject mutations with VolumeError::NotLeader.
    let post_follower = cluster.follower_of(leader2_id);
    let follower_svc = cluster.open_volume_service(Arc::clone(&post_follower), Arc::clone(&clock));
    let err = follower_svc
        .create_volume(999, VolumeConfig::default())
        .expect_err("follower VolumeService must reject mutating proposals");
    assert!(
        matches!(err, VolumeError::NotLeader { .. }),
        "expected VolumeError::NotLeader on surviving follower, got: {err:?}"
    );
}

// ---------------------------------------------------------------------------
// Test 2: Rejoined node catches up and serves byte-identical state after 2nd failover
// ---------------------------------------------------------------------------

#[test]
fn raft_3node_volume_rejoined_node_catches_up_and_can_serve_after_second_failover() {
    let mut cluster = RaftVolumeCluster::start_3node("failover-rejoin", WalDurability::Fdatasync);
    let clock = Arc::new(ManualClock::new(20_000));

    // --- Phase 1: Initial commits on leader 1 ---
    let leader1 = cluster
        .wait_for_leader(ELECTION_TIMEOUT, None)
        .expect("leader 1");
    let leader1_id = leader1.node_id();
    let term1 = leader1.leader_term();

    let svc1 = cluster.open_volume_service(Arc::clone(&leader1), Arc::clone(&clock));
    let vol_id: VolumeId = 77;
    svc1.create_volume(vol_id, VolumeConfig::default())
        .expect("create volume");
    let (sess1, _, _) = svc1
        .open_session(vol_id, 0, job(10), PlacementEpoch(1), vec![])
        .expect("open session 1");

    let mut seq1 = 0u64;
    let dir_a = mkdir_in(&svc1, sess1, &mut seq1, ROOT_INODE, "phase1");
    let p1_data = aligned_payload(0xA1, EXTENT_ALIGN as usize);
    let p1_ino = create_and_write_file(&svc1, sess1, &mut seq1, dir_a, "p1.bin", &p1_data, 20_100);
    let (snap1_id, snap1_root, _) = svc1.snapshot_volume(vol_id, false).expect("snap 1");

    // --- Phase 2: Kill leader 1; leader 2 commits new data while node 1 is offline ---
    drop(svc1);
    drop(leader1);
    cluster.kill_node(leader1_id);

    let leader2 = cluster
        .wait_for_leader(ELECTION_TIMEOUT, Some(leader1_id))
        .expect("leader 2 elected");
    let leader2_id = leader2.node_id();
    let term2 = leader2.leader_term();
    assert!(term2 > term1);
    wait_read_index(&leader2, ELECTION_TIMEOUT);

    let svc2 = cluster.open_volume_service(Arc::clone(&leader2), Arc::clone(&clock));
    let (sess2, _, _) = svc2
        .open_session(vol_id, 0, job(10), PlacementEpoch(2), vec![])
        .expect("open session 2");

    let mut seq2 = 0u64;
    let dir_b = mkdir_in(&svc2, sess2, &mut seq2, ROOT_INODE, "phase2_offline");
    let p2_data_a = aligned_payload(0xB2, (EXTENT_ALIGN * 2) as usize);
    let p2_data_b = aligned_payload(0xC3, EXTENT_ALIGN as usize);
    let p2_ino_a = create_and_write_file(
        &svc2,
        sess2,
        &mut seq2,
        dir_b,
        "offline_a.bin",
        &p2_data_a,
        20_200,
    );
    let p2_ino_b = create_and_write_file(
        &svc2,
        sess2,
        &mut seq2,
        dir_b,
        "offline_b.bin",
        &p2_data_b,
        20_300,
    );
    let (snap2_id, snap2_root, _) = svc2.snapshot_volume(vol_id, false).expect("snap 2");
    let target_idx = leader2.commit_index();

    // --- Phase 3: Restart & rejoin node 1 from its persisted WAL, wait for full catch-up ---
    let rejoined_node1 = cluster.restart_node(leader1_id);
    cluster.wait_caught_up(leader1_id, target_idx, CATCHUP_TIMEOUT);

    // Verify rejoined node 1's local replayed state already matches leader 2 byte-for-byte.
    {
        let rejoined_preview =
            cluster.open_volume_service(Arc::clone(&rejoined_node1), Arc::clone(&clock));
        assert_eq!(
            rejoined_preview.read_file_bytes(vol_id, p1_ino).unwrap(),
            p1_data
        );
        assert_eq!(
            rejoined_preview.read_file_bytes(vol_id, p2_ino_a).unwrap(),
            p2_data_a
        );
        assert_eq!(
            rejoined_preview.read_file_bytes(vol_id, p2_ino_b).unwrap(),
            p2_data_b
        );
        assert_eq!(
            rejoined_preview.snapshot_root(vol_id, snap1_id).unwrap(),
            snap1_root
        );
        assert_eq!(
            rejoined_preview.snapshot_root(vol_id, snap2_id).unwrap(),
            snap2_root
        );
    }

    // --- Phase 4: Kill leader 2 -> 2nd failover; rejoined node 1 is now essential for quorum! ---
    drop(svc2);
    drop(leader2);
    cluster.kill_node(leader2_id);

    let leader3 = cluster
        .wait_for_leader(ELECTION_TIMEOUT, Some(leader2_id))
        .expect("surviving quorum with rejoined node 1 elects leader 3");
    let term3 = leader3.leader_term();
    assert!(
        term3 > term2,
        "third leader term {} must exceed second term {}",
        term3.0,
        term2.0
    );
    wait_read_index(&leader3, ELECTION_TIMEOUT);

    let svc3 = cluster.open_volume_service(Arc::clone(&leader3), Arc::clone(&clock));
    assert_eq!(svc3.read_file_bytes(vol_id, p1_ino).unwrap(), p1_data);
    assert_eq!(svc3.read_file_bytes(vol_id, p2_ino_a).unwrap(), p2_data_a);
    assert_eq!(svc3.read_file_bytes(vol_id, p2_ino_b).unwrap(), p2_data_b);
    assert_eq!(
        svc3.read_snapshot_file_bytes(snap1_root, p1_ino).unwrap(),
        p1_data
    );
    assert_eq!(
        svc3.read_snapshot_file_bytes(snap2_root, p2_ino_a).unwrap(),
        p2_data_a
    );

    // Commit a phase-3 write through the post-second-failover quorum (which includes rejoined node 1).
    let (sess3, _, _) = svc3
        .open_session(vol_id, 0, job(10), PlacementEpoch(3), vec![])
        .expect("open session 3");
    let mut seq3 = 0u64;
    let p3_data = aligned_payload(0xD4, EXTENT_ALIGN as usize);
    let p3_ino = create_and_write_file(
        &svc3,
        sess3,
        &mut seq3,
        dir_b,
        "phase3_post_rejoin.bin",
        &p3_data,
        20_400,
    );
    assert_eq!(svc3.read_file_bytes(vol_id, p3_ino).unwrap(), p3_data);

    // Confirm rejoined node 1 also applied the phase-3 commit.
    let final_idx = leader3.commit_index();
    cluster.wait_caught_up(leader1_id, final_idx, CATCHUP_TIMEOUT);
    let rejoined_final = cluster.open_volume_service(rejoined_node1, Arc::clone(&clock));
    assert_eq!(
        rejoined_final.read_file_bytes(vol_id, p3_ino).unwrap(),
        p3_data
    );
}

// ---------------------------------------------------------------------------
// Test 3: Real TCP VolumeServers over 3-node RaftVolumeLog + client failover
// ---------------------------------------------------------------------------

const WIRE_CODE_IO: u16 = 26;
const WIRE_CODE_NOT_LEADER: u16 = 27;

fn is_not_leader_err(err: &VolumeError) -> bool {
    matches!(
        err,
        VolumeError::NotLeader { .. }
            | VolumeError::Remote {
                code: WIRE_CODE_NOT_LEADER,
                ..
            }
    )
}

fn is_retryable_failover_err(err: &VolumeError) -> bool {
    is_not_leader_err(err)
        || matches!(
            err,
            VolumeError::Io(_)
                | VolumeError::Remote {
                    code: WIRE_CODE_IO,
                    ..
                }
        )
        || matches!(err, VolumeError::InvalidArgument(msg) if msg.contains("connection closed"))
}

struct FailoverTcpClient {
    endpoints: Vec<SocketAddr>,
    active_idx: usize,
    client: Option<VolumeClient>,
    session_id: SessionId,
    next_seq: u64,
    volume_id: VolumeId,
    job_id: JobId,
    placement_epoch: u64,
}

impl FailoverTcpClient {
    fn new(endpoints: Vec<SocketAddr>, volume_id: VolumeId, job_id: JobId) -> Self {
        assert!(!endpoints.is_empty());
        Self {
            endpoints,
            active_idx: 0,
            client: None,
            session_id: 0,
            next_seq: 1,
            volume_id,
            job_id,
            placement_epoch: 0,
        }
    }

    fn set_endpoints(&mut self, endpoints: Vec<SocketAddr>) {
        self.endpoints = endpoints;
        self.active_idx = 0;
        self.client = None;
    }

    fn reconnect_to_leader(&mut self) -> Result<(), VolumeError> {
        let mut last_err = VolumeError::InvalidArgument("no reachable leader".into());
        for offset in 0..self.endpoints.len() {
            let idx = (self.active_idx + offset) % self.endpoints.len();
            let addr = self.endpoints[idx];
            let mut client = match VolumeClient::connect_tcp(addr) {
                Ok(c) => c,
                Err(e) => {
                    last_err = e;
                    continue;
                }
            };
            let version = match client.handshake() {
                Ok(v) => v,
                Err(e) => {
                    last_err = e;
                    continue;
                }
            };
            assert_eq!(version, VOLUME_PROTO_VERSION);

            // Re-open session with monotonically advancing placement epoch.
            self.placement_epoch += 1;
            match client.call(
                0,
                0,
                VolumeRequest::OpenSession {
                    volume_id: self.volume_id,
                    tenant_id: 0,
                    job_id: self.job_id,
                    placement_epoch: PlacementEpoch(self.placement_epoch),
                    client_instance: 0,
                    held_leases: vec![],
                },
            ) {
                Ok(VolumeResponse::SessionOpened { session_id, .. }) => {
                    self.active_idx = idx;
                    self.client = Some(client);
                    self.session_id = session_id;
                    self.next_seq = 1;
                    return Ok(());
                }
                Ok(other) => {
                    last_err = VolumeError::InvalidArgument(format!("unexpected: {other:?}"));
                }
                Err(e) if is_retryable_failover_err(&e) => {
                    last_err = e;
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
        Err(last_err)
    }

    fn call_with_retry(&mut self, request: VolumeRequest) -> Result<VolumeResponse, VolumeError> {
        let mut attempts = 0usize;
        let max_attempts = self.endpoints.len().max(2) * 3;
        loop {
            attempts += 1;
            if self.client.is_none() {
                self.reconnect_to_leader()?;
            }
            let seq = self.next_seq;
            let res = self.client.as_mut().expect("connected client").call(
                self.session_id,
                seq,
                request.clone(),
            );
            match res {
                Ok(resp) => {
                    self.next_seq += 1;
                    return Ok(resp);
                }
                Err(ref e) if is_retryable_failover_err(e) && attempts < max_attempts => {
                    self.client = None;
                    self.active_idx = (self.active_idx + 1) % self.endpoints.len();
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(e),
            }
        }
    }
}

fn spawn_tcp_volume_server(svc: Arc<VolumeService>) -> (VolumeServerHandle, SocketAddr) {
    let server = VolumeServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .expect("bind TCP VolumeServer on ephemeral port");
    let addr = match *server.bound_addr() {
        BoundAddress::Tcp(sa) => sa,
        #[cfg(unix)]
        BoundAddress::Unix(_) => unreachable!("requested TCP listener"),
    };
    (server.spawn(), addr)
}

#[test]
fn raft_3node_volume_server_tcp_failover_client_retries_to_new_leader() {
    let mut cluster = RaftVolumeCluster::start_3node("tcp-failover", WalDurability::Fdatasync);
    let clock = Arc::new(ManualClock::new(30_000));
    let vol_id: VolumeId = 88;

    let leader1 = cluster
        .wait_for_leader(ELECTION_TIMEOUT, None)
        .expect("leader 1");
    let leader1_id = leader1.node_id();
    let follower1 = cluster.follower_of(leader1_id);
    let follower1_id = follower1.node_id();

    let svc1 = Arc::new(cluster.open_volume_service(Arc::clone(&leader1), Arc::clone(&clock)));
    let (server1, addr1) = spawn_tcp_volume_server(Arc::clone(&svc1));

    // Create volume on leader 1 over TCP.
    {
        let mut admin = VolumeClient::connect_tcp(addr1).expect("connect leader 1");
        assert_eq!(admin.handshake().expect("handshake"), VOLUME_PROTO_VERSION);
        match admin
            .call(
                0,
                0,
                VolumeRequest::CreateVolume {
                    volume_id: vol_id,
                    config: VolumeConfig::default(),
                },
            )
            .expect("create volume over TCP")
        {
            VolumeResponse::VolumeCreated { volume_id, .. } => assert_eq!(volume_id, vol_id),
            other => panic!("unexpected CreateVolume reply: {other:?}"),
        }
    }

    // Wait for follower 1 to replicate CreateVolume so its VolumeService knows about `vol_id`
    // and rejects both CreateVolume and OpenSession with wire NotLeader (code 27).
    cluster.wait_caught_up(follower1_id, leader1.commit_index(), CATCHUP_TIMEOUT);
    let follower_svc =
        Arc::new(cluster.open_volume_service(Arc::clone(&follower1), Arc::clone(&clock)));
    let (follower_server, follower_addr) = spawn_tcp_volume_server(follower_svc);

    // Confirm follower VolumeServer rejects mutating RPCs with VolumeError::NotLeader over wire!
    {
        let mut fc = VolumeClient::connect_tcp(follower_addr).expect("connect follower server");
        assert_eq!(fc.handshake().expect("handshake"), VOLUME_PROTO_VERSION);
        let err = fc
            .call(
                0,
                0,
                VolumeRequest::CreateVolume {
                    volume_id: vol_id + 1,
                    config: VolumeConfig::default(),
                },
            )
            .expect_err("follower TCP server must return NotLeader");
        assert!(
            is_not_leader_err(&err),
            "expected NotLeader (wire code 27) over wire from follower, got: {err:?}"
        );
    }

    // Start client pointing at [follower_addr, addr1] so it proves initial leader discovery too!
    let mut client = FailoverTcpClient::new(vec![follower_addr, addr1], vol_id, job(99));

    let ino1 = match client
        .call_with_retry(VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "wire_before.txt".into(),
            mode: 0o644,
            uid: 1000,
            gid: 1000,
            exclusive: true,
        })
        .expect("create file via TCP client")
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected Create reply: {other:?}"),
    };

    let ep1 = match client
        .call_with_retry(VolumeRequest::AcquireLease {
            inode: ino1,
            mode: LeaseMode::Exclusive,
        })
        .expect("acquire lease via TCP")
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected AcquireLease reply: {other:?}"),
    };

    let before_bytes = aligned_payload(0x5A, EXTENT_ALIGN as usize);
    let delta1 = put_extent(&*cluster.blob_store, 0, &before_bytes);
    client
        .call_with_retry(VolumeRequest::Publish {
            inode: ino1,
            lease_epoch: ep1,
            deltas: vec![delta1],
            mtime_unix_ms: 30_100,
            expected_base_versions: None,
        })
        .expect("publish via TCP");

    client
        .call_with_retry(VolumeRequest::ReleaseLease {
            inode: ino1,
            epoch: ep1,
        })
        .expect("release lease via TCP");

    // Shut down leader 1's TCP server and the pre-failover follower server, then kill Raft leader 1.
    server1.shutdown();
    follower_server.shutdown();
    drop(svc1);
    drop(leader1);
    cluster.kill_node(leader1_id);

    // Wait for Raft quorum to elect leader 2 and bring up leader 2's TCP VolumeServer
    // plus a post-failover follower TCP VolumeServer.
    let leader2 = cluster
        .wait_for_leader(ELECTION_TIMEOUT, Some(leader1_id))
        .expect("leader 2 elected");
    wait_read_index(&leader2, ELECTION_TIMEOUT);
    let post_follower = cluster.follower_of(leader2.node_id());
    cluster.wait_caught_up(
        post_follower.node_id(),
        leader2.commit_index(),
        CATCHUP_TIMEOUT,
    );

    let svc2 = Arc::new(cluster.open_volume_service(Arc::clone(&leader2), Arc::clone(&clock)));
    let post_follower_svc =
        Arc::new(cluster.open_volume_service(post_follower, Arc::clone(&clock)));
    let (server2, addr2) = spawn_tcp_volume_server(Arc::clone(&svc2));
    let (post_follower_server, post_follower_addr) = spawn_tcp_volume_server(post_follower_svc);

    // Point client at [dead addr1, post_follower_addr, new leader addr2] — client must seamlessly
    // fail over past dead addr1 (Io) and non-leader post_follower_addr (wire NotLeader 27) to addr2!
    client.set_endpoints(vec![addr1, post_follower_addr, addr2]);

    // Verify pre-failover file is intact via TCP Getattr + Readdir.
    match client
        .call_with_retry(VolumeRequest::Getattr { inode: ino1 })
        .expect("getattr after TCP failover")
    {
        VolumeResponse::Getattr { attr, extents, .. } => {
            assert_eq!(attr.size, before_bytes.len() as u64);
            assert_eq!(extents.len(), 1);
            assert_eq!(extents[0].len, before_bytes.len() as u64);
        }
        other => panic!("unexpected Getattr reply: {other:?}"),
    }

    // Write a new file after failover over TCP and verify both files byte-for-byte!
    let ino2 = match client
        .call_with_retry(VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "wire_after.txt".into(),
            mode: 0o644,
            uid: 1000,
            gid: 1000,
            exclusive: true,
        })
        .expect("create post-failover file via TCP")
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected Create reply: {other:?}"),
    };

    let ep2 = match client
        .call_with_retry(VolumeRequest::AcquireLease {
            inode: ino2,
            mode: LeaseMode::Exclusive,
        })
        .expect("acquire post-failover lease via TCP")
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected AcquireLease reply: {other:?}"),
    };

    let after_bytes = aligned_payload(0xA5, EXTENT_ALIGN as usize);
    let delta2 = put_extent(&*cluster.blob_store, 0, &after_bytes);
    client
        .call_with_retry(VolumeRequest::Publish {
            inode: ino2,
            lease_epoch: ep2,
            deltas: vec![delta2],
            mtime_unix_ms: 30_200,
            expected_base_versions: None,
        })
        .expect("publish post-failover file via TCP");

    assert_eq!(svc2.read_file_bytes(vol_id, ino1).unwrap(), before_bytes);
    assert_eq!(svc2.read_file_bytes(vol_id, ino2).unwrap(), after_bytes);

    // Explicit teardown in reverse order before cluster drop.
    server2.shutdown();
    post_follower_server.shutdown();
}

// ---------------------------------------------------------------------------
// Ignored --release 3-trial benchmark & env-driven multi-VM harness
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct CommitTrialMetrics {
    wall_ms: f64,
    files_per_sec: f64,
    commits_per_sec: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
}

fn percentile_ms(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn median_f64(vals: &[f64]) -> f64 {
    let mut s = vals.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let mid = s.len() / 2;
    if s.len() % 2 == 1 {
        s[mid]
    } else {
        (s[mid - 1] + s[mid]) * 0.5
    }
}

fn min_max_f64(vals: &[f64]) -> (f64, f64) {
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for &v in vals {
        if v < lo {
            lo = v;
        }
        if v > hi {
            hi = v;
        }
    }
    (lo, hi)
}

fn run_local_commit_workload(
    svc: &VolumeService,
    store: &dyn BlobStore,
    vol_id: VolumeId,
    n_files: usize,
) -> CommitTrialMetrics {
    svc.create_volume(vol_id, VolumeConfig::default())
        .expect("create bench volume");
    let (sess, _, _) = svc
        .open_session(vol_id, 0, job(1), PlacementEpoch(1), vec![])
        .expect("open bench session");

    let payload = aligned_payload(0x5E, EXTENT_ALIGN as usize);
    let mut latencies_ms = Vec::with_capacity(n_files);
    let mut seq = 0u64;

    let t_total = Instant::now();
    for i in 0..n_files {
        let t_file = Instant::now();

        seq += 1;
        let ino = match call_svc(
            svc,
            sess,
            seq,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: format!("bench_{i:04}.dat"),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .expect("bench create")
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("unexpected create reply: {other:?}"),
        };

        seq += 1;
        let epoch = match call_svc(
            svc,
            sess,
            seq,
            VolumeRequest::AcquireLease {
                inode: ino,
                mode: LeaseMode::Exclusive,
            },
        )
        .expect("bench acquire")
        {
            VolumeResponse::LeaseGranted { epoch, .. } => epoch,
            other => panic!("unexpected lease reply: {other:?}"),
        };

        let delta = put_extent(store, 0, &payload);
        seq += 1;
        call_svc(
            svc,
            sess,
            seq,
            VolumeRequest::Publish {
                inode: ino,
                lease_epoch: epoch,
                deltas: vec![delta],
                mtime_unix_ms: 1_000 + i as u64,
                expected_base_versions: None,
            },
        )
        .expect("bench publish");

        seq += 1;
        call_svc(
            svc,
            sess,
            seq,
            VolumeRequest::ReleaseLease { inode: ino, epoch },
        )
        .expect("bench release");

        latencies_ms.push(t_file.elapsed().as_secs_f64() * 1_000.0);
    }

    let wall_secs = t_total.elapsed().as_secs_f64();
    // Each file performs 4 committed WAL appends: Create, AcquireLease, Publish, ReleaseLease.
    let wal_commits = n_files * 4;
    latencies_ms.sort_by(|a, b| a.total_cmp(b));
    CommitTrialMetrics {
        wall_ms: wall_secs * 1_000.0,
        files_per_sec: n_files as f64 / wall_secs,
        commits_per_sec: wal_commits as f64 / wall_secs,
        p50_ms: percentile_ms(&latencies_ms, 0.50),
        p95_ms: percentile_ms(&latencies_ms, 0.95),
        p99_ms: percentile_ms(&latencies_ms, 0.99),
    }
}

fn measure_local_wal_trial(trial: usize, n_files: usize) -> CommitTrialMetrics {
    let dir = TempDirGuard::new(&format!("bench-wal-t{trial}"));
    let store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open blobs"));
    let wal = Arc::new(LocalWalVolumeLog::open(dir.path().join("wal")).expect("open wal"));
    let svc = VolumeService::open(
        store.clone(),
        wal,
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .expect("open local wal VolumeService");
    run_local_commit_workload(&svc, &*store, 1_000 + trial as u64, n_files)
}

fn measure_raft_trial_and_failover(trial: usize, n_files: usize) -> (CommitTrialMetrics, f64) {
    let mut cluster =
        RaftVolumeCluster::start_3node(&format!("bench-raft-t{trial}"), WalDurability::Fdatasync);
    let leader1 = cluster
        .wait_for_leader(ELECTION_TIMEOUT, None)
        .expect("bench leader 1");
    let leader1_id = leader1.node_id();
    let vol_id: VolumeId = 2_000 + trial as u64;

    let svc1 = VolumeService::open(
        cluster.blob_store.clone(),
        Arc::new(RaftVolumeLog::new(Arc::clone(&leader1))),
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .expect("open raft VolumeService");

    let metrics = run_local_commit_workload(&svc1, &*cluster.blob_store, vol_id, n_files);

    // Measure leader kill -> new-leader election -> read_index -> VolumeService::open recovery time.
    drop(svc1);
    drop(leader1);

    let t_failover = Instant::now();
    cluster.kill_node(leader1_id);
    let leader2 = cluster
        .wait_for_leader(ELECTION_TIMEOUT, Some(leader1_id))
        .expect("bench leader 2 elected");
    wait_read_index(&leader2, ELECTION_TIMEOUT);
    let svc2 = VolumeService::open(
        cluster.blob_store.clone(),
        Arc::new(RaftVolumeLog::new(Arc::clone(&leader2))),
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .expect("open recovered raft VolumeService");
    let failover_ms = t_failover.elapsed().as_secs_f64() * 1_000.0;

    // Sanity check recovered volume info after failover.
    match svc2
        .execute(VolumeRequestEnvelope {
            session_id: 0,
            seq: 0,
            request: VolumeRequest::GetVolumeInfo { volume_id: vol_id },
        })
        .expect("GetVolumeInfo after bench failover")
    {
        VolumeResponse::VolumeInfo { used_inodes, .. } => {
            assert_eq!(used_inodes, (n_files + 1) as u64);
        }
        other => panic!("unexpected GetVolumeInfo: {other:?}"),
    }

    (metrics, failover_ms)
}

fn parse_remote_endpoints() -> Option<Vec<SocketAddr>> {
    let raw = std::env::var("RVISOR_VOLUME_CLUSTER_ADDRS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("RVISOR_VOLUME_BENCH_ADDR")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })?;

    let mut out = Vec::new();
    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let resolved: Vec<SocketAddr> = part
            .to_socket_addrs()
            .unwrap_or_else(|e| panic!("failed to resolve remote endpoint '{part}': {e}"))
            .collect();
        assert!(
            !resolved.is_empty(),
            "remote endpoint '{part}' resolved to zero addresses"
        );
        out.push(resolved[0]);
    }
    if out.is_empty() { None } else { Some(out) }
}

fn synthetic_blob_id(trial: usize, file_idx: usize) -> BlobId {
    let mut digest = [0u8; 32];
    digest[0..8].copy_from_slice(&(trial as u64).to_le_bytes());
    digest[8..16].copy_from_slice(&(file_idx as u64).to_le_bytes());
    digest[16..20].copy_from_slice(&std::process::id().to_le_bytes());
    BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        digest,
    )
}

fn run_remote_bench(endpoints: Vec<SocketAddr>, trials: usize, n_files: usize) {
    let base_vol_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
        ^ (u64::from(std::process::id()) << 32);

    println!(
        "=== Remote Multi-VM Volume Benchmark ({} endpoints: {:?}, trials={}, n={} files/trial) ===",
        endpoints.len(),
        endpoints,
        trials,
        n_files
    );

    let mut trial_results = Vec::with_capacity(trials);

    for trial in 1..=trials {
        let vol_id: VolumeId = base_vol_id.wrapping_add(trial as u64);

        // Find current leader endpoint and create the uniquely named benchmark volume.
        let mut created = false;
        let mut last_err = None;
        for &addr in &endpoints {
            match VolumeClient::connect_tcp(addr) {
                Ok(mut c) => {
                    if let Err(e) = c.handshake() {
                        last_err = Some(e);
                        continue;
                    }
                    match c.call(
                        0,
                        0,
                        VolumeRequest::CreateVolume {
                            volume_id: vol_id,
                            config: VolumeConfig::default(),
                        },
                    ) {
                        Ok(VolumeResponse::VolumeCreated { .. }) => {
                            created = true;
                            break;
                        }
                        Err(e) if is_retryable_failover_err(&e) => {
                            last_err = Some(e);
                            continue;
                        }
                        Err(e) => panic!("remote CreateVolume failed on {addr}: {e}"),
                        Ok(other) => panic!("unexpected CreateVolume reply on {addr}: {other:?}"),
                    }
                }
                Err(e) => last_err = Some(e),
            }
        }
        assert!(
            created,
            "failed to create remote bench volume on any endpoint (last_err={last_err:?})"
        );

        let mut client = FailoverTcpClient::new(endpoints.clone(), vol_id, job(trial as u64));
        let dir_name = format!("bench_t{trial}");
        let bench_dir = match client
            .call_with_retry(VolumeRequest::Mkdir {
                parent: ROOT_INODE,
                name: dir_name.clone(),
                mode: 0o755,
                uid: 0,
                gid: 0,
            })
            .expect("remote mkdir")
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("unexpected remote Mkdir reply: {other:?}"),
        };

        let mut latencies_ms = Vec::with_capacity(n_files);
        let mut created_names = Vec::with_capacity(n_files);
        let t_total = Instant::now();

        for i in 0..n_files {
            let name = format!("f_{i:04}.dat");
            let t_file = Instant::now();

            let ino = match client
                .call_with_retry(VolumeRequest::Create {
                    parent: bench_dir,
                    name: name.clone(),
                    mode: 0o644,
                    uid: 0,
                    gid: 0,
                    exclusive: true,
                })
                .expect("remote create")
            {
                VolumeResponse::Attr { attr } => attr.inode,
                other => panic!("unexpected remote Create reply: {other:?}"),
            };

            let epoch = match client
                .call_with_retry(VolumeRequest::AcquireLease {
                    inode: ino,
                    mode: LeaseMode::Exclusive,
                })
                .expect("remote acquire lease")
            {
                VolumeResponse::LeaseGranted { epoch, .. } => epoch,
                other => panic!("unexpected remote AcquireLease reply: {other:?}"),
            };

            let delta = ExtentDelta {
                file_offset: 0,
                len: EXTENT_ALIGN,
                backing: ExtentBacking::Blob(BlobSlice {
                    blob_id: synthetic_blob_id(trial, i),
                    offset: 0,
                    len: EXTENT_ALIGN as u32,
                }),
            };
            client
                .call_with_retry(VolumeRequest::Publish {
                    inode: ino,
                    lease_epoch: epoch,
                    deltas: vec![delta],
                    mtime_unix_ms: 1_000 + i as u64,
                    expected_base_versions: None,
                })
                .expect("remote publish");

            client
                .call_with_retry(VolumeRequest::ReleaseLease { inode: ino, epoch })
                .expect("remote release lease");

            latencies_ms.push(t_file.elapsed().as_secs_f64() * 1_000.0);
            created_names.push(name);
        }

        let wall_secs = t_total.elapsed().as_secs_f64();
        let wal_commits = n_files * 4;
        latencies_ms.sort_by(|a, b| a.total_cmp(b));
        let metrics = CommitTrialMetrics {
            wall_ms: wall_secs * 1_000.0,
            files_per_sec: n_files as f64 / wall_secs,
            commits_per_sec: wal_commits as f64 / wall_secs,
            p50_ms: percentile_ms(&latencies_ms, 0.50),
            p95_ms: percentile_ms(&latencies_ms, 0.95),
            p99_ms: percentile_ms(&latencies_ms, 0.99),
        };
        println!(
            "trial {trial}: wall={:.1}ms files/s={:.1} commits/s={:.1} p50={:.3}ms p95={:.3}ms p99={:.3}ms",
            metrics.wall_ms,
            metrics.files_per_sec,
            metrics.commits_per_sec,
            metrics.p50_ms,
            metrics.p95_ms,
            metrics.p99_ms
        );
        trial_results.push(metrics);

        // Clean up test files & directory on the remote server.
        for name in created_names {
            let _ = client.call_with_retry(VolumeRequest::Unlink {
                parent: bench_dir,
                name,
                is_dir: false,
            });
        }
        let _ = client.call_with_retry(VolumeRequest::Unlink {
            parent: ROOT_INODE,
            name: dir_name,
            is_dir: true,
        });
    }

    print_summary_table("Remote VolumeServer", &trial_results);
}

fn print_summary_table(label: &str, results: &[CommitTrialMetrics]) {
    let commits_s: Vec<f64> = results.iter().map(|r| r.commits_per_sec).collect();
    let files_s: Vec<f64> = results.iter().map(|r| r.files_per_sec).collect();
    let p50s: Vec<f64> = results.iter().map(|r| r.p50_ms).collect();
    let p95s: Vec<f64> = results.iter().map(|r| r.p95_ms).collect();
    let p99s: Vec<f64> = results.iter().map(|r| r.p99_ms).collect();

    let (c_lo, c_hi) = min_max_f64(&commits_s);
    let (f_lo, f_hi) = min_max_f64(&files_s);
    let (p50_lo, p50_hi) = min_max_f64(&p50s);
    let (p95_lo, p95_hi) = min_max_f64(&p95s);
    let (p99_lo, p99_hi) = min_max_f64(&p99s);

    println!(
        "{label:<28} | {:>10.1} [{:>7.1}..{:>7.1}] | {:>8.1} [{:>6.1}..{:>6.1}] | {:>6.3} [{:.3}..{:.3}] | {:>6.3} [{:.3}..{:.3}] | {:>6.3} [{:.3}..{:.3}]",
        median_f64(&commits_s),
        c_lo,
        c_hi,
        median_f64(&files_s),
        f_lo,
        f_hi,
        median_f64(&p50s),
        p50_lo,
        p50_hi,
        median_f64(&p95s),
        p95_lo,
        p95_hi,
        median_f64(&p99s),
        p99_lo,
        p99_hi,
    );
}

#[test]
#[ignore = "benchmark: run with cargo test --release -p rvisor-infra-volume --test raft_volume_failover -- --ignored --nocapture --test-threads=1"]
fn bench_raft_3node_volume_commit_and_failover() {
    const TRIALS: usize = 3;
    const N_FILES: usize = 200;

    if let Some(endpoints) = parse_remote_endpoints() {
        run_remote_bench(endpoints, TRIALS, N_FILES);
        return;
    }

    println!(
        "=== Local Loopback VolumeLog Benchmark (trials={TRIALS}, n={N_FILES} files/trial x 4 WAL commits/file = {} commits/trial, 4 KiB extent/file) ===",
        N_FILES * 4
    );

    let mut wal_results = Vec::with_capacity(TRIALS);
    let mut raft_results = Vec::with_capacity(TRIALS);
    let mut failover_ms_all = Vec::with_capacity(TRIALS);

    // Interleave trials: [LocalWal, Raft3Node] x 3 so host jitter is balanced.
    for trial in 1..=TRIALS {
        let wal_m = measure_local_wal_trial(trial, N_FILES);
        println!(
            "trial {trial} LocalWalVolumeLog (1-node fsync)   : wall={:.1}ms files/s={:.1} commits/s={:.1} p50={:.3}ms p95={:.3}ms p99={:.3}ms",
            wal_m.wall_ms,
            wal_m.files_per_sec,
            wal_m.commits_per_sec,
            wal_m.p50_ms,
            wal_m.p95_ms,
            wal_m.p99_ms
        );
        wal_results.push(wal_m);

        let (raft_m, failover_ms) = measure_raft_trial_and_failover(trial, N_FILES);
        println!(
            "trial {trial} RaftVolumeLog (3-node Fdatasync)   : wall={:.1}ms files/s={:.1} commits/s={:.1} p50={:.3}ms p95={:.3}ms p99={:.3}ms | failover={:.1}ms",
            raft_m.wall_ms,
            raft_m.files_per_sec,
            raft_m.commits_per_sec,
            raft_m.p50_ms,
            raft_m.p95_ms,
            raft_m.p99_ms,
            failover_ms
        );
        raft_results.push(raft_m);
        failover_ms_all.push(failover_ms);
    }

    println!();
    println!(
        "{:<28} | {:<29} | {:<25} | {:<22} | {:<22} | {:<22}",
        "Backend",
        "commits/s med [min..max]",
        "files/s med [min..max]",
        "file p50 ms [min..max]",
        "file p95 ms [min..max]",
        "file p99 ms [min..max]"
    );
    println!("{}", "-".repeat(160));
    print_summary_table("LocalWalVolumeLog (1-node)", &wal_results);
    print_summary_table("RaftVolumeLog (3-node)", &raft_results);

    let (fo_lo, fo_hi) = min_max_f64(&failover_ms_all);
    println!();
    println!(
        "3-Node Leader Failover (kill -> elect -> read_index -> VolumeService::open): median={:.1}ms [min={:.1}ms .. max={:.1}ms] (raw={:?})",
        median_f64(&failover_ms_all),
        fo_lo,
        fo_hi,
        failover_ms_all
            .iter()
            .map(|v| format!("{v:.1}ms"))
            .collect::<Vec<_>>()
    );
}
