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
    BoundRaftNode, ClusterConfig, EntryKind, HardState, LogEntry as RaftLogEntry, NodeId,
    NoopStateMachine, PersistRequest, RaftConfig, RaftError, RaftNode, RaftWal, ReplicatedLog,
    Role, Snapshot as RaftSnapshot, StateMachine, WalDurability,
};
use rvisor_infra_volume::{
    EXTENT_ALIGN, ExtentBacking, ExtentDelta, HeldLease, InodeId, LeaseMode, ListenEndpoint,
    LocalWalVolumeLog, LockKind, LockResult, LogEntry, ManualClock, ROOT_INODE, RaftVolumeLog,
    RecallNotice, RecallReason, SessionId, SystemClock, TREE_SHARD_FANOUT, VOLUME_PROTO_VERSION,
    VOLUME_RAFT_SNAPSHOT_MAGIC, VOLUME_RAFT_SNAPSHOT_VERSION, VolumeClient, VolumeConfig,
    VolumeError, VolumeId, VolumeLog, VolumeRaftStateMachine, VolumeRequest, VolumeRequestEnvelope,
    VolumeResponse, VolumeServer, VolumeService, VolumeServiceConfig, VolumeTreeSnapshot,
    shard_for_inode, validate_raft_state_dir,
};
use rvisor_protocol::{JobId, LeaderTerm, PlacementEpoch, WireError};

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
    // so both file_leases and recall_heap are populated in the snapshot.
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
    let hint_deadline = Instant::now() + ELECTION_TIMEOUT;
    loop {
        match follower_b_log.append(b"noop") {
            Err(VolumeError::NotLeader {
                leader_hint: Some(hint),
                ..
            }) => {
                assert_eq!(hint, peer_hints[&leader1_id]);
                break;
            }
            Err(VolumeError::NotLeader {
                leader_hint: None, ..
            }) if Instant::now() < hint_deadline => {
                thread::sleep(Duration::from_millis(25));
            }
            other => panic!("expected NotLeader with resolved peer hint, got {other:?}"),
        }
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
    seq += 1;
    let link = svc1
        .execute(VolumeRequestEnvelope {
            session_id: sess,
            seq,
            request: VolumeRequest::Symlink {
                parent: ROOT_INODE,
                name: "link".into(),
                target: b"persisted_before_compact.bin".to_vec(),
                mode: 0o777,
                uid: 0,
                gid: 0,
            },
        })
        .unwrap();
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

    seq += 1;
    let restored_link = svc_restarted
        .execute(VolumeRequestEnvelope {
            session_id: sess,
            seq,
            request: VolumeRequest::Lookup {
                parent: ROOT_INODE,
                name: "link".into(),
            },
        })
        .unwrap();
    assert_eq!(
        restored_link, link,
        "symlink target after Raft snapshot reload"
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

fn test_crc32c(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0x82F6_3B78;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn resign_rvvr_snapshot(mut bytes: Vec<u8>) -> Vec<u8> {
    let body_len = bytes.len() - 4;
    let crc = test_crc32c(&bytes[..body_len]);
    bytes[body_len..].copy_from_slice(&crc.to_le_bytes());
    bytes
}

fn build_empty_legacy_rvvr_snapshot(
    version: u16,
    applied_index: u64,
    applied_term: u64,
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&VOLUME_RAFT_SNAPSHOT_MAGIC);
    out.extend_from_slice(&version.to_le_bytes());
    out.extend_from_slice(&applied_index.to_le_bytes());
    out.extend_from_slice(&applied_term.to_le_bytes());
    out.extend_from_slice(&1u64.to_le_bytes()); // next_session_id
    out.extend_from_slice(&0u64.to_le_bytes()); // leader_grace_until_ms
    out.extend_from_slice(&0u64.to_le_bytes()); // root_set_epoch
    for _ in 0..5 {
        // volumes, active_sessions, fenced_sessions, pauses, recall_queues
        out.extend_from_slice(&0u32.to_le_bytes());
    }
    let crc = test_crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

#[test]
fn raft_sm_undecodable_record_does_not_advance_applied_index_and_poisons_node() {
    let cluster = StatefulVolumeCluster::start("undecodable-fatal", 1, WalDurability::InMemory);
    let node = cluster.wait_for_leader(ELECTION_TIMEOUT, None).unwrap();
    let raft_log = Arc::new(RaftVolumeLog::from_node(Arc::clone(&node)));
    let svc = Arc::new(
        VolumeService::open(
            cluster.blob_store.clone(),
            raft_log.clone(),
            Arc::new(SystemClock),
            None,
            VolumeServiceConfig::default(),
        )
        .unwrap(),
    );

    // 1. Apply a valid v2 command and verify normal progress.
    svc.create_volume(
        700,
        VolumeConfig {
            tenant_id: 7,
            ..VolumeConfig::default()
        },
    )
    .unwrap();
    let good_idx = node.query_state(|sm| sm.last_applied_index()).unwrap();
    assert!(good_idx >= 1);

    // 2. A decodable command that returns a deterministic error (wrong-tenant OpenSession)
    //    must still advance last_applied_index and NOT poison the state machine.
    let mut bad_tenant_open = Vec::new();
    bad_tenant_open.extend_from_slice(&6u16.to_le_bytes()); // LOG_CMD_VERSION = 6
    bad_tenant_open.push(2u8); // LogCommand::OpenSession tag
    bad_tenant_open.extend_from_slice(&700u64.to_le_bytes()); // volume_id
    bad_tenant_open.extend_from_slice(&8u64.to_le_bytes()); // wrong tenant_id
    bad_tenant_open.extend_from_slice(&job(88).to_le_bytes());
    bad_tenant_open.extend_from_slice(&1u64.to_le_bytes()); // placement_epoch
    bad_tenant_open.extend_from_slice(&0u64.to_le_bytes()); // client_instance
    bad_tenant_open.extend_from_slice(&0u64.to_le_bytes()); // now_unix_ms
    bad_tenant_open.extend_from_slice(&0u64.to_le_bytes()); // resumed_recall_deadline_ms
    bad_tenant_open.extend_from_slice(&0u32.to_le_bytes()); // held_leases len = 0
    let det_receipt = node.propose(bad_tenant_open).unwrap();
    assert_eq!(det_receipt.response.first().copied(), Some(1));
    let after_det_idx = node.query_state(|sm| sm.last_applied_index()).unwrap();
    assert_eq!(
        after_det_idx, det_receipt.index,
        "deterministic command error on decoded record must advance last_applied_index"
    );
    assert!(
        node.query_state(|sm| sm.encode_snapshot().is_ok()).unwrap(),
        "deterministic command error must not poison snapshot encoding"
    );

    // Start a real VolumeServer backed by `svc` so we also verify serve_until halts and errors.
    let server =
        VolumeServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc)).unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let srv_handle = thread::spawn(move || server.serve_until(stop_srv));

    // 3. Propose an undecodable v1 LogCommand record directly to Raft.
    let mut v1_payload = Vec::new();
    v1_payload.extend_from_slice(&1u16.to_le_bytes()); // unsupported LOG_CMD_VERSION == 1
    v1_payload.push(1u8);
    let bad_index = match node.propose(v1_payload) {
        Ok(receipt) => receipt.index,
        Err(_) => after_det_idx + 1,
    };

    // The poisoned RaftNode MUST shut itself down promptly (leaving consensus), and any
    // subsequent proposal MUST be rejected with NodeStopped rather than committing.
    assert!(
        wait_until(Duration::from_secs(5), || node.is_stopped()),
        "poisoned RaftNode must stop itself promptly after fatal decode error"
    );
    assert!(!node.is_leader());
    assert!(!node.has_lease());
    assert!(matches!(
        node.query_state(|_| ()),
        Err(RaftError::NodeStopped)
    ));

    let dummy_v2 = encode_v2_announce_pause(job(99), 12345);
    assert!(
        matches!(node.propose(dummy_v2.clone()), Err(RaftError::NodeStopped)),
        "poisoned RaftNode must reject subsequent proposals with NodeStopped"
    );

    // The latched fatal error message MUST survive after the RaftNode stops.
    let latched = raft_log
        .fatal_error()
        .expect("RaftVolumeLog must retain fatal_error after node stops");
    assert!(
        latched.contains(&bad_index.to_string()) && latched.contains('1'),
        "fatal error should name index {bad_index} and version 1, got: {latched}"
    );

    // VolumeService::execute must immediately reject requests with CorruptLog naming index & version.
    let svc_err = svc
        .execute(VolumeRequestEnvelope {
            session_id: 0,
            seq: 0,
            request: VolumeRequest::GetVolumeInfo { volume_id: 700 },
        })
        .expect_err("poisoned VolumeService must stop serving requests");
    let svc_err_msg = svc_err.to_string();
    assert!(
        matches!(svc_err, VolumeError::CorruptLog(_)),
        "expected CorruptLog from poisoned service, got: {svc_err:?}"
    );
    assert!(
        svc_err_msg.contains(&bad_index.to_string()) && svc_err_msg.contains('1'),
        "service fatal error must name index {bad_index} and version 1, got: {svc_err_msg}"
    );

    // VolumeServer::serve_until must stop serving on its own and return Err(CorruptLog) naming index & version.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !srv_handle.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    if !srv_handle.is_finished() {
        stop.store(true, Ordering::SeqCst);
        let _ = srv_handle.join();
        panic!("VolumeServer::serve_until did not halt on fatal decode error");
    }
    let srv_err = srv_handle
        .join()
        .expect("server thread must not panic")
        .expect_err("VolumeServer::serve_until must exit with Err on fatal decode error");
    let srv_err_msg = srv_err.to_string();
    assert!(
        matches!(srv_err, VolumeError::CorruptLog(_)),
        "expected CorruptLog from VolumeServer, got: {srv_err:?}"
    );
    assert!(
        srv_err_msg.contains(&bad_index.to_string()) && srv_err_msg.contains('1'),
        "server fatal error must name index {bad_index} and version 1, got: {srv_err_msg}"
    );

    // 4. Truncated record, legacy v1/v2 records, and unknown command tag are fatal on
    //    VolumeRaftStateMachine::apply, do not advance last_applied_index, ignore subsequent
    //    entries, and refuse snapshots.
    for (label, bad_bytes, expected_substr) in [
        ("v1", vec![1u8, 0u8, 1u8], "version 1"),
        ("v2", vec![2u8, 0u8, 1u8], "version 2"),
        ("v3", vec![3u8, 0u8, 1u8], "version 3"),
        (
            "v4",
            announce_pause_at_version(4),
            "unsupported command version 4",
        ),
        (
            "v5",
            announce_pause_at_version(5),
            "unsupported command version 5",
        ),
        ("truncated", vec![6u8], "truncated"),
        ("unknown tag", vec![6u8, 0u8, 255u8], "version 6"),
    ] {
        let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut sm = VolumeRaftStateMachine::new().with_stop_signal(Arc::clone(&stop_flag));
        let resp = sm.apply(7, LeaderTerm(1), &bad_bytes);
        assert_eq!(resp.first().copied(), Some(1));
        assert_eq!(
            sm.last_applied_index(),
            0,
            "{label} record must not advance last_applied_index"
        );
        assert!(
            stop_flag.load(Ordering::SeqCst),
            "{label} record must trigger stop_signal"
        );
        let msg = sm
            .fatal_error()
            .expect("fatal_error must be set after undecodable record");
        assert!(
            msg.contains("index 7") && msg.contains(expected_substr),
            "{label} fatal error must name index 7 and `{expected_substr}`, got: {msg}"
        );
        // Subsequent valid entries must also be refused without advancing last_applied_index.
        let follow_resp = sm.apply(8, LeaderTerm(1), &dummy_v2);
        assert_eq!(follow_resp.first().copied(), Some(1));
        assert_eq!(
            sm.last_applied_index(),
            0,
            "subsequent entries must not apply after fatal decode error"
        );
        assert!(sm.encode_snapshot().is_err());
        assert!(sm.begin_async_snapshot().is_none());
    }

    // 5. Wrapping a node with `from_node_with_handle` preserves the fatal message even if the
    //    node already stopped before `RaftVolumeLog::from_node_with_handle` was called.
    {
        let bound = BoundRaftNode::<VolumeRaftStateMachine>::bind_ephemeral().unwrap();
        let cfg = ClusterConfig::voters_only(vec![(1, bound.addr)]);
        let sm = VolumeRaftStateMachine::new();
        let fatal = sm.fatal_handle();
        let raw_node = Arc::new(
            RaftNode::spawn(
                RaftConfig::new(1, cfg, WalDurability::InMemory, None),
                sm,
                Some(bound),
            )
            .unwrap(),
        );
        fatal.bind_node(&raw_node);
        assert!(wait_until(ELECTION_TIMEOUT, || raw_node.is_leader()));
        wait_read_index(&raw_node, ELECTION_TIMEOUT);
        let _ = raw_node.propose(vec![1u8, 0u8, 1u8]);
        assert!(wait_until(Duration::from_secs(5), || raw_node.is_stopped()));
        // Now wrap the ALREADY-STOPPED node with `from_node_with_handle`: message must survive.
        let wrapped = RaftVolumeLog::from_node_with_handle(Arc::clone(&raw_node), fatal);
        let msg = wrapped
            .fatal_error()
            .expect("from_node_with_handle must preserve fatal_error on an already-stopped node");
        assert!(msg.contains("version 1"), "got: {msg}");
        wrapped.shutdown();
    }
}

