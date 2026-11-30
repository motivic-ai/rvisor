//! End-to-end integration test for Issue #891:
//! - Compacts a > 32 MiB (`34 MiB > MAX_SNAPSHOT_BYTES`) state-machine snapshot.
//! - Persists `raft.snap` to disk with `WalDurability::Fdatasync` and verifies recovery.
//! - Streams the 34 MiB snapshot chunk-by-chunk over real TCP (`TcpTransport`) to a blank
//!   lagging learner in a 3-node cluster while heartbeats continue without triggering
//!   election timeouts or leadership loss.

#![forbid(unsafe_code)]

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, DEFAULT_SNAPSHOT_CHUNK_BYTES, MAX_SNAPSHOT_BYTES, NodeId,
    RaftConfig, RaftNode, ReplicatedLog, StateMachine, WalDurability,
};
use rvisor_protocol::LeaderTerm;

const LARGE_SNAP_BYTES: usize = 34 * 1024 * 1024; // 34 MiB > 31.75 MiB MAX_SNAPSHOT_BYTES

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-raft-chunked-snap-{label}-{}-{n}",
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

/// Deterministic state machine whose `encode_snapshot()` produces a `LARGE_SNAP_BYTES`
/// (34 MiB) payload encoding its applied command count and a deterministic byte pattern.
struct LargeBlobSm {
    applied_count: u64,
    last_payload_byte: u8,
    restored_from_snapshot: bool,
    last_restored_len: usize,
}

impl LargeBlobSm {
    fn new() -> Self {
        Self {
            applied_count: 0,
            last_payload_byte: 0,
            restored_from_snapshot: false,
            last_restored_len: 0,
        }
    }
}

impl StateMachine for LargeBlobSm {
    fn apply(&mut self, _index: u64, _term: LeaderTerm, payload: &[u8]) -> Vec<u8> {
        self.applied_count += 1;
        self.last_payload_byte = payload.first().copied().unwrap_or(0);
        self.applied_count.to_le_bytes().to_vec()
    }

    fn encode_snapshot(&self) -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; LARGE_SNAP_BYTES];
        buf[0..8].copy_from_slice(&self.applied_count.to_le_bytes());
        buf[8] = self.last_payload_byte;
        // Write deterministic sentinel markers every 1 MiB + at the very end so any
        // chunk truncation, reordering, or offset bug is caught immediately.
        let mut off = 1024 * 1024;
        let mut page: u64 = 1;
        while off + 8 <= LARGE_SNAP_BYTES {
            let tag = page ^ self.applied_count.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            buf[off..off + 8].copy_from_slice(&tag.to_le_bytes());
            off += 1024 * 1024;
            page += 1;
        }
        buf[LARGE_SNAP_BYTES - 8..LARGE_SNAP_BYTES]
            .copy_from_slice(&self.applied_count.to_le_bytes());
        Ok(buf)
    }

    fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<(), String> {
        if bytes.len() != LARGE_SNAP_BYTES {
            return Err(format!(
                "unexpected snapshot len: got {}, expected {LARGE_SNAP_BYTES}",
                bytes.len()
            ));
        }
        let count = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
        let last_byte = bytes[8];
        let mut off = 1024 * 1024;
        let mut page: u64 = 1;
        while off + 8 <= LARGE_SNAP_BYTES {
            let expected_tag = page ^ count.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let actual_tag = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
            if actual_tag != expected_tag {
                return Err(format!(
                    "corrupt snapshot marker at offset {off}: expected {expected_tag:#x}, got {actual_tag:#x}"
                ));
            }
            off += 1024 * 1024;
            page += 1;
        }
        let tail_count = u64::from_le_bytes(
            bytes[LARGE_SNAP_BYTES - 8..LARGE_SNAP_BYTES]
                .try_into()
                .unwrap(),
        );
        if tail_count != count {
            return Err(format!(
                "tail count mismatch: header={count}, tail={tail_count}"
            ));
        }
        self.applied_count = count;
        self.last_payload_byte = last_byte;
        self.restored_from_snapshot = true;
        self.last_restored_len = bytes.len();
        Ok(())
    }
}

