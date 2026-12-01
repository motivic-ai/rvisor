#![forbid(unsafe_code)]

//! End-to-end stateful Raft (`VolumeRaftStateMachine`) snapshot, off-loop async compaction,
//! `InstallSnapshot` catch-up for lagging followers, `VolumeService::sync_from_log`, and
//! persisted `raft.snap` restart tests.

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobSlice, BlobStore, LocalDirStore, MemoryStore};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, ReplicatedLog, StateMachine,
    WalDurability,
};
use rvisor_infra_volume::{
    EXTENT_ALIGN, ExtentBacking, ExtentDelta, InodeId, LeaseMode, LocalWalVolumeLog, LockKind,
    LockResult, LogEntry, ManualClock, ROOT_INODE, RaftVolumeLog, SessionId, SystemClock,
    TREE_SHARD_FANOUT, VOLUME_RAFT_SNAPSHOT_MAGIC, VOLUME_RAFT_SNAPSHOT_VERSION, VolumeConfig,
    VolumeError, VolumeId, VolumeLog, VolumeRaftStateMachine, VolumeRequest, VolumeRequestEnvelope,
    VolumeResponse, VolumeService, VolumeServiceConfig, VolumeTreeSnapshot, shard_for_inode,
};
use rvisor_protocol::{JobId, LeaderTerm, PlacementEpoch};

fn job(n: u64) -> JobId {
    JobId::new(0, n)
}

const ELECTION_TIMEOUT: Duration = Duration::from_secs(15);
const CATCHUP_TIMEOUT: Duration = Duration::from_secs(15);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-vol-raft-sm-{label}-{}-{n}",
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

struct StatefulVolumeCluster {
    durability: WalDurability,
    addrs: HashMap<NodeId, SocketAddr>,
    nodes: HashMap<NodeId, Arc<RaftNode<VolumeRaftStateMachine>>>,
    blob_store: Arc<LocalDirStore>,
    temp_dir: TempDirGuard,
}

impl StatefulVolumeCluster {
    fn start(label: &str, count: usize, durability: WalDurability) -> Self {
        let temp_dir = TempDirGuard::new(label);
        let blob_store = Arc::new(
            LocalDirStore::open(temp_dir.path().join("blobs")).expect("open shared LocalDirStore"),
        );

        let ids: Vec<NodeId> = (1..=count as u64).collect();
        let mut bounds: Vec<BoundRaftNode<VolumeRaftStateMachine>> = Vec::with_capacity(count);
        let mut addr_list: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(count);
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
            let node = RaftNode::spawn(raft_cfg, VolumeRaftStateMachine::new(), Some(b))
                .expect("spawn stateful volume raft node");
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
            .expect("initial leader elected");
        wait_read_index(&leader, ELECTION_TIMEOUT);
        cluster
    }

    fn cluster_config(&self) -> ClusterConfig {
        let mut pairs: Vec<(NodeId, SocketAddr)> =
            self.addrs.iter().map(|(&id, &addr)| (id, addr)).collect();
        pairs.sort_by_key(|(id, _)| *id);
        ClusterConfig::voters_only(pairs)
    }

    fn peer_addr_hints(&self) -> HashMap<NodeId, String> {
        self.addrs
            .iter()
            .map(|(&id, addr)| (id, format!("volume-node-{id}@{addr}")))
            .collect()
    }

