//! Integration tests for Issue #891 item 2: off-loop / non-blocking snapshot encoding
//! and `raft.snap` persistence via [`StateMachine::begin_async_snapshot`].

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, DEFAULT_ELECTION_TIMEOUT_MIN_MS, NodeId, RaftConfig, RaftError,
    RaftNode, ReplicatedLog, StateMachine, WalDurability,
};
use rvisor_protocol::LeaderTerm;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-raft-async-snap-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_no_tmp_files(dir: &Path) {
    let leftover: Vec<String> = fs::read_dir(dir)
        .expect("read state dir")
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.ends_with(".tmp").then_some(name)
        })
        .collect();
    assert!(
        leftover.is_empty(),
        "unexpected leftover temp files in {}: {leftover:?}",
        dir.display()
    );
}

/// Gate allowing tests to pause a background async snapshot encoder mid-flight and
/// observe when it has started.
#[derive(Default)]
struct SnapshotGate {
    state: Mutex<GateState>,
    cv: Condvar,
}

#[derive(Default)]
struct GateState {
    started: usize,
    release_up_to: usize,
}

impl SnapshotGate {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Called by the background encoder: notifies waiters that encode #`n` started,
    /// then blocks until `release_next()` / `release_all()` allows it to proceed.
    fn enter_and_wait(&self) {
        let mut g = self.state.lock().unwrap();
        g.started += 1;
        let my_ticket = g.started;
        self.cv.notify_all();
        while g.release_up_to < my_ticket {
            g = self.cv.wait(g).unwrap();
        }
    }

    fn wait_until_started(&self, expected: usize, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut g = self.state.lock().unwrap();
        while g.started < expected {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for async snapshot #{expected} to start (started={})",
                g.started
            );
            let (guard, _) = self.cv.wait_timeout(g, rem).unwrap();
            g = guard;
        }
    }

    fn release_next(&self) {
        let mut g = self.state.lock().unwrap();
        g.release_up_to += 1;
        self.cv.notify_all();
    }

    fn release_all(&self) {
        let mut g = self.state.lock().unwrap();
        g.release_up_to = usize::MAX;
        self.cv.notify_all();
    }
}

/// Deterministic KV-like counter state machine supporting configurable off-loop snapshot
/// encoding (fixed sleep and/or controllable test gate).
struct AsyncTestSm {
    applied_count: u64,
    checksum: u64,
    restored_from_snapshot: bool,
    async_delay: Duration,
    gate: Option<Arc<SnapshotGate>>,
    async_invocations: Arc<AtomicUsize>,
    sync_invocations: Arc<AtomicUsize>,
    payload_padding_bytes: usize,
}

impl AsyncTestSm {
    fn new(
        async_delay: Duration,
        gate: Option<Arc<SnapshotGate>>,
        async_invocations: Arc<AtomicUsize>,
        sync_invocations: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            applied_count: 0,
            checksum: 0,
            restored_from_snapshot: false,
            async_delay,
            gate,
            async_invocations,
            sync_invocations,
            payload_padding_bytes: 64 * 1024,
        }
    }

    fn encode_state(applied_count: u64, checksum: u64, padding: usize) -> Vec<u8> {
        let mut buf = vec![0xA5u8; 16 + padding];
        buf[0..8].copy_from_slice(&applied_count.to_le_bytes());
        buf[8..16].copy_from_slice(&checksum.to_le_bytes());
        buf
    }
}

impl StateMachine for AsyncTestSm {
    fn apply(&mut self, _index: u64, _term: LeaderTerm, payload: &[u8]) -> Vec<u8> {
        self.applied_count += 1;
        for &b in payload {
            self.checksum = self
                .checksum
                .wrapping_mul(131)
                .wrapping_add(u64::from(b) + 1);
        }
        self.applied_count.to_le_bytes().to_vec()
    }

    fn encode_snapshot(&self) -> Result<Vec<u8>, String> {
        self.sync_invocations.fetch_add(1, Ordering::AcqRel);
        Ok(Self::encode_state(
            self.applied_count,
            self.checksum,
            self.payload_padding_bytes,
        ))
    }