#[test]
fn snapshot_legacy_versions_refused_and_v7_validates_session_volume_and_tenant() {
    assert_eq!(
        VOLUME_RAFT_SNAPSHOT_VERSION, 7,
        "RVVR snapshot version must be 7"
    );

    // 1. Valid CRC32C v1..v6 RVVR snapshots must be refused cleanly on restore_from_bytes,
    //    StateMachine::restore_snapshot (InstallSnapshot path), and RaftNode::spawn.
    for legacy_ver in [1u16, 2u16, 3u16, 4u16, 5u16, 6u16] {
        let legacy_snap = build_empty_legacy_rvvr_snapshot(legacy_ver, 5, 1);
        let mut sm = VolumeRaftStateMachine::new();
        let err = sm
            .restore_from_bytes(&legacy_snap)
            .expect_err("legacy RVVR snapshot must be refused");
        assert!(
            matches!(err, VolumeError::Wire(WireError::UnsupportedVersion(v)) if v == legacy_ver),
            "expected UnsupportedVersion({legacy_ver}) for legacy RVVR snapshot, got: {err:?}"
        );
        let sm_err = StateMachine::restore_snapshot(&mut sm, &legacy_snap)
            .expect_err("InstallSnapshot restore_snapshot must refuse legacy RVVR snapshot");
        assert!(
            sm_err.contains(&legacy_ver.to_string()),
            "InstallSnapshot error should mention version {legacy_ver}, got: {sm_err}"
        );

        // Persist the legacy RVVR snapshot into a Raft state dir and confirm RaftNode::spawn refuses it.
        let dir = TempDirGuard::new(&format!("v{legacy_ver}-snap-spawn"));
        let raft_dir = dir.path().join("raft");
        let bound = BoundRaftNode::<VolumeRaftStateMachine>::bind_ephemeral().unwrap();
        let cluster_cfg = ClusterConfig::voters_only(vec![(1, bound.addr)]);
        {
            let (mut wal, _) =
                RaftWal::open_and_recover(&raft_dir, WalDurability::WriteOnly).unwrap();
            let req = PersistRequest {
                persist_id: 1,
                hard_state: Some(HardState {
                    term: LeaderTerm(1),
                    voted_for: Some(1),
                }),
                truncate_after: None,
                entries: Vec::new(),
                snapshot: Some(RaftSnapshot {
                    last_included_index: 5,
                    last_included_term: LeaderTerm(1),
                    config: cluster_cfg.clone(),
                    data: legacy_snap.clone().into(),
                }),
                snapshot_suffix: Vec::new(),
            };
            wal.apply_persist_group(&[req]).unwrap();
        }
        let spawn_err = RaftNode::spawn(
            RaftConfig::new(1, cluster_cfg, WalDurability::WriteOnly, Some(raft_dir)),
            VolumeRaftStateMachine::new(),
            Some(bound),
        )
        .err()
        .expect("RaftNode::spawn must refuse state dir containing legacy RVVR snapshot");
        assert!(
            spawn_err.to_string().contains(&legacy_ver.to_string()),
            "spawn error should mention unsupported version {legacy_ver}, got: {spawn_err}"
        );
    }

    // 2. Produce a genuine v6 RVVR snapshot with volume 700 (tenant 7) and an active session for tenant 7.
    let cluster = StatefulVolumeCluster::start("v6-snap-tenant", 1, WalDurability::InMemory);
    let node = cluster.wait_for_leader(ELECTION_TIMEOUT, None).unwrap();
    let raft_log = Arc::new(RaftVolumeLog::from_node(Arc::clone(&node)));
    let svc = VolumeService::open(
        cluster.blob_store.clone(),
        raft_log,
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();
    svc.create_volume(
        700,
        VolumeConfig {
            tenant_id: 7,
            ..VolumeConfig::default()
        },
    )
    .unwrap();
    let (sid, _, _) = svc
        .open_session_with_instance(
            700,
            7,
            JobId::new(1, 77),
            PlacementEpoch(1),
            0xCAFE_BABE,
            vec![],
        )
        .unwrap();
    assert!(sid > 0);

    let snap_v6 = node
        .query_state(|sm| sm.encode_snapshot().unwrap())
        .unwrap();
    assert_eq!(
        u16::from_le_bytes([snap_v6[4], snap_v6[5]]),
        VOLUME_RAFT_SNAPSHOT_VERSION
    );

    // Clean round-trip succeeds and preserves client_instance.
    let mut restored = VolumeRaftStateMachine::new();
    restored.restore_from_bytes(&snap_v6).unwrap();
    assert_eq!(restored.encode_to_bytes().unwrap(), snap_v6);
    assert_eq!(
        restored.session_client_instance(700, JobId::new(1, 77)),
        Some(0xCAFE_BABE)
    );

    // Refusing a legacy v2 snapshot on a POPULATED state machine must leave its volumes and sessions intact.
    let v2_snap = build_empty_legacy_rvvr_snapshot(2, 5, 1);
    let populated_v2_err = StateMachine::restore_snapshot(&mut restored, &v2_snap)
        .expect_err("populated state machine must refuse v2 RVVR snapshot");
    assert!(
        populated_v2_err.contains('2'),
        "populated restore_snapshot error should mention version 2, got: {populated_v2_err}"
    );
    assert_eq!(restored.volume_count(), 1);
    assert!(restored.fatal_error().is_none());
    assert_eq!(
        restored.encode_to_bytes().unwrap(),
        snap_v6,
        "failed v2 restore_snapshot must leave populated volumes and sessions intact"
    );

    // Locate the single active session record near the tail:
    // vol_id(8) + job_id(10) + session_id(8) + tenant_id(8) + placement_epoch(8)
    // + client_instance(8) + applied_seqs_len(4) + fenced_len(4) + pauses_len(4) + crc(4) = 66 bytes.
    let len = snap_v6.len();
    let vol_off = len - 66;
    let tenant_off = len - 40;
    assert_eq!(&snap_v6[vol_off..vol_off + 8], &700u64.to_le_bytes());
    assert_eq!(&snap_v6[tenant_off..tenant_off + 8], &7u64.to_le_bytes());

    // Mutate session tenant_id from 7 to 8 and re-sign CRC32C -> MUST fail with CorruptLog.
    let mut wrong_tenant_snap = snap_v6.clone();
    wrong_tenant_snap[tenant_off..tenant_off + 8].copy_from_slice(&8u64.to_le_bytes());
    let wrong_tenant_snap = resign_rvvr_snapshot(wrong_tenant_snap);
    let err_tenant = VolumeRaftStateMachine::new()
        .restore_from_bytes(&wrong_tenant_snap)
        .expect_err("v6 snapshot with mismatched session tenant must be refused");
    assert!(
        matches!(err_tenant, VolumeError::CorruptLog(_)),
        "expected CorruptLog for mismatched session tenant, got: {err_tenant:?}"
    );

    // Mutate session vol_id from 700 to missing volume 9999 and re-sign CRC32C -> MUST fail with CorruptLog.
    let mut missing_vol_snap = snap_v6;
    missing_vol_snap[vol_off..vol_off + 8].copy_from_slice(&9999u64.to_le_bytes());
    let missing_vol_snap = resign_rvvr_snapshot(missing_vol_snap);
    let err_missing = VolumeRaftStateMachine::new()
        .restore_from_bytes(&missing_vol_snap)
        .expect_err("v6 snapshot with session referencing missing volume must be refused");
    assert!(
        matches!(err_missing, VolumeError::CorruptLog(_)),
        "expected CorruptLog for missing-volume session, got: {err_missing:?}"
    );
}

fn wait_until<F>(timeout: Duration, mut cond: F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        thread::sleep(Duration::from_millis(5));
    }
    cond()
}