    fn wait_for_leader(
        &self,
        timeout: Duration,
        exclude: Option<NodeId>,
    ) -> Option<Arc<RaftNode<VolumeRaftStateMachine>>> {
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

    fn followers_of(&self, leader_id: NodeId) -> Vec<Arc<RaftNode<VolumeRaftStateMachine>>> {
        let mut out: Vec<(NodeId, Arc<RaftNode<VolumeRaftStateMachine>>)> = self
            .nodes
            .iter()
            .filter(|&(&id, n)| id != leader_id && !n.is_stopped() && !n.is_leader())
            .map(|(&id, n)| (id, Arc::clone(n)))
            .collect();
        out.sort_by_key(|(id, _)| *id);
        out.into_iter().map(|(_, n)| n).collect()
    }

    fn kill_node(&mut self, node_id: NodeId) {
        if let Some(node) = self.nodes.remove(&node_id) {
            node.kill();
            drop(node);
        }
    }

    fn shutdown_node(&mut self, node_id: NodeId) {
        if let Some(node) = self.nodes.remove(&node_id) {
            node.shutdown();
            drop(node);
        }
    }

    fn restart_node(&mut self, node_id: NodeId) -> Arc<RaftNode<VolumeRaftStateMachine>> {
        let addr = self.addrs[&node_id];
        let cfg = self.cluster_config();
        let state_dir = if self.durability == WalDurability::InMemory {
            None
        } else {
            Some(self.temp_dir.path().join(format!("node-{node_id}")))
        };

        let deadline = Instant::now() + Duration::from_secs(5);
        let bound = loop {
            match BoundRaftNode::bind(addr) {
                Ok(b) => break b,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Err(e) => panic!("failed to rebind node {node_id} at {addr}: {e}"),
            }
        };

        let raft_cfg = RaftConfig::new(node_id, cfg, self.durability, state_dir);
        let node = Arc::new(
            RaftNode::spawn(raft_cfg, VolumeRaftStateMachine::new(), Some(bound))
                .expect("restart stateful volume raft node"),
        );
        self.nodes.insert(node_id, Arc::clone(&node));
        node
    }
}

impl Drop for StatefulVolumeCluster {
    fn drop(&mut self) {
        for node in self.nodes.values() {
            node.kill();
        }
        self.nodes.clear();
    }
}

fn wait_read_index(node: &RaftNode<VolumeRaftStateMachine>, timeout: Duration) -> u64 {
    let deadline = Instant::now() + timeout;
    loop {
        match node.read_index() {
            Ok(idx) => return idx,
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("read_index on node {} timed out: {e}", node.node_id()),
        }
    }
}

fn wait_applied(
    node: &RaftNode<VolumeRaftStateMachine>,
    target_index: u64,
    timeout: Duration,
) -> u64 {
    let deadline = Instant::now() + timeout;
    loop {
        let applied = node.applied_index();
        if applied >= target_index {
            return applied;
        }
        assert!(
            Instant::now() < deadline,
            "node {} failed to catch up to applied_index {target_index} (currently {applied}, snapshot_index={})",
            node.node_id(),
            node.snapshot_index()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

/// Wait for `node.snapshot_index()` to reach `target_index`.
///
/// `RaftNode::snapshot_index()` publishes `core.persisted_snapshot_index()`, which advances
/// asynchronously once the WAL writer thread acknowledges snapshot persistence (`on_persisted`)
/// and the actor runs `publish_status()` at the end of its turn. By contrast,
/// `RaftNode::applied_index()` advances immediately when `on_install_snapshot` applies the
/// snapshot in memory, and `compact_up_to()` resolves its caller in step 1 of the actor loop
/// before `publish_status()` runs at step 5. Polling `snapshot_index()` avoids racing either
/// transition on loaded or slower-I/O hosts.
fn wait_snapshot_index(
    node: &RaftNode<VolumeRaftStateMachine>,
    target_index: u64,
    timeout: Duration,
) -> u64 {
    let deadline = Instant::now() + timeout;
    loop {
        let snap = node.snapshot_index();
        if snap >= target_index {
            return snap;
        }
        assert!(
            Instant::now() < deadline,
            "node {} failed to persist snapshot_index >= {target_index} (currently snapshot_index={snap}, applied_index={})",
            node.node_id(),
            node.applied_index()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn create_and_write_file(
    svc: &VolumeService,
    store: &LocalDirStore,
    session_id: SessionId,
    seq: &mut u64,
    parent: InodeId,
    name: &str,
    payload: &[u8],
) -> InodeId {
    assert_eq!(payload.len() as u64 % EXTENT_ALIGN, 0);
    *seq += 1;
    let attr = match svc
        .execute(VolumeRequestEnvelope {
            session_id,
            seq: *seq,
            request: VolumeRequest::Create {
                parent,
                name: name.into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        })
        .expect("create file")
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("unexpected create response: {other:?}"),
    };

    *seq += 1;
    let lease_epoch = match svc
        .execute(VolumeRequestEnvelope {
            session_id,
            seq: *seq,
            request: VolumeRequest::AcquireLease {
                inode: attr.inode,
                mode: LeaseMode::Exclusive,
            },
        })
        .expect("acquire exclusive lease")
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected lease response: {other:?}"),
    };

    let (blob_id, _) = store.put_data(payload).expect("put data blob");
    *seq += 1;
    svc.execute(VolumeRequestEnvelope {
        session_id,
        seq: *seq,
        request: VolumeRequest::Publish {
            inode: attr.inode,
            lease_epoch,
            deltas: vec![ExtentDelta {
                file_offset: 0,
                len: payload.len() as u64,
                backing: ExtentBacking::Blob(BlobSlice {
                    blob_id,
                    offset: 0,
                    len: payload.len() as u32,
                }),
            }],
            mtime_unix_ms: 50_000,
            expected_base_versions: None,
        },
    })
    .expect("publish file");

    *seq += 1;
    svc.execute(VolumeRequestEnvelope {
        session_id,
        seq: *seq,
        request: VolumeRequest::ReleaseLease {
            inode: attr.inode,
            epoch: lease_epoch,
        },
    })
    .expect("release lease");

    attr.inode
}

#[test]
fn rvvr_snapshot_roundtrip_async_determinism_and_corruption_rejection() {
    let cluster = StatefulVolumeCluster::start("codec", 1, WalDurability::InMemory);
    let node = cluster.wait_for_leader(ELECTION_TIMEOUT, None).unwrap();
    let raft_log = Arc::new(RaftVolumeLog::from_node(Arc::clone(&node)));
    let clock = Arc::new(ManualClock::new(10_000));
    let svc = VolumeService::open(
        cluster.blob_store.clone(),
        raft_log.clone(),
        clock.clone(),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();

    let vol_id: VolumeId = 7;
    svc.create_volume(vol_id, VolumeConfig::default()).unwrap();
    let (sess1, _, _) = svc
        .open_session(vol_id, 0, job(101), PlacementEpoch(1), vec![])
        .unwrap();
    let (sess2, _, _) = svc
        .open_session(vol_id, 0, job(102), PlacementEpoch(1), vec![])
        .unwrap();
    let mut seq1 = 0u64;
    let payload = vec![0xAB; 4096];
    let file_ino = create_and_write_file(
        &svc,
        &cluster.blob_store,
        sess1,
        &mut seq1,
        ROOT_INODE,
        "alpha.bin",
        &payload,
    );

    // Hold an exclusive lease on file_ino from job 101 and trigger a recall from job 102
    // so both file_leases, recall_queues, and recall_heap are populated in the snapshot.
    seq1 += 1;
    let ex_epoch = match svc
        .execute(VolumeRequestEnvelope {
            session_id: sess1,
            seq: seq1,
            request: VolumeRequest::AcquireLease {
                inode: file_ino,
                mode: LeaseMode::Exclusive,
            },
        })
        .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected lease grant: {other:?}"),
    };
    seq1 += 1;
    assert!(matches!(
        svc.execute(VolumeRequestEnvelope {
            session_id: sess1,
            seq: seq1,
            request: VolumeRequest::Lock {
                inode: file_ino,
                owner: 9,
                kind: LockKind::Exclusive,
                start: 0,
                len: 512,
            },
        })
        .unwrap(),
        VolumeResponse::Lock {
            result: LockResult::Acquired,
            ..
        }
    ));

    // Trigger recall on job 101 by having job 102 request SharedWrite lease.
    let resp = svc
        .execute(VolumeRequestEnvelope {
            session_id: sess2,
            seq: 1,
            request: VolumeRequest::AcquireLease {
                inode: file_ino,
                mode: LeaseMode::SharedWrite,
            },
        })
        .unwrap();
    assert!(matches!(resp, VolumeResponse::LeasePendingRecall { .. }));
    assert!(ex_epoch >= 1);

    // Acquire a dir lease on a subdir so dir_leases + dir_lease_owner_by_inode are populated.
    seq1 += 1;
    let dir_ino = match svc
        .execute(VolumeRequestEnvelope {
            session_id: sess1,
            seq: seq1,
            request: VolumeRequest::Mkdir {
                parent: ROOT_INODE,
                name: "sub".into(),
                mode: 0o755,
                uid: 0,
                gid: 0,
            },
        })
        .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected mkdir: {other:?}"),
    };
    seq1 += 1;
    assert!(matches!(
        svc.execute(VolumeRequestEnvelope {
            session_id: sess1,
            seq: seq1,
            request: VolumeRequest::AcquireDirLease {
                dir_inode: dir_ino,
                reserved_ino_count: 16,
            },
        })
        .unwrap(),
        VolumeResponse::DirLeaseGranted { .. }
    ));

    // Capture both synchronous and off-loop async snapshot bytes and verify exact byte parity.
    let (sync_bytes, async_fn, expected_idx, expected_term) = node
        .query_state(|sm| {
            let sync = sm.encode_snapshot().expect("sync encode");
            let async_fn = sm
                .begin_async_snapshot()
                .expect("async snapshot hook must be Some");
            (
                sync,
                async_fn,
                sm.last_applied_index(),
                sm.last_applied_term(),
            )
        })
        .unwrap();
    let async_bytes = async_fn();
    assert_eq!(sync_bytes, async_bytes);
    assert_eq!(&sync_bytes[0..4], &VOLUME_RAFT_SNAPSHOT_MAGIC);
    assert_eq!(
        u16::from_le_bytes([sync_bytes[4], sync_bytes[5]]),
        VOLUME_RAFT_SNAPSHOT_VERSION
    );

    // Restore into a fresh VolumeRaftStateMachine and re-encode -> identical bytes.
    let mut restored_sm = VolumeRaftStateMachine::new();
    restored_sm.restore_from_bytes(&sync_bytes).unwrap();
    assert_eq!(restored_sm.last_applied_index(), expected_idx);
    assert_eq!(restored_sm.last_applied_term(), expected_term);
    assert_eq!(restored_sm.volume_count(), 1);
    assert_eq!(restored_sm.encode_to_bytes().unwrap(), sync_bytes);

    // Corruption rejection checks (fail closed).
    let mut fresh = VolumeRaftStateMachine::new();
    assert!(fresh.restore_from_bytes(&sync_bytes[..10]).is_err());

    let mut bad_magic = sync_bytes.clone();
    bad_magic[0] = b'X';
    assert!(fresh.restore_from_bytes(&bad_magic).is_err());

    let mut bad_ver = sync_bytes.clone();
    bad_ver[4..6].copy_from_slice(&99u16.to_le_bytes());
    assert!(fresh.restore_from_bytes(&bad_ver).is_err());

    let mut bad_crc = sync_bytes.clone();
    let mid = bad_crc.len() / 2;
    bad_crc[mid] ^= 0x01;
    assert!(matches!(
        fresh.restore_from_bytes(&bad_crc),
        Err(VolumeError::CorruptLog(_))
    ));

    let mut trailing = sync_bytes.clone();
    trailing.push(0xFF);
    assert!(fresh.restore_from_bytes(&trailing).is_err());

    // Open a new VolumeService from the snapshot-backed RaftVolumeLog and verify the pending
    // file recall expires once clock advances past recall_silence_ms (proving recall_heap rebuilt).
    let svc_reopened = VolumeService::open(
        cluster.blob_store.clone(),
        raft_log.clone(),
        clock.clone(),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();
    assert_eq!(
        svc_reopened.read_file_bytes(vol_id, file_ino).unwrap(),
        payload
    );
    assert_eq!(svc_reopened.list_locks(vol_id, file_ino).unwrap().len(), 1);
    clock.advance_ms(VolumeServiceConfig::default().recall_silence_ms + 1);
    let revoked = svc_reopened.tick_timeouts().unwrap();
    assert!(
        revoked >= 1,
        "rebuilt recall_heap must revoke expired file recall after snapshot restore"
    );
}

#[test]
fn three_node_raft_compaction_install_snapshot_lagging_follower_and_failover() {
    let mut cluster = StatefulVolumeCluster::start("install-snap", 3, WalDurability::WriteOnly);
    let peer_hints = cluster.peer_addr_hints();
    let leader1 = cluster.wait_for_leader(ELECTION_TIMEOUT, None).unwrap();
    let leader1_id = leader1.node_id();
    let followers = cluster.followers_of(leader1_id);
    assert_eq!(followers.len(), 2);
    let follower_b_id = followers[0].node_id();
    let follower_c_id = followers[1].node_id();

    // Verify NotLeader error maps peer_addrs hint accurately.
    let follower_b_log = Arc::new(
        RaftVolumeLog::from_node(Arc::clone(&followers[0])).with_peer_addrs(peer_hints.clone()),
    );
    let err = follower_b_log.append(b"noop").unwrap_err();
    match err {
        VolumeError::NotLeader {
            leader_hint: Some(hint),
            ..
        } => assert_eq!(hint, peer_hints[&leader1_id]),
        other => panic!("expected NotLeader with resolved peer hint, got {other:?}"),
    }

    let leader1_log = Arc::new(
        RaftVolumeLog::from_node(Arc::clone(&leader1)).with_peer_addrs(peer_hints.clone()),
    );
    let svc1 = VolumeService::open(
        cluster.blob_store.clone(),
        leader1_log.clone(),
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();

    // 1. Seed initial volume, file, lock, and snapshot while all 3 nodes are alive.
    let vol_id: VolumeId = 42;
    svc1.create_volume(vol_id, VolumeConfig::default()).unwrap();
    let (sess_old, _, _) = svc1
        .open_session(vol_id, 0, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    let mut seq = 0u64;
    let payload_initial = vec![0x11; 8192];
    let ino_initial = create_and_write_file(
        &svc1,
        &cluster.blob_store,
        sess_old,
        &mut seq,
        ROOT_INODE,
        "before_kill.bin",
        &payload_initial,
    );
    let (snap1_id, _, _) = svc1.snapshot_volume(vol_id, false).unwrap();

    // Wait for Follower C to apply initial entries, then kill Follower C.
    let before_kill_idx = leader1_log.last_index();
    wait_applied(&followers[1], before_kill_idx, CATCHUP_TIMEOUT);
    drop(followers);
    cluster.kill_node(follower_c_id);

    // 2. While Follower C is down, fence sess_old by opening a newer placement_epoch session,
    // write 20 files, lock one, take a second snapshot, flush CoW root, and compact the Raft log
    // strictly past `before_kill_idx` so Follower C MUST catch up via `InstallSnapshot`.
    let (sess_new, _, _) = svc1
        .open_session(vol_id, 0, job(1), PlacementEpoch(2), vec![])
        .unwrap();
    let mut seq2 = 0u64;
    let mut expected_files: Vec<(InodeId, Vec<u8>)> = vec![(ino_initial, payload_initial.clone())];
    for i in 0..20u8 {
        let data = vec![0x20 + i; 4096];
        let ino = create_and_write_file(
            &svc1,
            &cluster.blob_store,
            sess_new,
            &mut seq2,
            ROOT_INODE,
            &format!("while_down_{i:02}.bin"),
            &data,
        );
        expected_files.push((ino, data));
    }

    // Hold an advisory byte-range lock on the last file created while C was down.
    let locked_ino = expected_files.last().unwrap().0;
    seq2 += 1;
    assert!(matches!(
        svc1.execute(VolumeRequestEnvelope {
            session_id: sess_new,
            seq: seq2,
            request: VolumeRequest::Lock {
                inode: locked_ino,
                owner: 77,
                kind: LockKind::Shared,
                start: 0,
                len: 4096,
            },
        })
        .unwrap(),
        VolumeResponse::Lock {
            result: LockResult::Acquired,
            ..
        }
    ));

    let (snap2_id, expected_snap2_root, _) = svc1.snapshot_volume(vol_id, false).unwrap();
    let flushed_root = svc1.flush_volume(vol_id).unwrap();
    let compact_idx = leader1_log.last_index();
    assert!(compact_idx > before_kill_idx + 20);
    leader1_log.compact_up_to(compact_idx).unwrap();
    wait_snapshot_index(&leader1, compact_idx, CATCHUP_TIMEOUT);

    // 3. Write 3 more files AFTER compaction so Follower C must receive InstallSnapshot + tail.
    for i in 0..3u8 {
        let data = vec![0x80 + i; 4096];
        let ino = create_and_write_file(
            &svc1,
            &cluster.blob_store,
            sess_new,
            &mut seq2,
            ROOT_INODE,
            &format!("post_compact_{i}.bin"),
            &data,
        );
        expected_files.push((ino, data));
    }
    let final_idx = leader1_log.last_index();
    let expected_gc_roots = svc1.gc_roots(vol_id).unwrap();

    // 4. Restart lagging Follower C and verify it catches up via InstallSnapshot + tail entries.
    let follower_c = cluster.restart_node(follower_c_id);
    wait_applied(&follower_c, final_idx, CATCHUP_TIMEOUT);
    wait_snapshot_index(&follower_c, compact_idx, CATCHUP_TIMEOUT);

    // 5. Transfer leadership directly to Follower C, confirm linearizable read_index, and open
    // VolumeService from its stateful RaftVolumeLog.
    let new_leader_id = leader1_log
        .transfer_leadership(Some(follower_c_id), ELECTION_TIMEOUT)
        .expect("transfer leadership to caught-up follower C");
    assert_eq!(new_leader_id, follower_c_id);
    wait_read_index(&follower_c, ELECTION_TIMEOUT);

    let leader_c_log =
        Arc::new(RaftVolumeLog::from_node(Arc::clone(&follower_c)).with_peer_addrs(peer_hints));
    let svc_c = VolumeService::open(
        cluster.blob_store.clone(),
        leader_c_log.clone(),
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();
    svc_c.on_leader_change().unwrap();

    // Verify 100% of files (before kill, during compaction window, and post-compaction tail).
    for (ino, want) in &expected_files {
        assert_eq!(
            svc_c.read_file_bytes(vol_id, *ino).unwrap(),
            *want,
            "file inode {ino} mismatch after InstallSnapshot failover"
        );
    }

    // Verify historical snapshots and GC roots match exactly.
    let snap1_root = svc_c.snapshot_root(vol_id, snap1_id).unwrap();
    assert_eq!(
        svc_c
            .read_snapshot_file_bytes(snap1_root, ino_initial)
            .unwrap(),
        payload_initial
    );
    let snap2_root = svc_c.snapshot_root(vol_id, snap2_id).unwrap();
    assert_eq!(snap2_root, expected_snap2_root);
    let recovered_gc_roots = svc_c.gc_roots(vol_id).unwrap();
    assert_eq!(recovered_gc_roots, expected_gc_roots);
    assert!(recovered_gc_roots.root_index_blobs.contains(&flushed_root));

    // Verify advisory byte-range lock and fenced session were preserved across InstallSnapshot.
    let locks = svc_c.list_locks(vol_id, locked_ino).unwrap();
    assert_eq!(locks.len(), 1);
    assert_eq!(locks[0].1.owner, 77);
    assert_eq!(locks[0].1.kind, LockKind::Shared);
    let fenced_err = svc_c
        .execute(VolumeRequestEnvelope {
            session_id: sess_old,
            seq: 999,
            request: VolumeRequest::Getattr { inode: ROOT_INODE },
        })
        .unwrap_err();
    assert!(matches!(fenced_err, VolumeError::StaleSession(_)));

    // Verify new writes + CoW flush work cleanly on the new leader after snapshot hydration.
    let after_failover_data = vec![0xEE; 4096];
    let after_ino = create_and_write_file(
        &svc_c,
        &cluster.blob_store,
        sess_new,
        &mut seq2,
        ROOT_INODE,
        "after_failover.bin",
        &after_failover_data,
    );
    svc_c.flush_volume(vol_id).unwrap();
    assert_eq!(
        svc_c.read_file_bytes(vol_id, after_ino).unwrap(),
        after_failover_data
    );
    let _ = follower_b_id;
}

#[test]
fn standby_volume_service_sync_from_log_recovers_across_compaction() {
    let cluster = StatefulVolumeCluster::start("sync-from-log", 3, WalDurability::WriteOnly);
    let leader1 = cluster.wait_for_leader(ELECTION_TIMEOUT, None).unwrap();
    let leader1_id = leader1.node_id();
    let follower_b = cluster.followers_of(leader1_id).remove(0);
    let follower_b_id = follower_b.node_id();

    let leader1_log = Arc::new(RaftVolumeLog::from_node(Arc::clone(&leader1)));
    let follower_b_log = Arc::new(RaftVolumeLog::from_node(Arc::clone(&follower_b)));

    // Open a standby VolumeService on Follower B while the cluster is still empty (applied_index=0).
    let standby_svc = VolumeService::open(
        cluster.blob_store.clone(),
        follower_b_log.clone(),
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();
    assert_eq!(standby_svc.last_applied_index(), 0);

    // Leader 1 writes a volume + 10 files and compacts the Raft log.
    let svc1 = VolumeService::open(
        cluster.blob_store.clone(),
        leader1_log.clone(),
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();
    let vol_id: VolumeId = 99;
    svc1.create_volume(vol_id, VolumeConfig::default()).unwrap();
    let (sess, _, _) = svc1
        .open_session(vol_id, 0, job(5), PlacementEpoch(1), vec![])
        .unwrap();
    let mut seq = 0u64;
    let mut last_ino = ROOT_INODE;
    for i in 0..10u8 {
        last_ino = create_and_write_file(
            &svc1,
            &cluster.blob_store,
            sess,
            &mut seq,
            ROOT_INODE,
            &format!("f_{i}.bin"),
            &vec![0x50 + i; 4096],
        );
    }
    let compact_idx = leader1_log.last_index();
    leader1_log.compact_up_to(compact_idx).unwrap();
    wait_applied(&follower_b, compact_idx, CATCHUP_TIMEOUT);

    // Transfer leadership to Follower B and call sync_from_log() on the pre-opened standby_svc.
    leader1_log
        .transfer_leadership(Some(follower_b_id), ELECTION_TIMEOUT)
        .unwrap();
    let read_idx = wait_read_index(&follower_b, ELECTION_TIMEOUT);
    let synced_idx = standby_svc.sync_from_log().unwrap();
    assert!(synced_idx >= compact_idx && synced_idx >= read_idx.min(compact_idx));
    assert_eq!(
        standby_svc.read_file_bytes(vol_id, last_ino).unwrap(),
        vec![0x59; 4096]
    );
}

#[test]
fn raft_node_restarts_cleanly_from_persisted_rvvr_snapshot_on_disk() {
    let mut cluster = StatefulVolumeCluster::start("disk-snap", 1, WalDurability::Fdatasync);
    let node1 = cluster.wait_for_leader(ELECTION_TIMEOUT, None).unwrap();
    let node1_id = node1.node_id();
    let log1 = Arc::new(RaftVolumeLog::from_node(Arc::clone(&node1)));
    let svc1 = VolumeService::open(
        cluster.blob_store.clone(),
        log1.clone(),
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();

    let vol_id: VolumeId = 55;
    svc1.create_volume(vol_id, VolumeConfig::default()).unwrap();
    let (sess, _, _) = svc1
        .open_session(vol_id, 0, job(8), PlacementEpoch(1), vec![])
        .unwrap();
    let mut seq = 0u64;
    let pre_data = vec![0x33; 4096];
    let pre_ino = create_and_write_file(
        &svc1,
        &cluster.blob_store,
        sess,
        &mut seq,
        ROOT_INODE,
        "persisted_before_compact.bin",
        &pre_data,
    );
    let compact_idx = log1.last_index();
    log1.compact_up_to(compact_idx).unwrap();

    // Also append one tail entry after compaction so restart restores BOTH raft.snap + tail WAL.
    let tail_data = vec![0x44; 4096];
    let tail_ino = create_and_write_file(
        &svc1,
        &cluster.blob_store,
        sess,
        &mut seq,
        ROOT_INODE,
        "persisted_tail.bin",
        &tail_data,
    );
    let last_idx = log1.last_index();
    assert!(last_idx > compact_idx);

    drop(svc1);
    drop(log1);
    drop(node1);
    cluster.shutdown_node(node1_id);

    // Restart from the same disk state_dir -> loads persisted raft.snap via restore_snapshot + tail.
    let node1_restarted = cluster.restart_node(node1_id);
    let leader_again = cluster.wait_for_leader(ELECTION_TIMEOUT, None).unwrap();
    assert_eq!(leader_again.node_id(), node1_restarted.node_id());
    wait_read_index(&leader_again, ELECTION_TIMEOUT);
    assert!(leader_again.snapshot_index() >= compact_idx);
    assert!(leader_again.applied_index() >= last_idx);

    let log_restarted = Arc::new(RaftVolumeLog::from_node(Arc::clone(&leader_again)));
    let svc_restarted = VolumeService::open(
        cluster.blob_store.clone(),
        log_restarted,
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();
    assert_eq!(
        svc_restarted.read_file_bytes(vol_id, pre_ino).unwrap(),
        pre_data
    );
    assert_eq!(
        svc_restarted.read_file_bytes(vol_id, tail_ino).unwrap(),
        tail_data
    );

    // Continue writing cleanly on the restarted node.
    let post_data = vec![0x55; 4096];
    let post_ino = create_and_write_file(
        &svc_restarted,
        &cluster.blob_store,
        sess,
        &mut seq,
        ROOT_INODE,
        "after_restart.bin",
        &post_data,
    );
    assert_eq!(
        svc_restarted.read_file_bytes(vol_id, post_ino).unwrap(),
        post_data
    );
}

#[test]
fn learner_joins_compacted_cluster_via_install_snapshot_and_promotes_to_leader() {
    let mut cluster = StatefulVolumeCluster::start("learner-snap", 3, WalDurability::WriteOnly);
    let leader1 = cluster.wait_for_leader(ELECTION_TIMEOUT, None).unwrap();
    let leader1_log = Arc::new(RaftVolumeLog::from_node(Arc::clone(&leader1)));
    let svc1 = VolumeService::open(
        cluster.blob_store.clone(),
        leader1_log.clone(),
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();

    let vol_id: VolumeId = 77;
    svc1.create_volume(vol_id, VolumeConfig::default()).unwrap();
    let (sess, _, _) = svc1
        .open_session(vol_id, 0, job(42), PlacementEpoch(1), vec![])
        .unwrap();
    let mut seq = 0u64;
    let mut files = Vec::new();
    // Seed 68 files so inodes span both shard 0 (< 64) and shard 1 (>= 64), verifying
    // cross-shard CoW hydration and clean shard-0 reuse after InstallSnapshot + flush.
    let seed_count = (TREE_SHARD_FANOUT as usize) + 4;
    for i in 0..seed_count {
        let data = vec![0xA0u8.wrapping_add(i as u8); 4096];
        let ino = create_and_write_file(
            &svc1,
            &cluster.blob_store,
            sess,
            &mut seq,
            ROOT_INODE,
            &format!("seeded_{i:03}.bin"),
            &data,
        );
        files.push((ino, data));
    }
    let pre_flush_root = svc1.flush_volume(vol_id).unwrap();
    let (_, pre_cow) = VolumeTreeSnapshot::load(&*cluster.blob_store, pre_flush_root).unwrap();
    let pre_shard0_blob = *pre_cow
        .shard_blobs
        .get(&0)
        .expect("shard 0 must exist in flushed CoW tree");
    assert!(
        pre_cow.shard_blobs.contains_key(&1),
        "shard 1 must exist when seeding past TREE_SHARD_FANOUT"
    );

    // Add one unflushed file strictly in shard 1 BEFORE compaction so shard 0 stays clean
    // while shard 1 becomes dirty.
    let unflushed_data = vec![0xFA; 4096];
    let unflushed_ino = create_and_write_file(
        &svc1,
        &cluster.blob_store,
        sess,
        &mut seq,
        ROOT_INODE,
        "unflushed_before_compact.bin",
        &unflushed_data,
    );
    assert!(
        shard_for_inode(unflushed_ino) >= 1,
        "new file must land in shard >= 1"
    );
    files.push((unflushed_ino, unflushed_data));

    let compact_idx = leader1_log.last_index();
    leader1_log.compact_up_to(compact_idx).unwrap();
    wait_snapshot_index(&leader1, compact_idx, CATCHUP_TIMEOUT);

    // Spawn brand-new 4th node as learner with empty state_dir and add it to the cluster.
    let learner_id: NodeId = 4;
    let bound = BoundRaftNode::bind_ephemeral().expect("bind learner");
    let learner_addr = bound.addr;
    let mut learner_cfg = cluster.cluster_config();
    learner_cfg.learners.push(learner_id);
    learner_cfg.addrs.push((learner_id, learner_addr));
    let raft_cfg = RaftConfig::new(
        learner_id,
        learner_cfg,
        WalDurability::WriteOnly,
        Some(cluster.temp_dir.path().join("node-4")),
    );
    let learner = Arc::new(
        RaftNode::spawn(raft_cfg, VolumeRaftStateMachine::new(), Some(bound))
            .expect("spawn learner node"),
    );
    cluster.addrs.insert(learner_id, learner_addr);
    cluster.nodes.insert(learner_id, Arc::clone(&learner));

    leader1_log.add_learner(learner_id, learner_addr).unwrap();
    wait_applied(&learner, compact_idx, CATCHUP_TIMEOUT);
    wait_snapshot_index(&learner, compact_idx, CATCHUP_TIMEOUT);

    leader1_log.promote_learner(learner_id).unwrap();
    let new_leader_id = leader1_log
        .transfer_leadership(Some(learner_id), ELECTION_TIMEOUT)
        .expect("transfer leadership to promoted learner");
    assert_eq!(new_leader_id, learner_id);
    wait_read_index(&learner, ELECTION_TIMEOUT);

    let learner_log = Arc::new(RaftVolumeLog::from_node(Arc::clone(&learner)));
    let svc4 = VolumeService::open(
        cluster.blob_store.clone(),
        learner_log,
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();
    for (ino, want) in &files {
        assert_eq!(svc4.read_file_bytes(vol_id, *ino).unwrap(), *want);
    }
    // Flushing on the promoted learner must preserve every file across shards 0 and 1.
    // Note: ROOT_INODE (1, shard 0) was dirtied by inserting `unflushed_before_compact.bin` into
    // root dir; verify a subsequent flush modifying only a shard-1 file's data reuses shard 0
    // copy-on-write without rewriting shard 0!
    let new_root = svc4.flush_volume(vol_id).unwrap();
    let (_, after_flush1_cow) = VolumeTreeSnapshot::load(&*cluster.blob_store, new_root).unwrap();
    let shard0_after_flush1 = *after_flush1_cow.shard_blobs.get(&0).unwrap();
    assert!(after_flush1_cow.shard_blobs.contains_key(&1));
    assert_ne!(
        shard0_after_flush1, pre_shard0_blob,
        "root dir entry insertion dirties shard 0"
    );
    assert_eq!(
        svc4.read_snapshot_file_bytes(new_root, unflushed_ino)
            .unwrap(),
        vec![0xFA; 4096]
    );
    assert_eq!(
        svc4.read_snapshot_file_bytes(new_root, files[0].0).unwrap(),
        files[0].1
    );

    // Now mutate ONLY a shard-1 file's data extents (no root-dir mutation) and verify shard 0
    // is reused copy-on-write with the exact same BlobId!
    seq += 1;
    let ex_ep = match svc4
        .execute(VolumeRequestEnvelope {
            session_id: sess,
            seq,
            request: VolumeRequest::AcquireLease {
                inode: unflushed_ino,
                mode: LeaseMode::Exclusive,
            },
        })
        .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected lease response: {other:?}"),
    };
    let updated_shard1 = vec![0xFB; 4096];
    let (upd_blob, _) = cluster.blob_store.put_data(&updated_shard1).unwrap();
    seq += 1;
    svc4.execute(VolumeRequestEnvelope {
        session_id: sess,
        seq,
        request: VolumeRequest::Publish {
            inode: unflushed_ino,
            lease_epoch: ex_ep,
            deltas: vec![ExtentDelta {
                file_offset: 0,
                len: 4096,
                backing: ExtentBacking::Blob(BlobSlice {
                    blob_id: upd_blob,
                    offset: 0,
                    len: 4096,
                }),
            }],
            mtime_unix_ms: 60_000,
            expected_base_versions: None,
        },
    })
    .unwrap();
    let root_after_shard1_only = svc4.flush_volume(vol_id).unwrap();
    let (_, cow_after_shard1_only) =
        VolumeTreeSnapshot::load(&*cluster.blob_store, root_after_shard1_only).unwrap();
    assert_eq!(
        cow_after_shard1_only.shard_blobs.get(&0),
        Some(&shard0_after_flush1),
        "clean shard 0 must be reused copy-on-write after snapshot hydration"
    );
    assert_eq!(
        svc4.read_snapshot_file_bytes(root_after_shard1_only, files[0].0)
            .unwrap(),
        files[0].1
    );
    assert_eq!(
        svc4.read_snapshot_file_bytes(root_after_shard1_only, unflushed_ino)
            .unwrap(),
        updated_shard1
    );
}

#[test]
fn hydrate_cow_tree_fallback_marks_all_shards_dirty_on_missing_root_blob() {
    let cluster = StatefulVolumeCluster::start("hydrate-fallback", 1, WalDurability::InMemory);
    let node = cluster.wait_for_leader(ELECTION_TIMEOUT, None).unwrap();
    let raft_log = Arc::new(RaftVolumeLog::from_node(Arc::clone(&node)));
    let svc = VolumeService::open(
        cluster.blob_store.clone(),
        raft_log.clone(),
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();

    let vol_id: VolumeId = 88;
    svc.create_volume(vol_id, VolumeConfig::default()).unwrap();
    let (sess, _, _) = svc
        .open_session(vol_id, 0, job(11), PlacementEpoch(1), vec![])
        .unwrap();
    let mut seq = 0u64;
    // Seed 66 files across shard 0 and shard 1 and flush to `cluster.blob_store`.
    let mut files = Vec::new();
    for i in 0..((TREE_SHARD_FANOUT as usize) + 2) {
        let data = vec![0x30u8.wrapping_add(i as u8); 4096];
        let ino = create_and_write_file(
            &svc,
            &cluster.blob_store,
            sess,
            &mut seq,
            ROOT_INODE,
            &format!("f_{i:03}.bin"),
            &data,
        );
        files.push((ino, data));
    }
    svc.flush_volume(vol_id).unwrap();

    // Open a VolumeService against an EMPTY MemoryStore (simulating a missing/unreadable
    // prior `committed_root` during `hydrate_cow_trees_from_store`). The fallback MUST mark
    // every live shard dirty so the next `flush_volume` writes BOTH shard 0 and shard 1
    // instead of silently dropping shard 0.
    let empty_store = Arc::new(MemoryStore::new());
    let svc_fallback = VolumeService::open(
        empty_store.clone(),
        raft_log.clone(),
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();
    let rebuilt_root = svc_fallback.flush_volume(vol_id).unwrap();
    let (snap, cow) = VolumeTreeSnapshot::load(&*empty_store, rebuilt_root).unwrap();
    assert!(cow.shard_blobs.contains_key(&0), "shard 0 must be rebuilt");
    assert!(cow.shard_blobs.contains_key(&1), "shard 1 must be rebuilt");
    for (ino, _) in &files {
        assert!(
            snap.inodes.contains_key(ino),
            "inode {ino} must survive fallback rebuild flush"
        );
    }
}

struct RacingCompactionLog {
    inner: LocalWalVolumeLog,
    compacted_on_first_replay: AtomicUsize,
    compacted_watermark: AtomicU64,
    snapshot_bytes: Mutex<Option<(u64, Vec<u8>)>>,
}

impl VolumeLog for RacingCompactionLog {
    fn append(&self, payload: &[u8]) -> Result<u64, VolumeError> {
        self.inner.append(payload)
    }

    fn replay_from(&self, from_index: u64) -> Result<Vec<LogEntry>, VolumeError> {
        let call = self
            .compacted_on_first_replay
            .fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            // Simulate a concurrent compaction advancing past `from_index - 1` right before
            // `replay_from` returns clamped entries.
            let target = self.inner.last_index();
            self.compacted_watermark.store(target, Ordering::SeqCst);
            return Ok(Vec::new());
        }
        self.inner.replay_from(from_index)
    }

    fn leader_term(&self) -> LeaderTerm {
        self.inner.leader_term()
    }

    fn compact_up_to(&self, up_to_index: u64) -> Result<(), VolumeError> {
        self.inner.compact_up_to(up_to_index)
    }

    fn last_index(&self) -> u64 {
        self.inner.last_index()
    }

    fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, VolumeError> {
        let compacted = self.compacted_watermark.load(Ordering::SeqCst);
        if compacted == 0 {
            return Ok(None);
        }
        Ok(self.snapshot_bytes.lock().unwrap().clone())
    }

    fn compacted_up_to(&self) -> u64 {
        self.compacted_watermark.load(Ordering::SeqCst)
    }
}

#[test]
fn sync_from_log_retries_and_fails_closed_on_compaction_race() {
    let store = Arc::new(MemoryStore::new());
    let racing_log = Arc::new(RacingCompactionLog {
        inner: LocalWalVolumeLog::in_memory(),
        compacted_on_first_replay: AtomicUsize::new(0),
        compacted_watermark: AtomicU64::new(0),
        snapshot_bytes: Mutex::new(None),
    });

    // Open a standby service at index 0.
    let standby = VolumeService::open(
        store.clone(),
        racing_log.clone(),
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();
    assert_eq!(standby.last_applied_index(), 0);

    // Append real VolumeService commands into `racing_log.inner` via a separate writer and
    // feed the same entries into a `VolumeRaftStateMachine` to produce a valid RVVR snapshot.
    let writer = VolumeService::open(
        store.clone(),
        Arc::new(LocalWalVolumeLog::in_memory()),
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();
    writer.create_volume(123, VolumeConfig::default()).unwrap();
    let entries = writer.log().replay_from(1).unwrap();
    let mut sm = VolumeRaftStateMachine::new();
    for e in &entries {
        let idx = racing_log.append(&e.payload).unwrap();
        sm.apply(idx, e.term, &e.payload);
    }
    let snap_idx = sm.last_applied_index();
    let snap_bytes = sm.encode_to_bytes().unwrap();

    // 1. Stateless compaction race (no snapshot covers `compacted_up_to`) -> MUST fail closed!
    racing_log
        .compacted_on_first_replay
        .store(0, Ordering::SeqCst);
    let err = standby.sync_from_log().unwrap_err();
    assert!(
        matches!(err, VolumeError::CorruptLog(_)),
        "stateless compaction gap must fail closed with CorruptLog, got {err:?}"
    );

    // 2. Stateful compaction race (retry picks up covering RVVR snapshot) -> succeeds!
    racing_log
        .compacted_on_first_replay
        .store(0, Ordering::SeqCst);
    racing_log.compacted_watermark.store(0, Ordering::SeqCst);
    *racing_log.snapshot_bytes.lock().unwrap() = Some((snap_idx, snap_bytes));

    let synced = standby.sync_from_log().unwrap();
    assert_eq!(synced, snap_idx);
    assert!(
        racing_log.compacted_on_first_replay.load(Ordering::SeqCst) >= 2,
        "sync_from_log must have retried after observing the compaction race"
    );
    assert!(standby.gc_roots(123).is_ok());
}