    fn begin_async_snapshot(&self) -> Option<Box<dyn FnOnce() -> Vec<u8> + Send + 'static>> {
        let count = self.applied_count;
        let checksum = self.checksum;
        let delay = self.async_delay;
        let gate = self.gate.clone();
        let invocations = Arc::clone(&self.async_invocations);
        let padding = self.payload_padding_bytes;
        Some(Box::new(move || {
            invocations.fetch_add(1, Ordering::AcqRel);
            if let Some(g) = gate {
                g.enter_and_wait();
            }
            if !delay.is_zero() {
                thread::sleep(delay);
            }
            Self::encode_state(count, checksum, padding)
        }))
    }

    fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<(), String> {
        if bytes.len() < 16 {
            return Err(format!("snapshot too short: {} bytes", bytes.len()));
        }
        self.applied_count = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
        self.checksum = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        self.restored_from_snapshot = true;
        Ok(())
    }
}

/// Sync-only state machine that relies on the default `begin_async_snapshot() -> None`.
struct SyncOnlySm {
    applied_count: u64,
    sync_invocations: Arc<AtomicUsize>,
    restored: bool,
}

impl StateMachine for SyncOnlySm {
    fn apply(&mut self, _index: u64, _term: LeaderTerm, _payload: &[u8]) -> Vec<u8> {
        self.applied_count += 1;
        self.applied_count.to_le_bytes().to_vec()
    }

    fn encode_snapshot(&self) -> Result<Vec<u8>, String> {
        self.sync_invocations.fetch_add(1, Ordering::AcqRel);
        Ok(self.applied_count.to_le_bytes().to_vec())
    }

    fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<(), String> {
        if bytes.len() != 8 {
            return Err(format!("invalid sync snapshot len {}", bytes.len()));
        }
        self.applied_count = u64::from_le_bytes(bytes.try_into().unwrap());
        self.restored = true;
        Ok(())
    }
}