fn encode_v2_announce_pause(job_id: JobId, until_unix_ms: u64) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&6u16.to_le_bytes()); // LOG_CMD_VERSION = 6
    out.push(4u8); // LogCommand::AnnouncePause tag
    out.extend_from_slice(&job_id.to_le_bytes());
    out.extend_from_slice(&until_unix_ms.to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes()); // announced_epoch = PlacementEpoch(0)
    out
}

fn announce_pause_at_version(version: u16) -> Vec<u8> {
    let mut out = encode_v2_announce_pause(job(1), 1);
    out[..2].copy_from_slice(&version.to_le_bytes());
    out
}

#[test]
fn raft_3node_poisoned_leader_and_follower_leave_consensus_and_refuse_restart() {
    // Part 1: 3-node all-VolumeRaftStateMachine cluster (Fdatasync).
    // When an undecodable committed v1 record is applied:
    // - every node that applies it stops promptly (`is_stopped() == true`);
    // - the poisoned former leader ceases to be leader and rejects `propose`;
    // - restarting any node's state dir refuses at startup via `validate_raft_state_dir`.
    {
        let cluster = StatefulVolumeCluster::start("3node-poison-all", 3, WalDurability::Fdatasync);
        let mut logs: HashMap<NodeId, Arc<RaftVolumeLog<RaftNode<VolumeRaftStateMachine>>>> =
            HashMap::new();
        for (&id, node) in &cluster.nodes {
            logs.insert(id, Arc::new(RaftVolumeLog::from_node(Arc::clone(node))));
        }

        let leader = cluster.wait_for_leader(ELECTION_TIMEOUT, None).unwrap();
        let leader_id = leader.node_id();
        let leader_svc = VolumeService::open(
            cluster.blob_store.clone(),
            Arc::clone(&logs[&leader_id]) as Arc<dyn VolumeLog>,
            Arc::new(SystemClock),
            None,
            VolumeServiceConfig::default(),
        )
        .unwrap();
        leader_svc
            .create_volume(
                710,
                VolumeConfig {
                    tenant_id: 7,
                    ..VolumeConfig::default()
                },
            )
            .unwrap();
        let good_idx = leader.applied_index();
        for node in cluster.nodes.values() {
            assert!(
                wait_until(CATCHUP_TIMEOUT, || node.applied_index() >= good_idx),
                "node {} did not catch up to index {good_idx}",
                node.node_id()
            );
        }

        // Propose an undecodable v1 LogCommand directly to the leader.
        let mut v1_payload = Vec::new();
        v1_payload.extend_from_slice(&1u16.to_le_bytes());
        v1_payload.push(1u8);
        let bad_index = match leader.propose(v1_payload) {
            Ok(receipt) => receipt.index,
            Err(_) => good_idx + 1,
        };

        // The poisoned former leader MUST leave consensus promptly.
        assert!(
            wait_until(Duration::from_secs(5), || leader.is_stopped()),
            "poisoned former leader {} did not stop",
            leader_id
        );
        assert!(
            !leader.is_leader(),
            "poisoned leader must not remain leader"
        );
        assert!(
            !leader.has_lease(),
            "poisoned leader must not retain leader lease"
        );
        assert_eq!(leader.role(), Role::Follower);
        assert!(
            matches!(
                leader.propose(encode_v2_announce_pause(job(1), 100)),
                Err(RaftError::NodeStopped)
            ),
            "poisoned former leader must reject further proposals with NodeStopped"
        );
        let leader_fatal = logs[&leader_id]
            .fatal_error()
            .expect("poisoned leader must retain fatal_error after stopping");
        assert!(
            leader_fatal.contains(&bad_index.to_string()) && leader_fatal.contains('1'),
            "leader fatal_error must name index {bad_index} and version 1, got: {leader_fatal}"
        );

        // The remaining two followers form a quorum, elect a new leader, commit its Noop
        // (advancing commit_index >= bad_index), apply `bad_index`, and halt as well.
        assert!(
            wait_until(ELECTION_TIMEOUT, || {
                cluster.nodes.values().filter(|n| n.is_stopped()).count() >= 2
            }),
            "at least 2 of 3 nodes must halt after bad record commits"
        );

        // Give the third node a short bounded chance to observe commit_index and halt too
        // if it received the commit update before the second node stopped.
        let all_stopped = wait_until(Duration::from_millis(500), || {
            cluster.nodes.values().all(|n| n.is_stopped())
        });
        for (&id, node) in &cluster.nodes {
            if logs[&id].fatal_error().is_some() {
                assert!(
                    wait_until(Duration::from_secs(5), || node.is_stopped()),
                    "node {id} latched fatal_error but did not stop"
                );
                assert!(!node.is_leader());
                assert!(!node.has_lease());
            } else {
                // If the 3rd node did not receive the final leader_commit before the other two
                // halted, it is 1-of-3 and cannot become leader.
                assert!(
                    !all_stopped && !node.is_leader(),
                    "surviving 1-of-3 node {id} must not be leader"
                );
            }
        }

        // Shut down all nodes cleanly (idempotent on already-stopped nodes) so their WALs are
        // closed, then assert restarting ANY of the 3 nodes refuses at startup.
        for (&id, log) in &logs {
            log.shutdown();
            assert!(cluster.nodes[&id].is_stopped());
        }
        for id in 1u64..=3 {
            let dir = cluster.temp_dir.path().join(format!("node-{id}"));
            let err = validate_raft_state_dir(&dir, WalDurability::Fdatasync)
                .expect_err("restarting any node holding the undecodable record must refuse");
            assert!(
                matches!(err, VolumeError::CorruptLog(ref m) if m.contains("version 1")),
                "node {id} restart validation expected CorruptLog naming version 1, got: {err:?}"
            );
        }
    }

    // Part 2: Dedicated poisoned-follower test in a 3-node cluster.
    // Nodes 1 & 2 run `NoopStateMachine` (simulating newer-binary majority); Node 3 runs
    // `VolumeRaftStateMachine` as follower. When a version-5 record commits on Nodes 1 & 2 and
    // replicates to Follower Node 3, Node 3 stops immediately, stops ACKing appends, cannot be
    // elected or grant votes, and refuses restart.
    {
        let tmp = TempDirGuard::new("3node-poison-follower");
        let b1 = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().unwrap();
        let b2 = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().unwrap();
        let b3 = BoundRaftNode::<VolumeRaftStateMachine>::bind_ephemeral().unwrap();
        let addrs = vec![(1, b1.addr), (2, b2.addr), (3, b3.addr)];
        let cluster_cfg = ClusterConfig::voters_only(addrs);

        let dir1 = tmp.path().join("node-1");
        let dir2 = tmp.path().join("node-2");
        let dir3 = tmp.path().join("node-3");

        let cfg1 = RaftConfig::new(1, cluster_cfg.clone(), WalDurability::Fdatasync, Some(dir1));
        let cfg2 = RaftConfig::new(
            2,
            cluster_cfg.clone(),
            WalDurability::Fdatasync,
            Some(dir2.clone()),
        );
        let mut cfg3 = RaftConfig::new(
            3,
            cluster_cfg.clone(),
            WalDurability::Fdatasync,
            Some(dir3.clone()),
        );
        cfg3.election_timeout_min_ms = 500;
        cfg3.election_timeout_max_ms = 800;

        let n1 = Arc::new(RaftNode::spawn(cfg1, NoopStateMachine, Some(b1)).unwrap());
        let mut n2 = Some(Arc::new(
            RaftNode::spawn(cfg2, NoopStateMachine, Some(b2)).unwrap(),
        ));
        let sm3 = VolumeRaftStateMachine::new();
        let fatal3 = sm3.fatal_handle();
        let n3 = Arc::new(RaftNode::spawn(cfg3, sm3, Some(b3)).unwrap());
        let n3_log = Arc::new(RaftVolumeLog::from_node_with_handle(
            Arc::clone(&n3),
            fatal3,
        ));

        // Wait for a leader among {1, 2, 3}; if node 3 won, transfer leadership to node 1.
        assert!(
            wait_until(ELECTION_TIMEOUT, || {
                n1.is_leader() || n2.as_ref().unwrap().is_leader() || n3.is_leader()
            }),
            "mixed 3-node cluster must elect a leader"
        );
        if n3.is_leader() {
            n3.transfer_leadership(Some(1), ELECTION_TIMEOUT).unwrap();
            assert!(wait_until(ELECTION_TIMEOUT, || {
                n1.is_leader() || n2.as_ref().unwrap().is_leader()
            }));
        }
        let (leader, follower_noop_id) = if n1.is_leader() {
            (Arc::clone(&n1), 2u64)
        } else {
            (Arc::clone(n2.as_ref().unwrap()), 1u64)
        };
        assert!(
            wait_until(ELECTION_TIMEOUT, || leader.read_index().is_ok()),
            "mixed leader read_index barrier"
        );

        // Commit a valid v2 entry and confirm follower Node 3 applies it.
        let ok_receipt = leader
            .propose(encode_v2_announce_pause(job(10), 5_000))
            .unwrap();
        assert!(
            wait_until(CATCHUP_TIMEOUT, || n3.applied_index() >= ok_receipt.index),
            "follower node 3 did not apply valid v2 entry"
        );

        // Commit a complete v7 entry followed by another valid entry so leader_commit >= bad_idx
        // is guaranteed to reach follower Node 3.
        let bad_receipt = leader.propose(announce_pause_at_version(7)).unwrap();
        let _ = leader
            .propose(encode_v2_announce_pause(job(11), 6_000))
            .unwrap();

        // Follower Node 3 MUST stop promptly and retain the fatal error message.
        assert!(
            wait_until(Duration::from_secs(5), || n3.is_stopped()),
            "poisoned follower node 3 did not stop"
        );
        assert!(!n3.is_leader());
        assert!(!n3.has_lease());
        assert_eq!(n3.role(), Role::Follower);
        assert!(matches!(
            n3.propose(encode_v2_announce_pause(job(12), 7_000)),
            Err(RaftError::NodeStopped)
        ));
        let n3_fatal = n3_log
            .fatal_error()
            .expect("poisoned follower must retain fatal_error after stopping");
        assert!(
            n3_fatal.contains(&bad_receipt.index.to_string())
                && n3_fatal.contains("unsupported command version 7"),
            "follower fatal_error must name index {} and version 7, got: {n3_fatal}",
            bad_receipt.index
        );

        // Prove poisoned follower Node 3 does NOT acknowledge further appends:
        // shut down the other healthy Noop peer so only {leader, poisoned Node 3} remain.
        let other_healthy = if follower_noop_id == 2 {
            n2.take().unwrap()
        } else {
            Arc::clone(&n1)
        };
        other_healthy.shutdown();

        let no_quorum_res = leader.propose_with_timeout(
            encode_v2_announce_pause(job(13), 8_000),
            None,
            Duration::from_millis(600),
        );
        assert!(
            no_quorum_res.is_err(),
            "leader must NOT reach quorum via poisoned follower node 3, got: {no_quorum_res:?}"
        );

        // Shut down the leader and restart the stopped healthy peer so only {restarted healthy
        // peer, poisoned Node 3} exist: poisoned Node 3 must neither grant a vote nor win election.
        let leader_id = leader.node_id();
        leader.shutdown();
        let restart_addr = cluster_cfg
            .addrs
            .iter()
            .find(|&&(id, _)| id == follower_noop_id)
            .unwrap()
            .1;
        let restart_dir = tmp.path().join(format!("node-{follower_noop_id}"));
        let rebind_deadline = Instant::now() + Duration::from_secs(10);
        let bound_restart = loop {
            match BoundRaftNode::<NoopStateMachine>::bind(restart_addr) {
                Ok(b) => break b,
                Err(err) => {
                    assert!(
                        Instant::now() < rebind_deadline,
                        "could not rebind {restart_addr}: {err}"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
            }
        };
        let restarted = Arc::new(
            RaftNode::spawn(
                RaftConfig::new(
                    follower_noop_id,
                    cluster_cfg,
                    WalDurability::Fdatasync,
                    Some(restart_dir),
                ),
                NoopStateMachine,
                Some(bound_restart),
            )
            .unwrap(),
        );
        let read_res = restarted.read_index_with_timeout(Duration::from_millis(700));
        assert!(
            read_res.is_err(),
            "healthy peer {follower_noop_id} must not win election with only poisoned node 3 (leader {leader_id} stopped), got: {read_res:?}"
        );
        assert!(
            !n3.is_leader(),
            "poisoned follower node 3 must never become leader"
        );
        assert!(n3.is_stopped());

        restarted.shutdown();
        n3_log.shutdown();
        if let Some(n2) = n2 {
            n2.shutdown();
        }
        n1.shutdown();

        // Restart validation on Node 3's state dir must refuse the v7 record at startup.
        let restart_err = validate_raft_state_dir(&dir3, WalDurability::Fdatasync)
            .expect_err("restarting poisoned follower node 3 must refuse at startup");
        assert!(
            matches!(restart_err, VolumeError::CorruptLog(ref m) if m.contains("unsupported command version 7")),
            "expected CorruptLog naming version 7, got: {restart_err:?}"
        );
    }
}

#[test]
fn raft_inflight_write_behind_undecodable_record_returns_corrupt_log_without_applying() {
    // 1. Build a 3-node Fdatasync cluster with lease reads and generous election/quorum timers so
    //    we can hold followers partitioned while deterministically ordering an undecodable v1
    //    record K strictly ahead of an in-flight client CreateVolume(901) through VolumeServer.
    let tmp = TempDirGuard::new("inflight-behind-bad");
    let blob_store = Arc::new(LocalDirStore::open(tmp.path().join("blobs")).unwrap());
    let ids: [NodeId; 3] = [1, 2, 3];
    let mut bounds = Vec::with_capacity(3);
    let mut addr_list = Vec::with_capacity(3);
    for &id in &ids {
        let b = BoundRaftNode::<VolumeRaftStateMachine>::bind_ephemeral().unwrap();
        addr_list.push((id, b.addr));
        bounds.push(b);
    }
    let cluster_cfg = ClusterConfig::voters_only(addr_list);
    let mut nodes: HashMap<NodeId, Arc<RaftNode<VolumeRaftStateMachine>>> = HashMap::new();
    let mut logs: HashMap<NodeId, Arc<RaftVolumeLog<RaftNode<VolumeRaftStateMachine>>>> =
        HashMap::new();
    for (id, b) in ids.into_iter().zip(bounds) {
        let mut cfg = RaftConfig::new(
            id,
            cluster_cfg.clone(),
            WalDurability::Fdatasync,
            Some(tmp.path().join(format!("node-{id}"))),
        );
        cfg.election_timeout_min_ms = 2_000;
        cfg.election_timeout_max_ms = 3_000;
        cfg.check_quorum_timeout_ms = 4_000;
        cfg.lease_reads = true;
        cfg.lease_margin_ms = 50;
        let sm = VolumeRaftStateMachine::new();
        let fatal = sm.fatal_handle();
        let node = Arc::new(RaftNode::spawn(cfg, sm, Some(b)).unwrap());
        let log = Arc::new(RaftVolumeLog::from_node_with_handle(
            Arc::clone(&node),
            fatal,
        ));
        nodes.insert(id, node);
        logs.insert(id, log);
    }

    assert!(
        wait_until(ELECTION_TIMEOUT, || nodes.values().any(|n| n.is_leader())),
        "3-node cluster must elect a leader"
    );
    let leader_id = nodes
        .iter()
        .find(|(_, n)| n.is_leader())
        .map(|(&id, _)| id)
        .unwrap();
    let leader = Arc::clone(&nodes[&leader_id]);
    wait_read_index(&leader, ELECTION_TIMEOUT);
    let followers: Vec<Arc<RaftNode<VolumeRaftStateMachine>>> = nodes
        .iter()
        .filter(|&(&id, _)| id != leader_id)
        .map(|(_, n)| Arc::clone(n))
        .collect();

    let svc = Arc::new(
        VolumeService::open(
            blob_store.clone(),
            Arc::clone(&logs[&leader_id]) as Arc<dyn VolumeLog>,
            Arc::new(SystemClock),
            None,
            VolumeServiceConfig::default(),
        )
        .unwrap(),
    );
    let syncs_before_create = leader.wal_sync_count();
    svc.create_volume(
        700,
        VolumeConfig {
            tenant_id: 7,
            ..VolumeConfig::default()
        },
    )
    .unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || {
            leader.wal_sync_count() > syncs_before_create
        }),
        "initial CreateVolume(700) must finish local WAL sync before partitioning followers"
    );

    // Start a real VolumeServer loop backed by `svc` and connect a real TCP VolumeClient.
    let server =
        VolumeServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc)).unwrap();
    let bound_addr = server.bound_addr().clone();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let srv_handle = thread::spawn(move || server.serve_until(stop_srv));

    let mut client = VolumeClient::connect(&bound_addr).unwrap();
    client
        .set_timeouts(Some(Duration::from_secs(10)), Some(Duration::from_secs(10)))
        .unwrap();
    assert_eq!(client.handshake().unwrap(), VOLUME_PROTO_VERSION);
    // Confirm the client path and leader lease are warm.
    assert!(matches!(
        client
            .call(0, 0, VolumeRequest::GetVolumeInfo { volume_id: 700 })
            .unwrap(),
        VolumeResponse::VolumeInfo { volume_id: 700, .. }
    ));
    assert!(
        wait_until(Duration::from_secs(2), || leader.has_lease()),
        "leader must hold a read lease before partitioning followers"
    );

    let before_applied = svc.last_applied_index();
    let before_epoch = svc.root_set_epoch();

    // Partition both followers so neither K nor K+1 can commit until we heal one follower.
    for f in &followers {
        f.set_partitioned(true);
    }

    // Enqueue undecodable v1 record K first and wait for it to hit the leader's local WAL.
    let syncs_before_k = leader.wal_sync_count();
    let leader_k = Arc::clone(&leader);
    let mut v1_payload = Vec::new();
    v1_payload.extend_from_slice(&1u16.to_le_bytes());
    v1_payload.push(1u8);
    let k_handle = thread::spawn(move || leader_k.propose(v1_payload));
    assert!(
        wait_until(Duration::from_secs(5), || {
            leader.wal_sync_count() > syncs_before_k
        }),
        "undecodable entry K must be persisted to leader WAL before client write"
    );

    // Now send CreateVolume(901) from the real TCP client through VolumeServer -> VolumeService ->
    // RaftVolumeLog::append -> leader.propose, and wait for it to hit the leader's WAL behind K.
    let syncs_after_k = leader.wal_sync_count();
    let client_handle = thread::spawn(move || {
        client.call(
            0,
            1,
            VolumeRequest::CreateVolume {
                volume_id: 901,
                config: VolumeConfig {
                    tenant_id: 7,
                    ..VolumeConfig::default()
                },
            },
        )
    });
    assert!(
        wait_until(Duration::from_secs(5), || {
            leader.wal_sync_count() > syncs_after_k
        }),
        "in-flight client write CreateVolume(901) must be persisted to leader WAL behind K"
    );

    // Heal one follower so [K, K+1] commit together on the leader!
    followers[0].set_partitioned(false);

    let _ = k_handle.join().expect("K proposer thread must not panic");
    let client_res = client_handle.join().expect("client thread must not panic");
    match client_res {
        Err(VolumeError::CorruptLog(msg))
        | Err(VolumeError::Remote {
            code: 23,
            message: msg,
        }) => {
            assert!(
                msg.contains("version 1"),
                "client CorruptLog error must name version 1, got: {msg}"
            );
        }
        other => panic!(
            "in-flight write behind undecodable record MUST return Err(CorruptLog / wire code 23), never Ok; got: {other:?}"
        ),
    }

    // VolumeService's in-memory state MUST NOT contain volume 901 (last_applied_index and
    // root_set_epoch must be unchanged).
    assert_eq!(
        svc.last_applied_index(),
        before_applied,
        "in-flight write behind undecodable record must NOT advance VolumeService last_applied_index"
    );
    assert_eq!(
        svc.root_set_epoch(),
        before_epoch,
        "in-flight write behind undecodable record must NOT mutate VolumeService state"
    );

    // The real server loop must halt on its own and return Err(CorruptLog).
    assert!(
        wait_until(Duration::from_secs(5), || srv_handle.is_finished()),
        "VolumeServer::serve_until did not halt after fatal decode error"
    );
    let srv_err = srv_handle
        .join()
        .expect("server thread must not panic")
        .expect_err("VolumeServer must exit with Err(CorruptLog)");
    assert!(
        matches!(srv_err, VolumeError::CorruptLog(_)),
        "expected CorruptLog from VolumeServer, got: {srv_err:?}"
    );

    for log in logs.values() {
        log.shutdown();
    }

    // 2. Also verify direct `RaftVolumeLog::append` on an undecodable payload returns CorruptLog.
    let single = StatefulVolumeCluster::start("direct-append-bad", 1, WalDurability::InMemory);
    let single_node = single.wait_for_leader(ELECTION_TIMEOUT, None).unwrap();
    let single_log = RaftVolumeLog::from_node(Arc::clone(&single_node));
    let append_err = single_log
        .append(&[1u8, 0u8, 1u8])
        .expect_err("RaftVolumeLog::append of undecodable payload must return Err(CorruptLog)");
    assert!(
        matches!(append_err, VolumeError::CorruptLog(_)),
        "expected CorruptLog from RaftVolumeLog::append, got: {append_err:?}"
    );
    single_log.shutdown();
}