fn wait_for_leader(nodes: &[RaftNode<LargeBlobSm>], timeout: Duration) -> usize {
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
fn large_34mib_snapshot_compaction_and_chunked_install_over_tcp() {
    const {
        assert!(LARGE_SNAP_BYTES > MAX_SNAPSHOT_BYTES);
    }
    assert_eq!(DEFAULT_SNAPSHOT_CHUNK_BYTES, 4 * 1024 * 1024);

    let root = TempDir::new("e2e-34mib");
    let b1 = BoundRaftNode::<LargeBlobSm>::bind_ephemeral().expect("bind 1");
    let b2 = BoundRaftNode::<LargeBlobSm>::bind_ephemeral().expect("bind 2");
    let b3 = BoundRaftNode::<LargeBlobSm>::bind_ephemeral().expect("bind 3");

    let cfg = ClusterConfig::voters_only(vec![(1, b1.addr), (2, b2.addr), (3, b3.addr)]);

    let spawn_voter = |id: NodeId, bound: BoundRaftNode<LargeBlobSm>| {
        let mut rcfg = RaftConfig::new(
            id,
            cfg.clone(),
            WalDurability::Fdatasync,
            Some(root.0.join(format!("node-{id}"))),
        );
        rcfg.default_timeout = Duration::from_secs(15);
        RaftNode::spawn(rcfg, LargeBlobSm::new(), Some(bound)).expect("spawn voter")
    };

    let nodes = vec![spawn_voter(1, b1), spawn_voter(2, b2), spawn_voter(3, b3)];
    let leader_idx = wait_for_leader(&nodes, Duration::from_secs(5));
    let leader_id = nodes[leader_idx].node_id();
    let initial_term = nodes[leader_idx].leader_term();

    // Commit 10 entries before compaction.
    for i in 1..=10u8 {
        nodes[leader_idx]
            .propose(vec![i])
            .expect("propose pre-compaction");
    }
    let pre_compact_index = nodes[leader_idx].last_index();

    // Compact the 34 MiB snapshot on the leader (previously failed with exceeds MAX_SNAPSHOT_BYTES!).
    nodes[leader_idx]
        .compact_up_to(pre_compact_index)
        .expect("compact 34 MiB snapshot must succeed");
    assert!(
        nodes[leader_idx].snapshot_index() >= pre_compact_index,
        "leader snapshot_index must advance"
    );

    // Verify `raft.snap` exists on disk and is > 34 MiB.
    let leader_snap_file = root.0.join(format!("node-{leader_id}")).join("raft.snap");
    let snap_file_len = fs::metadata(&leader_snap_file)
        .expect("leader raft.snap exists")
        .len();
    assert!(
        snap_file_len as usize > LARGE_SNAP_BYTES,
        "raft.snap size {snap_file_len} must exceed {LARGE_SNAP_BYTES}"
    );

    // Append 5 post-compaction tail entries so the lagging learner must receive
    // BOTH the 34 MiB chunked snapshot AND live AppendEntries tail!
    for i in 11..=15u8 {
        nodes[leader_idx]
            .propose(vec![i])
            .expect("propose post-compaction tail");
    }
    let final_index = nodes[leader_idx].last_index();

    // Spawn blank learner node 4 and add it to the cluster.
    let learner_dir = root.0.join("node-4");
    let b4 = BoundRaftNode::<LargeBlobSm>::bind_ephemeral().expect("bind learner 4");
    let addr4 = b4.addr;
    let mut cfg4 = RaftConfig::new(
        4,
        cfg.clone(),
        WalDurability::Fdatasync,
        Some(learner_dir.clone()),
    );
    cfg4.default_timeout = Duration::from_secs(15);
    let learner4 = RaftNode::spawn(cfg4, LargeBlobSm::new(), Some(b4)).expect("spawn learner 4");

    nodes[leader_idx]
        .add_learner(4, addr4)
        .expect("add learner 4");
    let target_index = nodes[leader_idx].last_index();
    assert!(target_index > final_index);

    // Wait for learner 4 to catch up via chunked InstallSnapshot (9 x 4 MiB chunks) + tail.
    nodes[leader_idx]
        .wait_learner_caught_up(4, target_index, Duration::from_secs(15))
        .expect("learner 4 must catch up via chunked 34 MiB InstallSnapshot + tail");

    // Verify leadership stayed stable (no spurious election timeouts during 34 MiB transfer!).
    assert!(
        nodes[leader_idx].is_leader(),
        "leader must retain leadership during 34 MiB chunked snapshot transfer"
    );
    assert_eq!(
        nodes[leader_idx].leader_term(),
        initial_term,
        "cluster term must not inflate during 34 MiB chunked snapshot transfer"
    );

    // Wait for learner 4 to apply through target_index and verify its state machine.
    let apply_deadline = Instant::now() + Duration::from_secs(5);
    while learner4.applied_index() < target_index && Instant::now() < apply_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(learner4.applied_index() >= target_index);
    let (count, last_byte, restored, restored_len) = learner4
        .query_state(|sm| {
            (
                sm.applied_count,
                sm.last_payload_byte,
                sm.restored_from_snapshot,
                sm.last_restored_len,
            )
        })
        .expect("query learner 4 state");
    assert_eq!(count, 15, "learner 4 must have all 15 applied entries");
    assert_eq!(last_byte, 15);
    assert!(restored, "learner 4 must have restored from snapshot");
    assert_eq!(restored_len, LARGE_SNAP_BYTES);

    // Shut down learner 4 and restart it from its persisted 34 MiB `raft.snap` + `raft.wal`!
    learner4.shutdown();
    let learner_snap_len = fs::metadata(learner_dir.join("raft.snap"))
        .expect("learner raft.snap exists")
        .len();
    assert!(learner_snap_len as usize > LARGE_SNAP_BYTES);

    let b4_restarted = BoundRaftNode::<LargeBlobSm>::bind_ephemeral().expect("bind restarted 4");
    let mut cfg4_restart =
        RaftConfig::new(4, cfg.clone(), WalDurability::Fdatasync, Some(learner_dir));
    cfg4_restart.default_timeout = Duration::from_secs(15);
    let learner4_restarted = RaftNode::spawn(cfg4_restart, LargeBlobSm::new(), Some(b4_restarted))
        .expect("restart learner 4 from 34 MiB raft.snap");
    assert!(learner4_restarted.snapshot_index() >= pre_compact_index);
    let (restarted_restored, restarted_len) = learner4_restarted
        .query_state(|sm| (sm.restored_from_snapshot, sm.last_restored_len))
        .expect("query restarted learner 4");
    assert!(restarted_restored);
    assert_eq!(restarted_len, LARGE_SNAP_BYTES);

    learner4_restarted.shutdown();
    for n in &nodes {
        n.shutdown();
    }
}