fn wait_for_leader<S: StateMachine>(nodes: &[Arc<RaftNode<S>>], timeout: Duration) -> usize {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        for (i, n) in nodes.iter().enumerate() {
            if n.is_leader() && n.read_index().is_ok() {
                return i;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("no leader elected within {timeout:?}");
}

#[test]
fn heartbeat_liveness_under_slow_async_compaction() {
    // 500 ms sleep is > 4x DEFAULT_ELECTION_TIMEOUT_MIN_MS (120 ms) and > 3x 150 ms.
    let slow_sleep = Duration::from_millis(500);
    assert!(slow_sleep.as_millis() as u64 > DEFAULT_ELECTION_TIMEOUT_MIN_MS * 3);

    let root = TempDir::new("heartbeat-liveness");
    let b1 = BoundRaftNode::<AsyncTestSm>::bind_ephemeral().expect("bind 1");
    let b2 = BoundRaftNode::<AsyncTestSm>::bind_ephemeral().expect("bind 2");
    let b3 = BoundRaftNode::<AsyncTestSm>::bind_ephemeral().expect("bind 3");

    let cfg = ClusterConfig::voters_only(vec![(1, b1.addr), (2, b2.addr), (3, b3.addr)]);

    let async_counts = [
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    ];
    let sync_counts = [
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    ];
    let gates = [
        SnapshotGate::new(),
        SnapshotGate::new(),
        SnapshotGate::new(),
    ];

    let spawn_voter = |idx: usize, id: NodeId, bound: BoundRaftNode<AsyncTestSm>| {
        let mut rcfg = RaftConfig::new(
            id,
            cfg.clone(),
            WalDurability::Fdatasync,
            Some(root.0.join(format!("node-{id}"))),
        );
        rcfg.default_timeout = Duration::from_secs(10);
        let sm = AsyncTestSm::new(
            slow_sleep,
            Some(Arc::clone(&gates[idx])),
            Arc::clone(&async_counts[idx]),
            Arc::clone(&sync_counts[idx]),
        );
        Arc::new(RaftNode::spawn(rcfg, sm, Some(bound)).expect("spawn voter"))
    };

    let nodes = vec![
        spawn_voter(0, 1, b1),
        spawn_voter(1, 2, b2),
        spawn_voter(2, 3, b3),
    ];

    let leader_idx = wait_for_leader(&nodes, Duration::from_secs(5));
    let leader = Arc::clone(&nodes[leader_idx]);
    let leader_id = leader.node_id();
    let initial_term = leader.leader_term();

    // Commit 15 entries before compaction.
    for i in 1..=15u32 {
        let receipt = leader
            .propose(i.to_le_bytes().to_vec())
            .expect("pre-compact propose");
        assert_eq!(receipt.term, initial_term);
    }
    let pre_compact_index = leader.last_index();

    // Launch slow async compaction on the leader in a background thread.
    let compact_leader = Arc::clone(&leader);
    let compact_handle = thread::spawn(move || compact_leader.compact_up_to(pre_compact_index));

    // Wait until the background snapshot thread has actually entered the encoder, then release
    // the gate so it runs its 500 ms sleep off-loop.
    gates[leader_idx].wait_until_started(1, Duration::from_secs(5));
    gates[leader_idx].release_next();

    // Continuously propose writes throughout the entire 500 ms slow compaction window.
    // Every single proposal must succeed with ZERO redirects and ZERO term changes!
    let mut during_writes = 0u32;
    let write_start = Instant::now();
    while write_start.elapsed() < Duration::from_millis(550) {
        during_writes += 1;
        let val = 1000 + during_writes;
        let receipt = leader
            .propose(val.to_le_bytes().to_vec())
            .expect("propose during slow async compaction must not fail or redirect");
        assert_eq!(
            receipt.term, initial_term,
            "ZERO term changes / leader elections allowed during slow async compaction"
        );
        assert!(leader.is_leader());
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        during_writes >= 10,
        "expected continuous writes during compaction, got {during_writes}"
    );

    // Compaction must succeed cleanly.
    compact_handle
        .join()
        .expect("compact thread panicked")
        .expect("async compaction must succeed");

    // Verify ZERO leadership changes, ZERO sync fallbacks, log truncated, no temp files.
    assert!(leader.is_leader());
    assert_eq!(leader.leader_term(), initial_term);
    assert_eq!(async_counts[leader_idx].load(Ordering::Acquire), 1);
    assert_eq!(sync_counts[leader_idx].load(Ordering::Acquire), 0);
    let snap_idx = leader.snapshot_index();
    assert!(
        snap_idx >= pre_compact_index,
        "snapshot_index {snap_idx} must be >= {pre_compact_index}"
    );

    let replayed = leader.replay_from(1).expect("replay_from");
    assert!(
        replayed.iter().all(|e| e.index > snap_idx),
        "log entries <= snapshot_index ({snap_idx}) must be truncated"
    );

    let leader_dir = root.0.join(format!("node-{leader_id}"));
    assert!(leader_dir.join("raft.snap").is_file());
    assert_no_tmp_files(&leader_dir);

    let expected_total = 15 + u64::from(during_writes);
    let (leader_count, leader_checksum) = leader
        .query_state(|sm| (sm.applied_count, sm.checksum))
        .expect("query leader state");
    assert_eq!(leader_count, expected_total);

    // Add a blank lagging learner (node 4) and verify it catches up cleanly via
    // InstallSnapshot + post-compaction tail, and survives restart from `raft.snap`.
    let learner_dir = root.0.join("node-4");
    let b4 = BoundRaftNode::<AsyncTestSm>::bind_ephemeral().expect("bind learner 4");
    let addr4 = b4.addr;
    let mut cfg4 = RaftConfig::new(
        4,
        cfg.clone(),
        WalDurability::Fdatasync,
        Some(learner_dir.clone()),
    );
    cfg4.default_timeout = Duration::from_secs(10);
    let learner4 = RaftNode::spawn(
        cfg4,
        AsyncTestSm::new(
            Duration::ZERO,
            None,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        ),
        Some(b4),
    )
    .expect("spawn learner 4");

    leader.add_learner(4, addr4).expect("add learner 4");
    let target_index = leader.last_index();
    leader
        .wait_learner_caught_up(4, target_index, Duration::from_secs(10))
        .expect("learner 4 must catch up via InstallSnapshot + tail");

    let apply_deadline = Instant::now() + Duration::from_secs(5);
    while learner4.applied_index() < target_index && Instant::now() < apply_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let (l4_count, l4_checksum, l4_restored) = learner4
        .query_state(|sm| (sm.applied_count, sm.checksum, sm.restored_from_snapshot))
        .expect("query learner 4");
    assert_eq!(l4_count, leader_count);
    assert_eq!(l4_checksum, leader_checksum);
    assert!(l4_restored);

    // Restart learner 4 from persisted `raft.snap` + `raft.wal`.
    learner4.shutdown();
    assert_no_tmp_files(&learner_dir);

    let b4_restart = BoundRaftNode::<AsyncTestSm>::bind_ephemeral().expect("bind restart 4");
    let mut cfg4_restart = RaftConfig::new(4, cfg, WalDurability::Fdatasync, Some(learner_dir));
    cfg4_restart.default_timeout = Duration::from_secs(10);
    let learner4_restarted = RaftNode::spawn(
        cfg4_restart,
        AsyncTestSm::new(
            Duration::ZERO,
            None,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        ),
        Some(b4_restart),
    )
    .expect("restart learner 4");
    assert!(learner4_restarted.snapshot_index() >= pre_compact_index);
    let (r_restored, r_count) = learner4_restarted
        .query_state(|sm| (sm.restored_from_snapshot, sm.applied_count))
        .expect("query restarted learner 4");
    assert!(r_restored);
    assert!(r_count >= 15);

    learner4_restarted.shutdown();
    for n in &nodes {
        n.shutdown();
    }
}

#[test]
fn overlapping_async_compaction_guard_and_graceful_shutdown() {
    let root = TempDir::new("overlap-guard");
    let node_dir = root.0.join("node-1");
    let b1 = BoundRaftNode::<AsyncTestSm>::bind_ephemeral().expect("bind 1");
    let cfg = ClusterConfig::voters_only(vec![(1, b1.addr)]);

    let gate = SnapshotGate::new();
    let async_invocations = Arc::new(AtomicUsize::new(0));
    let sync_invocations = Arc::new(AtomicUsize::new(0));

    let mut rcfg = RaftConfig::new(1, cfg, WalDurability::Fdatasync, Some(node_dir.clone()));
    rcfg.default_timeout = Duration::from_secs(10);
    let node = Arc::new(
        RaftNode::spawn(
            rcfg,
            AsyncTestSm::new(
                Duration::ZERO,
                Some(Arc::clone(&gate)),
                Arc::clone(&async_invocations),
                Arc::clone(&sync_invocations),
            ),
            Some(b1),
        )
        .expect("spawn single node"),
    );

    let nodes = [Arc::clone(&node)];
    let _ = wait_for_leader(&nodes, Duration::from_secs(5));

    for i in 1..=5u32 {
        node.propose(i.to_le_bytes().to_vec()).expect("propose 1");
    }
    let idx1 = node.last_index();

    // Start first async compaction; pause it inside the background thread.
    let n1 = Arc::clone(&node);
    let h1 = thread::spawn(move || n1.compact_up_to(idx1));
    gate.wait_until_started(1, Duration::from_secs(5));

    // Second overlapping compact_up_to while first is in flight must return a clear error
    // immediately without spawning duplicate background work.
    let overlap_err = node
        .compact_up_to(idx1)
        .expect_err("overlapping compaction must be rejected");
    assert!(
        matches!(overlap_err, RaftError::Snapshot(ref msg) if msg.contains("already in progress")),
        "unexpected error: {overlap_err:?}"
    );
    assert_eq!(
        async_invocations.load(Ordering::Acquire),
        1,
        "overlapping compaction must not spawn duplicate background work"
    );

    // Release first compaction and verify completion.
    gate.release_next();
    h1.join()
        .expect("h1 join")
        .expect("first compaction must succeed");
    assert!(node.snapshot_index() >= idx1);

    // Subsequent compaction after completion must succeed cleanly.
    for i in 6..=10u32 {
        node.propose(i.to_le_bytes().to_vec()).expect("propose 2");
    }
    let idx2 = node.last_index();
    let n2 = Arc::clone(&node);
    let h2 = thread::spawn(move || n2.compact_up_to(idx2));
    gate.wait_until_started(2, Duration::from_secs(5));
    gate.release_next();
    h2.join()
        .expect("h2 join")
        .expect("subsequent compaction must succeed");
    assert!(node.snapshot_index() >= idx2);
    assert_eq!(async_invocations.load(Ordering::Acquire), 2);
    assert_eq!(sync_invocations.load(Ordering::Acquire), 0);

    // Start a third compaction and shut down the node while it is in flight; verify
    // graceful shutdown joins the background thread and leaves zero temp files behind.
    for i in 11..=15u32 {
        node.propose(i.to_le_bytes().to_vec()).expect("propose 3");
    }
    let idx3 = node.last_index();
    let n3 = Arc::clone(&node);
    let h3 = thread::spawn(move || n3.compact_up_to(idx3));
    gate.wait_until_started(3, Duration::from_secs(5));

    let gate_release = Arc::clone(&gate);
    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        gate_release.release_all();
    });

    node.shutdown();
    releaser.join().expect("releaser join");
    let res3 = h3.join().expect("h3 join");
    assert!(
        matches!(res3, Err(RaftError::NodeStopped)),
        "in-flight compaction during shutdown must return NodeStopped, got {res3:?}"
    );
    assert_no_tmp_files(&node_dir);
}