#[test]
fn validate_raft_state_dir_handles_empty_snapshot_plus_tail_and_torn_tail() {
    // 1. Empty directory and non-existent directory return Ok(()) without creating files.
    let tmp = TempDirGuard::new("validate-raft-dir");
    let absent_dir = tmp.path().join("does-not-exist");
    validate_raft_state_dir(&absent_dir, WalDurability::Fdatasync).unwrap();
    assert!(!absent_dir.exists());

    let empty_dir = tmp.path().join("empty");
    fs::create_dir_all(&empty_dir).unwrap();
    validate_raft_state_dir(&empty_dir, WalDurability::Fdatasync).unwrap();
    assert!(!empty_dir.join("raft.wal").exists());
    assert!(!empty_dir.join("raft.snap").exists());

    // 2. Valid v2 RVVR snapshot + valid v2 WAL tail -> Ok(()); snapshot + v1 tail -> Err.
    let mut sm = VolumeRaftStateMachine::new();
    let v2_tail = encode_v2_announce_pause(job(42), 9_999);
    assert!(sm.apply(1, LeaderTerm(1), &v2_tail).is_empty());
    let valid_v2_snap = sm.encode_to_bytes().unwrap();

    let snap_tail_dir = tmp.path().join("snap-plus-tail");
    let cfg = ClusterConfig::voters_only(vec![(1, "127.0.0.1:1".parse().unwrap())]);
    {
        let (mut wal, _) =
            RaftWal::open_and_recover(&snap_tail_dir, WalDurability::Fdatasync).unwrap();
        let req_snap = PersistRequest {
            persist_id: 1,
            hard_state: Some(HardState {
                term: LeaderTerm(1),
                voted_for: Some(1),
            }),
            truncate_after: None,
            entries: Vec::new(),
            snapshot: Some(RaftSnapshot {
                last_included_index: 1,
                last_included_term: LeaderTerm(1),
                config: cfg.clone(),
                data: valid_v2_snap.into(),
            }),
            snapshot_suffix: Vec::new(),
        };
        let req_tail = PersistRequest {
            persist_id: 2,
            hard_state: None,
            truncate_after: None,
            entries: vec![RaftLogEntry {
                index: 2,
                term: LeaderTerm(1),
                kind: EntryKind::Normal,
                payload: encode_v2_announce_pause(job(43), 10_000),
            }],
            snapshot: None,
            snapshot_suffix: Vec::new(),
        };
        wal.apply_persist_group(&[req_snap]).unwrap();
        wal.apply_persist_group(&[req_tail]).unwrap();
    }
    validate_raft_state_dir(&snap_tail_dir, WalDurability::Fdatasync)
        .expect("valid v2 snapshot + valid v2 WAL tail must pass validation");

    // Appending an undecodable v1 tail entry after the valid v2 snapshot must be refused.
    {
        let (mut wal, _) =
            RaftWal::open_and_recover(&snap_tail_dir, WalDurability::Fdatasync).unwrap();
        let req_bad_tail = PersistRequest {
            persist_id: 3,
            hard_state: None,
            truncate_after: None,
            entries: vec![RaftLogEntry {
                index: 3,
                term: LeaderTerm(1),
                kind: EntryKind::Normal,
                payload: vec![1u8, 0u8, 1u8],
            }],
            snapshot: None,
            snapshot_suffix: Vec::new(),
        };
        wal.apply_persist_group(&[req_bad_tail]).unwrap();
    }
    let bad_tail_err = validate_raft_state_dir(&snap_tail_dir, WalDurability::Fdatasync)
        .expect_err("valid v2 snapshot + v1 WAL tail must be refused");
    assert!(
        matches!(bad_tail_err, VolumeError::CorruptLog(ref m) if m.contains("version 1")),
        "expected CorruptLog naming version 1 for v1 WAL tail, got: {bad_tail_err:?}"
    );

    // 3. Log whose last record is partially written (torn tail) is tolerated just like recovery.
    let torn_dir = tmp.path().join("torn-tail");
    {
        let (mut wal, _) = RaftWal::open_and_recover(&torn_dir, WalDurability::Fdatasync).unwrap();
        let req = PersistRequest {
            persist_id: 1,
            hard_state: Some(HardState {
                term: LeaderTerm(1),
                voted_for: Some(1),
            }),
            truncate_after: None,
            entries: vec![
                RaftLogEntry {
                    index: 1,
                    term: LeaderTerm(1),
                    kind: EntryKind::Normal,
                    payload: encode_v2_announce_pause(job(50), 1_000),
                },
                RaftLogEntry {
                    index: 2,
                    term: LeaderTerm(1),
                    kind: EntryKind::Normal,
                    payload: encode_v2_announce_pause(job(51), 2_000),
                },
            ],
            snapshot: None,
            snapshot_suffix: Vec::new(),
        };
        wal.apply_persist_group(&[req]).unwrap();
    }
    let wal_path = torn_dir.join("raft.wal");
    let raw = fs::read(&wal_path).unwrap();
    // The file ends in reserved zeros; cut it inside the last record so that is partially written.
    let records_end = raw.iter().rposition(|&b| b != 0).unwrap() + 1;
    fs::write(&wal_path, &raw[..records_end - 5]).unwrap();
    validate_raft_state_dir(&torn_dir, WalDurability::Fdatasync)
        .expect("partially written last WAL record must be tolerated like RaftWal recovery");
}

#[test]
fn three_node_raft_reopen_preserves_applied_seqs_across_dropped_reply_and_snapshot() {
    let mut cluster = StatefulVolumeCluster::start("dedup-3node", 3, WalDurability::WriteOnly);
    let leader1 = cluster.wait_for_leader(ELECTION_TIMEOUT, None).unwrap();
    let leader1_id = leader1.node_id();
    let followers = cluster.followers_of(leader1_id);
    assert_eq!(followers.len(), 2);
    let follower_b_id = followers[0].node_id();
    let follower_c_id = followers[1].node_id();

    let leader1_log = Arc::new(RaftVolumeLog::from_node(Arc::clone(&leader1)));
    let svc1 = Arc::new(
        VolumeService::open(
            cluster.blob_store.clone(),
            leader1_log.clone(),
            Arc::new(SystemClock),
            None,
            VolumeServiceConfig::default(),
        )
        .unwrap(),
    );

    let vol_id = 601u64;
    svc1.create_volume(vol_id, VolumeConfig::default()).unwrap();

    // Bind a real TCP VolumeServer on leader 1.
    let server = VolumeServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc1))
        .unwrap()
        .spawn();
    let rvisor_infra_volume::BoundAddress::Tcp(srv_addr) = *server.bound_addr() else {
        panic!("expected TCP address");
    };

    let j = job(601);
    let client_inst = 0xDEAD_BEEF_1234_5678u64;

    // Open session over real TCP with non-zero client_instance.
    let mut c1 = VolumeClient::connect_tcp(srv_addr).unwrap();
    assert_eq!(c1.handshake().unwrap(), VOLUME_PROTO_VERSION);
    let sid1 = match c1
        .call(
            0,
            0,
            VolumeRequest::OpenSession {
                volume_id: vol_id,
                tenant_id: 0,
                job_id: j,
                placement_epoch: PlacementEpoch(1),
                client_instance: client_inst,
                held_leases: vec![],
            },
        )
        .unwrap()
    {
        VolumeResponse::SessionOpened { session_id, .. } => session_id,
        other => panic!("expected SessionOpened, got {other:?}"),
    };

    // Commit Create (seq 1), Rename (seq 2), Unlink (seq 3) and simulate client losing
    // each reply by closing TCP connection, reconnecting, reopening with same client_instance
    // & epoch, and replaying the exact same seq against the same leader.
    let created = match c1
        .call(
            sid1,
            1,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "raft_once.txt".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("expected Attr, got {other:?}"),
    };
    drop(c1);

    let mut c2 = VolumeClient::connect_tcp(srv_addr).unwrap();
    assert_eq!(c2.handshake().unwrap(), VOLUME_PROTO_VERSION);
    let sid2 = match c2
        .call(
            0,
            0,
            VolumeRequest::OpenSession {
                volume_id: vol_id,
                tenant_id: 0,
                job_id: j,
                placement_epoch: PlacementEpoch(1),
                client_instance: client_inst,
                held_leases: vec![],
            },
        )
        .unwrap()
    {
        VolumeResponse::SessionOpened { session_id, .. } => session_id,
        other => panic!("expected SessionOpened, got {other:?}"),
    };
    assert_ne!(sid2, sid1);
    let replayed_create = c2
        .call(
            sid2,
            1,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "raft_once.txt".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .expect("replayed Create after reopen on 3-node leader must succeed from dedup table");
    assert_eq!(
        replayed_create,
        VolumeResponse::Attr {
            attr: created.clone()
        }
    );

    let renamed = match c2
        .call(
            sid2,
            2,
            VolumeRequest::Rename {
                old_parent: ROOT_INODE,
                old_name: "raft_once.txt".into(),
                new_parent: ROOT_INODE,
                new_name: "raft_renamed.txt".into(),
            },
        )
        .unwrap()
    {
        VolumeResponse::Renamed {
            attr,
            replaced_inode,
        } => {
            assert_eq!(replaced_inode, None);
            attr
        }
        other => panic!("expected Renamed, got {other:?}"),
    };
    assert_eq!(renamed.inode, created.inode);
    drop(c2);

    let mut c3 = VolumeClient::connect_tcp(srv_addr).unwrap();
    assert_eq!(c3.handshake().unwrap(), VOLUME_PROTO_VERSION);
    let sid3 = match c3
        .call(
            0,
            0,
            VolumeRequest::OpenSession {
                volume_id: vol_id,
                tenant_id: 0,
                job_id: j,
                placement_epoch: PlacementEpoch(1),
                client_instance: client_inst,
                held_leases: vec![],
            },
        )
        .unwrap()
    {
        VolumeResponse::SessionOpened { session_id, .. } => session_id,
        other => panic!("expected SessionOpened, got {other:?}"),
    };
    assert_eq!(
        c3.call(
            sid3,
            2,
            VolumeRequest::Rename {
                old_parent: ROOT_INODE,
                old_name: "raft_once.txt".into(),
                new_parent: ROOT_INODE,
                new_name: "raft_renamed.txt".into(),
            },
        )
        .unwrap(),
        VolumeResponse::Renamed {
            attr: renamed.clone(),
            replaced_inode: None,
        }
    );

    assert_eq!(
        c3.call(
            sid3,
            3,
            VolumeRequest::Unlink {
                parent: ROOT_INODE,
                name: "raft_renamed.txt".into(),
                is_dir: false,
            },
        )
        .unwrap(),
        VolumeResponse::Unlinked {
            deleted_inode: created.inode,
        }
    );
    drop(c3);

    // Wait for both followers to apply all entries and verify identical client_instance and
    // applied_seqs count on leader and followers.
    let target_idx = leader1_log.last_index();
    for f in &followers {
        wait_applied(f, target_idx, CATCHUP_TIMEOUT);
    }
    let leader_inst = leader1
        .query_state(move |sm| sm.session_client_instance(vol_id, j))
        .unwrap();
    let leader_dedup_cnt = leader1
        .query_state(move |sm| sm.session_applied_seq_count(vol_id, j))
        .unwrap();
    assert_eq!(leader_inst, Some(client_inst));
    assert_eq!(leader_dedup_cnt, Some(3));
    for f in &followers {
        assert_eq!(
            f.query_state(move |sm| sm.session_client_instance(vol_id, j))
                .unwrap(),
            Some(client_inst),
            "follower {} must replicate client_instance identically",
            f.node_id()
        );
        assert_eq!(
            f.query_state(move |sm| sm.session_applied_seq_count(vol_id, j))
                .unwrap(),
            Some(3),
            "follower {} must replicate applied_seqs identically",
            f.node_id()
        );
    }

    // Kill follower C, compact leader 1 into an RVVR v4 snapshot, restart follower C so it
    // catches up via InstallSnapshot, then transfer leadership to follower C and verify
    // reopening with the SAME client_instance & epoch still answers seq 1, 2, 3 from dedup!
    drop(followers);
    server.shutdown();
    cluster.kill_node(follower_c_id);

    // Append one more entry while C is down, then compact strictly past `target_idx`.
    let _ = svc1
        .execute(VolumeRequestEnvelope {
            session_id: sid3,
            seq: 4,
            request: VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "after_c_down.txt".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        })
        .unwrap();
    let compact_idx = leader1_log.last_index();
    leader1_log.compact_up_to(compact_idx).unwrap();
    wait_snapshot_index(&leader1, compact_idx, CATCHUP_TIMEOUT);

    let follower_c = cluster.restart_node(follower_c_id);
    wait_applied(&follower_c, compact_idx, CATCHUP_TIMEOUT);
    wait_snapshot_index(&follower_c, compact_idx, CATCHUP_TIMEOUT);

    assert_eq!(
        follower_c
            .query_state(move |sm| sm.session_client_instance(vol_id, j))
            .unwrap(),
        Some(client_inst)
    );
    assert_eq!(
        follower_c
            .query_state(move |sm| sm.session_applied_seq_count(vol_id, j))
            .unwrap(),
        Some(4)
    );

    let new_leader = leader1_log
        .transfer_leadership(Some(follower_c_id), ELECTION_TIMEOUT)
        .unwrap();
    assert_eq!(new_leader, follower_c_id);
    wait_read_index(&follower_c, ELECTION_TIMEOUT);

    let svc_c = VolumeService::open(
        cluster.blob_store.clone(),
        Arc::new(RaftVolumeLog::from_node(Arc::clone(&follower_c))),
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();
    let (sid4, _, _) = svc_c
        .open_session_with_instance(vol_id, 0, j, PlacementEpoch(1), client_inst, vec![])
        .unwrap();
    assert_eq!(
        svc_c
            .execute(VolumeRequestEnvelope {
                session_id: sid4,
                seq: 3,
                request: VolumeRequest::Unlink {
                    parent: ROOT_INODE,
                    name: "raft_renamed.txt".into(),
                    is_dir: false,
                },
            })
            .unwrap(),
        VolumeResponse::Unlinked {
            deleted_inode: created.inode,
        },
        "replayed Unlink after snapshot + InstallSnapshot + reopen must succeed from preserved applied_seqs"
    );
    let _ = follower_b_id;
}

#[test]
fn three_node_raft_pause_clears_on_newer_epoch_prunes_on_tick_and_survives_snapshot() {
    use rvisor_infra_volume::Clock;

    let mut cluster = StatefulVolumeCluster::start("pause-3node", 3, WalDurability::WriteOnly);
    let leader1 = cluster.wait_for_leader(ELECTION_TIMEOUT, None).unwrap();
    let leader1_id = leader1.node_id();
    let followers = cluster.followers_of(leader1_id);
    assert_eq!(followers.len(), 2);
    let follower_c_id = followers[1].node_id();

    let t0 = 100_000u64;
    let clock = Arc::new(ManualClock::new(t0));
    let cfg = VolumeServiceConfig::default();
    let silence_ms = cfg.recall_silence_ms;
    let leader1_log = Arc::new(RaftVolumeLog::from_node(Arc::clone(&leader1)));
    let svc1 = VolumeService::open(
        cluster.blob_store.clone(),
        leader1_log.clone(),
        clock.clone(),
        None,
        cfg,
    )
    .unwrap();

    let vol_id = 602u64;
    svc1.create_volume(vol_id, VolumeConfig::default()).unwrap();
    let job_a = job(701);
    let job_b = job(702);

    let (sess_a, _, _) = svc1
        .open_session(vol_id, 0, job_a, PlacementEpoch(5), vec![])
        .unwrap();
    let (sess_b, _, _) = svc1
        .open_session(vol_id, 0, job_b, PlacementEpoch(1), vec![])
        .unwrap();

    // Job A creates a file and acquires an Exclusive lease at t0; Job B contends to trigger a
    // recall with initial silence_deadline = t0 + S.
    let f1 = match svc1
        .execute(VolumeRequestEnvelope {
            session_id: sess_a,
            seq: 1,
            request: VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "raft_pause_recall.bin".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        })
        .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };
    let e1 = match svc1
        .execute(VolumeRequestEnvelope {
            session_id: sess_a,
            seq: 2,
            request: VolumeRequest::AcquireLease {
                inode: f1,
                mode: LeaseMode::Exclusive,
            },
        })
        .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("expected LeaseGranted, got {other:?}"),
    };
    assert!(matches!(
        svc1.execute(VolumeRequestEnvelope {
            session_id: sess_b,
            seq: 1,
            request: VolumeRequest::AcquireLease {
                inode: f1,
                mode: LeaseMode::Exclusive,
            },
        })
        .unwrap(),
        VolumeResponse::LeasePendingRecall { holder_job_id } if holder_job_id == job_a
    ));

    // Announce pause for job_a at epoch 5 (until 160_000) and job_b at epoch 1 (until 105_000).
    let pause_until_a = t0 + 60_000;
    let pause_until_b = t0 + 5_000;
    svc1.execute(VolumeRequestEnvelope {
        session_id: sess_a,
        seq: 3,
        request: VolumeRequest::AnnouncePause {
            job_id: job_a,
            until_unix_ms: pause_until_a,
        },
    })
    .unwrap();
    svc1.execute(VolumeRequestEnvelope {
        session_id: sess_b,
        seq: 2,
        request: VolumeRequest::AnnouncePause {
            job_id: job_b,
            until_unix_ms: pause_until_b,
        },
    })
    .unwrap();

    // Same-epoch OpenSession for job_a MUST keep its pause and original recall silence deadline.
    let _ = svc1
        .open_session(vol_id, 0, job_a, PlacementEpoch(5), vec![])
        .unwrap();

    let idx1 = leader1_log.last_index();
    for f in &followers {
        wait_applied(f, idx1, CATCHUP_TIMEOUT);
    }

    assert_eq!(
        svc1.pause_entry(job_a),
        Some((pause_until_a, PlacementEpoch(5)))
    );
    assert_eq!(
        svc1.pause_entry(job_b),
        Some((pause_until_b, PlacementEpoch(1)))
    );
    assert_eq!(
        svc1.file_recall_silence_deadline(vol_id, f1, job_a),
        Some(t0 + silence_ms)
    );
    for f in &followers {
        assert_eq!(
            f.query_state(move |sm| sm.pause_entry(job_a)).unwrap(),
            Some((pause_until_a, PlacementEpoch(5))),
            "follower {} must preserve job_a pause across same-epoch OpenSession",
            f.node_id()
        );
        assert_eq!(
            f.query_state(move |sm| sm.pause_entry(job_b)).unwrap(),
            Some((pause_until_b, PlacementEpoch(1))),
            "follower {} must replicate job_b pause",
            f.node_id()
        );
        assert_eq!(
            f.query_state(move |sm| sm.file_recall_silence_deadline(vol_id, f1, job_a))
                .unwrap(),
            Some(t0 + silence_ms),
            "follower {} must keep original silence deadline across same-epoch OpenSession",
            f.node_id()
        );
    }

    // Verify pause map survives RVVR snapshot encode/restore AND InstallSnapshot to lagging follower C.
    let snap_bytes = leader1
        .query_state(|sm| sm.encode_snapshot().unwrap())
        .unwrap();
    let mut fresh_sm = VolumeRaftStateMachine::new();
    fresh_sm.restore_from_bytes(&snap_bytes).unwrap();
    assert_eq!(
        fresh_sm.pause_entry(job_a),
        Some((pause_until_a, PlacementEpoch(5)))
    );
    assert_eq!(
        fresh_sm.pause_entry(job_b),
        Some((pause_until_b, PlacementEpoch(1)))
    );
    assert_eq!(fresh_sm.pause_count(), 2);

    drop(followers);
    cluster.kill_node(follower_c_id);
    // Advance one entry while C is down, then compact strictly past idx1 so C catches up via snapshot.
    let _ = svc1
        .open_session(vol_id, 0, job_b, PlacementEpoch(1), vec![])
        .unwrap();
    let compact_idx = leader1_log.last_index();
    leader1_log.compact_up_to(compact_idx).unwrap();
    wait_snapshot_index(&leader1, compact_idx, CATCHUP_TIMEOUT);

    let follower_c = cluster.restart_node(follower_c_id);
    wait_applied(&follower_c, compact_idx, CATCHUP_TIMEOUT);
    wait_snapshot_index(&follower_c, compact_idx, CATCHUP_TIMEOUT);
    assert_eq!(
        follower_c
            .query_state(move |sm| sm.pause_entry(job_a))
            .unwrap(),
        Some((pause_until_a, PlacementEpoch(5)))
    );
    assert_eq!(
        follower_c
            .query_state(move |sm| sm.pause_entry(job_b))
            .unwrap(),
        Some((pause_until_b, PlacementEpoch(1)))
    );

    // Advance clock to 105_000 (job_b's pause expired, job_a's still active) and tick on leader.
    clock.advance_ms(5_000);
    assert_eq!(svc1.tick_timeouts().unwrap(), 0);
    let prune_idx = leader1_log.last_index();
    assert!(
        prune_idx > compact_idx,
        "tick_timeouts must append a replicated PruneExpiredPauses entry"
    );
    let all_followers = cluster.followers_of(leader1_id);
    for f in &all_followers {
        wait_applied(f, prune_idx, CATCHUP_TIMEOUT);
    }
    assert_eq!(svc1.pause_entry(job_b), None);
    assert_eq!(
        svc1.pause_entry(job_a),
        Some((pause_until_a, PlacementEpoch(5)))
    );
    for f in &all_followers {
        assert_eq!(
            f.query_state(move |sm| sm.pause_entry(job_b)).unwrap(),
            None,
            "follower {} must prune expired job_b pause on replicated tick",
            f.node_id()
        );
        assert_eq!(
            f.query_state(move |sm| sm.pause_entry(job_a)).unwrap(),
            Some((pause_until_a, PlacementEpoch(5))),
            "follower {} must retain unexpired job_a pause",
            f.node_id()
        );
    }

    // Advance past t0 + S to t1 = 110_000 (still well before pause_until_a = 160_000).
    // Newer-epoch OpenSession for job_a (epoch 6 > 5) re-presenting f1 clears job_a's pause
    // and resets the pending recall deadline to t1 + S identically on leader & followers.
    clock.advance_ms(5_000);
    let t1 = clock.now_unix_ms();
    assert!(t1 > t0 + silence_ms);
    let expected_resumed_deadline = t1 + silence_ms;
    assert!(expected_resumed_deadline < pause_until_a);

    let (_sess_a2, _, revoked) = svc1
        .open_session(
            vol_id,
            0,
            job_a,
            PlacementEpoch(6),
            vec![HeldLease::File {
                inode: f1,
                mode: LeaseMode::Exclusive,
                epoch: e1,
            }],
        )
        .unwrap();
    assert!(revoked.is_empty());
    let clear_idx = leader1_log.last_index();
    for f in &all_followers {
        wait_applied(f, clear_idx, CATCHUP_TIMEOUT);
    }
    assert_eq!(svc1.pause_entry(job_a), None);
    assert_eq!(svc1.pause_count(), 0);
    assert_eq!(
        svc1.file_recall_silence_deadline(vol_id, f1, job_a),
        Some(expected_resumed_deadline)
    );
    for f in &all_followers {
        assert_eq!(
            f.query_state(move |sm| sm.pause_entry(job_a)).unwrap(),
            None
        );
        assert_eq!(f.query_state(|sm| sm.pause_count()).unwrap(), 0);
        assert_eq!(
            f.query_state(move |sm| sm.file_recall_silence_deadline(vol_id, f1, job_a))
                .unwrap(),
            Some(expected_resumed_deadline),
            "follower {} must agree on resumed recall deadline t1 + S",
            f.node_id()
        );
    }

    // Verify the resumed recall deadline survives RVVR snapshot encode/restore AND
    // InstallSnapshot to lagging follower C.
    let snap2_bytes = leader1
        .query_state(|sm| sm.encode_snapshot().unwrap())
        .unwrap();
    let mut fresh_sm2 = VolumeRaftStateMachine::new();
    fresh_sm2.restore_from_bytes(&snap2_bytes).unwrap();
    assert_eq!(
        fresh_sm2.file_recall_silence_deadline(vol_id, f1, job_a),
        Some(expected_resumed_deadline)
    );

    drop(all_followers);
    cluster.kill_node(follower_c_id);
    let (sess_b2, _, _) = svc1
        .open_session(vol_id, 0, job_b, PlacementEpoch(1), vec![])
        .unwrap();
    let compact2_idx = leader1_log.last_index();
    leader1_log.compact_up_to(compact2_idx).unwrap();
    wait_snapshot_index(&leader1, compact2_idx, CATCHUP_TIMEOUT);

    let follower_c = cluster.restart_node(follower_c_id);
    wait_applied(&follower_c, compact2_idx, CATCHUP_TIMEOUT);
    wait_snapshot_index(&follower_c, compact2_idx, CATCHUP_TIMEOUT);
    assert_eq!(
        follower_c
            .query_state(move |sm| sm.file_recall_silence_deadline(vol_id, f1, job_a))
            .unwrap(),
        Some(expected_resumed_deadline),
        "resumed recall deadline must survive InstallSnapshot to lagging follower"
    );

    // Tick at t1 and t1 + S - 1 keeps the lease; tick at t1 + S revokes it (not pause_until_a).
    assert_eq!(svc1.tick_timeouts().unwrap(), 0);
    clock.advance_ms(silence_ms - 1);
    assert_eq!(svc1.tick_timeouts().unwrap(), 0);
    clock.advance_ms(1);
    assert_eq!(clock.now_unix_ms(), expected_resumed_deadline);
    assert_eq!(svc1.tick_timeouts().unwrap(), 1);

    let revoke_idx = leader1_log.last_index();
    let all_followers = cluster.followers_of(leader1_id);
    for f in &all_followers {
        wait_applied(f, revoke_idx, CATCHUP_TIMEOUT);
        assert_eq!(
            f.query_state(move |sm| sm.file_recall_silence_deadline(vol_id, f1, job_a))
                .unwrap(),
            None
        );
    }
    assert!(matches!(
        svc1.execute(VolumeRequestEnvelope {
            session_id: sess_b2,
            seq: 1,
            request: VolumeRequest::AcquireLease {
                inode: f1,
                mode: LeaseMode::Exclusive,
            },
        })
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));
}