#[test]
fn stale_async_snapshot_discarded_without_overwriting_newer_raft_snap() {
    let root = TempDir::new("stale-discard");
    let b1 = BoundRaftNode::<AsyncTestSm>::bind_ephemeral().expect("bind 1");
    let b2 = BoundRaftNode::<AsyncTestSm>::bind_ephemeral().expect("bind 2");
    let b3 = BoundRaftNode::<AsyncTestSm>::bind_ephemeral().expect("bind 3");

    let cfg = ClusterConfig::voters_only(vec![(1, b1.addr), (2, b2.addr), (3, b3.addr)]);

    let gates = [
        SnapshotGate::new(),
        SnapshotGate::new(),
        SnapshotGate::new(),
    ];
    let async_counts = [
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    ];
    let sync_counts = [
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    ];

    let spawn_voter = |idx: usize, id: NodeId, bound: BoundRaftNode<AsyncTestSm>| {
        let mut rcfg = RaftConfig::new(
            id,
            cfg.clone(),
            WalDurability::Fdatasync,
            Some(root.0.join(format!("node-{id}"))),
        );
        rcfg.default_timeout = Duration::from_secs(10);
        let sm = AsyncTestSm::new(
            Duration::ZERO,
            Some(Arc::clone(&gates[idx])),
            Arc::clone(&async_counts[idx]),
            Arc::clone(&sync_counts[idx]),
        );
        Arc::new(RaftNode::spawn(rcfg, sm, Some(bound)).expect("spawn voter"))
    };

    let nodes = vec![
        spawn_voter(0, 1, b1),
        spawn_voter(1, 2, b2),
        spawn_voter(2, 3, b3),
    ];

    let leader_idx = wait_for_leader(&nodes, Duration::from_secs(5));
    let follower_idx = (leader_idx + 1) % 3;
    let follower_id = nodes[follower_idx].node_id();
    let follower_dir = root.0.join(format!("node-{follower_id}"));

    // Let leader's compactions proceed without blocking.
    gates[leader_idx].release_all();

    // Commit 10 entries and wait for follower to apply all of them.
    for i in 1..=10u32 {
        nodes[leader_idx]
            .propose(i.to_le_bytes().to_vec())
            .expect("propose initial 10");
    }
    let idx_10 = nodes[leader_idx].last_index();
    let deadline = Instant::now() + Duration::from_secs(5);
    while nodes[follower_idx].applied_index() < idx_10 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(nodes[follower_idx].applied_index() >= idx_10);

    // Start an async compaction on the follower at `idx_10`, and pause it mid-encode!
    let f_node = Arc::clone(&nodes[follower_idx]);
    let stale_compact_handle = thread::spawn(move || f_node.compact_up_to(idx_10));
    gates[follower_idx].wait_until_started(1, Duration::from_secs(5));

    // Partition the follower, commit 25 more entries on the remaining 2-node majority,
    // and compact the leader at the higher index (`idx_35`).
    nodes[follower_idx].set_partitioned(true);
    for i in 11..=35u32 {
        nodes[leader_idx]
            .propose(i.to_le_bytes().to_vec())
            .expect("propose 25 more while follower partitioned");
    }
    let idx_35 = nodes[leader_idx].last_index();
    assert!(idx_35 > idx_10);
    nodes[leader_idx]
        .compact_up_to(idx_35)
        .expect("leader compact at idx_35");
    let leader_snap_idx = nodes[leader_idx].snapshot_index();
    assert!(leader_snap_idx >= idx_35);

    // Heal the follower: leader streams `InstallSnapshot(leader_snap_idx)` to it!
    nodes[follower_idx].set_partitioned(false);
    let install_deadline = Instant::now() + Duration::from_secs(5);
    while nodes[follower_idx].snapshot_index() < leader_snap_idx
        && Instant::now() < install_deadline
    {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        nodes[follower_idx].snapshot_index() >= leader_snap_idx,
        "follower must install leader's newer snapshot ({leader_snap_idx}), got {}",
        nodes[follower_idx].snapshot_index()
    );
    let (expected_count, expected_checksum) = nodes[leader_idx]
        .query_state(|sm| (sm.applied_count, sm.checksum))
        .expect("query leader");

    // Now release the stale async compaction (capturing `idx_10`) on the follower!
    gates[follower_idx].release_next();
    stale_compact_handle
        .join()
        .expect("stale compact thread join")
        .expect("stale async compaction discards cleanly with Ok(())");

    // Follower's snapshot_index MUST NOT regress and no temp files may remain.
    assert!(
        nodes[follower_idx].snapshot_index() >= leader_snap_idx,
        "stale async snapshot regressed follower snapshot_index"
    );
    assert_no_tmp_files(&follower_dir);

    // Shut down and restart the follower from disk to prove `raft.snap` on disk was NOT
    // overwritten by the stale `idx_10` snapshot!
    nodes[follower_idx].shutdown();
    let b_restart = BoundRaftNode::<AsyncTestSm>::bind_ephemeral().expect("bind restart");
    let mut rcfg_restart = RaftConfig::new(
        follower_id,
        cfg,
        WalDurability::Fdatasync,
        Some(follower_dir.clone()),
    );
    rcfg_restart.default_timeout = Duration::from_secs(10);
    let restarted = RaftNode::spawn(
        rcfg_restart,
        AsyncTestSm::new(
            Duration::ZERO,
            None,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        ),
        Some(b_restart),
    )
    .expect("restart follower from disk");

    assert!(
        restarted.snapshot_index() >= leader_snap_idx,
        "restarted follower snapshot_index {} regressed below {leader_snap_idx} (stale raft.snap overwrite!)",
        restarted.snapshot_index()
    );
    let (r_count, r_checksum, r_restored) = restarted
        .query_state(|sm| (sm.applied_count, sm.checksum, sm.restored_from_snapshot))
        .expect("query restarted follower");
    assert!(r_restored);
    assert_eq!(r_count, expected_count);
    assert_eq!(r_checksum, expected_checksum);

    restarted.shutdown();
    for n in &nodes {
        n.shutdown();
    }
}