#[test]
fn snapshot_hydration_rejects_an_unsupported_tree_payload() {
    let cluster = StatefulVolumeCluster::start("hydrate-version", 1, WalDurability::InMemory);
    let node = cluster.wait_for_leader(ELECTION_TIMEOUT, None).unwrap();
    let log = Arc::new(RaftVolumeLog::from_node(node));
    let open = || {
        VolumeService::open(
            cluster.blob_store.clone(),
            log.clone(),
            Arc::new(SystemClock),
            None,
            VolumeServiceConfig::default(),
        )
    };
    let svc = open().unwrap();
    svc.create_volume(1, VolumeConfig::default()).unwrap();
    let root = svc.flush_volume(1).unwrap();
    let mut tree = cluster.blob_store.get_index(&root).unwrap();
    tree.payload[..2].copy_from_slice(&1u16.to_le_bytes());
    let (old_root, _) = cluster.blob_store.put_index(&tree).unwrap();

    // The Raft state machine has no blob store. Its current-format snapshot can
    // refer to a tree whose version is discovered only at service hydration.
    let mut record = 6u16.to_le_bytes().to_vec();
    record.push(9); // RootFlushed
    record.extend(1u64.to_le_bytes());
    record.extend(old_root.to_bytes());
    record.extend(log.last_index().to_le_bytes());
    let idx = log.append(&record).unwrap();
    assert!(log.state_snapshot().unwrap().unwrap().0 >= idx);
    assert!(matches!(
        open(),
        Err(VolumeError::Wire(WireError::UnsupportedVersion(1)))
    ));
    assert!(matches!(
        svc.sync_from_log(),
        Err(VolumeError::Wire(WireError::UnsupportedVersion(1)))
    ));
}

#[test]
fn poll_recalls_idempotent_across_raft_v5_snapshot_restore() {
    let cluster = StatefulVolumeCluster::start("poll-recalls-v5-snap", 1, WalDurability::InMemory);
    let node = cluster.wait_for_leader(ELECTION_TIMEOUT, None).unwrap();
    let raft_log = Arc::new(RaftVolumeLog::from_node(Arc::clone(&node)));
    let clock = Arc::new(ManualClock::new(10_000));
    let cfg = VolumeServiceConfig::default();
    let svc = VolumeService::open(
        cluster.blob_store.clone(),
        raft_log.clone(),
        clock.clone(),
        None,
        cfg.clone(),
    )
    .unwrap();

    let vol_id: VolumeId = 55;
    svc.create_volume(vol_id, VolumeConfig::default()).unwrap();
    let (sess1, _, _) = svc
        .open_session(vol_id, 0, job(101), PlacementEpoch(1), vec![])
        .unwrap();
    let (sess2, _, _) = svc
        .open_session(vol_id, 0, job(102), PlacementEpoch(1), vec![])
        .unwrap();

    let file_ino = match svc
        .execute(VolumeRequestEnvelope {
            session_id: sess1,
            seq: 1,
            request: VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "f.bin".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: false,
            },
        })
        .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected create: {other:?}"),
    };
    let dir_ino = match svc
        .execute(VolumeRequestEnvelope {
            session_id: sess1,
            seq: 2,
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

    let file_ep = match svc
        .execute(VolumeRequestEnvelope {
            session_id: sess1,
            seq: 3,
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
    let dir_ep = match svc
        .execute(VolumeRequestEnvelope {
            session_id: sess1,
            seq: 4,
            request: VolumeRequest::AcquireDirLease {
                dir_inode: dir_ino,
                reserved_ino_count: 8,
            },
        })
        .unwrap()
    {
        VolumeResponse::DirLeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected dir lease grant: {other:?}"),
    };

    // Trigger both a file recall and a dir recall from job 102.
    assert!(matches!(
        svc.execute(VolumeRequestEnvelope {
            session_id: sess2,
            seq: 1,
            request: VolumeRequest::AcquireLease {
                inode: file_ino,
                mode: LeaseMode::SharedWrite,
            },
        })
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));
    assert!(matches!(
        svc.execute(VolumeRequestEnvelope {
            session_id: sess2,
            seq: 2,
            request: VolumeRequest::Readdir { dir: dir_ino },
        }),
        Err(VolumeError::DirLeasePendingRecall { dir_inode, .. }) if dir_inode == dir_ino
    ));

    let expected_file = RecallNotice::FileRecall {
        volume_id: vol_id,
        inode: file_ino,
        epoch: file_ep,
        reason: RecallReason::WriteConflict,
    };
    let expected_dir = RecallNotice::DirRecall {
        volume_id: vol_id,
        dir_inode: dir_ino,
        epoch: dir_ep,
        reason: RecallReason::DirLookup,
    };
    let expected_both = vec![expected_file.clone(), expected_dir];

    let poll_rpc = |s: &VolumeService| -> Vec<RecallNotice> {
        match s
            .execute(VolumeRequestEnvelope {
                session_id: sess1,
                seq: 0,
                request: VolumeRequest::PollRecalls {
                    volume_id: vol_id,
                    job_id: job(101),
                },
            })
            .unwrap()
        {
            VolumeResponse::Recalls { notices } => notices,
            other => panic!("unexpected PollRecalls response: {other:?}"),
        }
    };

    // Idempotent before snapshot.
    assert_eq!(poll_rpc(&svc), expected_both);
    assert_eq!(poll_rpc(&svc), expected_both);

    // Compact into a v5 RVVR snapshot and verify byte-exact round-trip.
    let snap_bytes = node
        .query_state(|sm| sm.encode_snapshot().unwrap())
        .unwrap();
    assert_eq!(
        u16::from_le_bytes([snap_bytes[4], snap_bytes[5]]),
        VOLUME_RAFT_SNAPSHOT_VERSION
    );
    let mut restored_sm = VolumeRaftStateMachine::new();
    restored_sm.restore_from_bytes(&snap_bytes).unwrap();
    assert_eq!(restored_sm.encode_to_bytes().unwrap(), snap_bytes);

    let compact_idx = raft_log.last_index();
    node.compact_up_to(compact_idx).unwrap();
    wait_snapshot_index(&node, compact_idx, CATCHUP_TIMEOUT);

    // Reopen a fresh VolumeService from the snapshot-backed RaftVolumeLog:
    // PollRecalls must still return both pending recalls idempotently.
    let svc_reopened = VolumeService::open(
        cluster.blob_store.clone(),
        raft_log.clone(),
        clock.clone(),
        None,
        cfg.clone(),
    )
    .unwrap();
    assert_eq!(poll_rpc(&svc_reopened), expected_both);
    assert_eq!(poll_rpc(&svc_reopened), expected_both);

    // Release dir lease -> only file recall remains (still idempotent).
    svc_reopened
        .execute(VolumeRequestEnvelope {
            session_id: sess1,
            seq: 5,
            request: VolumeRequest::ReleaseDirLease {
                dir_inode: dir_ino,
                epoch: dir_ep,
            },
        })
        .unwrap();
    assert_eq!(poll_rpc(&svc_reopened), vec![expected_file.clone()]);
    assert_eq!(poll_rpc(&svc_reopened), vec![expected_file]);

    // Advance clock past silence deadline -> PollRecalls revokes the expired file recall and
    // returns empty.
    clock.advance_ms(cfg.recall_silence_ms + 1);
    assert!(poll_rpc(&svc_reopened).is_empty());
}