#[test]
fn sync_fallback_unchanged_when_begin_async_snapshot_returns_none() {
    let root = TempDir::new("sync-fallback");
    let node_dir = root.0.join("node-1");
    let b1 = BoundRaftNode::<SyncOnlySm>::bind_ephemeral().expect("bind 1");
    let cfg = ClusterConfig::voters_only(vec![(1, b1.addr)]);

    let sync_invocations = Arc::new(AtomicUsize::new(0));
    let rcfg = RaftConfig::new(
        1,
        cfg.clone(),
        WalDurability::Fdatasync,
        Some(node_dir.clone()),
    );
    let node = Arc::new(
        RaftNode::spawn(
            rcfg,
            SyncOnlySm {
                applied_count: 0,
                sync_invocations: Arc::clone(&sync_invocations),
                restored: false,
            },
            Some(b1),
        )
        .expect("spawn sync node"),
    );

    let nodes = [Arc::clone(&node)];
    let _ = wait_for_leader(&nodes, Duration::from_secs(5));

    for i in 1..=8u32 {
        node.propose(i.to_le_bytes().to_vec()).expect("propose");
    }
    let idx = node.last_index();
    node.compact_up_to(idx).expect("sync compact");
    assert_eq!(sync_invocations.load(Ordering::Acquire), 1);
    assert!(node.snapshot_index() >= idx);
    assert!(node_dir.join("raft.snap").is_file());
    assert_no_tmp_files(&node_dir);

    node.shutdown();

    let b1_restart = BoundRaftNode::<SyncOnlySm>::bind_ephemeral().expect("bind restart");
    let rcfg_restart = RaftConfig::new(1, cfg, WalDurability::Fdatasync, Some(node_dir));
    let restarted = RaftNode::spawn(
        rcfg_restart,
        SyncOnlySm {
            applied_count: 0,
            sync_invocations: Arc::new(AtomicUsize::new(0)),
            restored: false,
        },
        Some(b1_restart),
    )
    .expect("restart sync node");
    assert!(restarted.snapshot_index() >= idx);
    let (count, restored) = restarted
        .query_state(|sm| (sm.applied_count, sm.restored))
        .expect("query restarted sync node");
    assert!(restored);
    assert_eq!(count, 8);
    restarted.shutdown();
}
