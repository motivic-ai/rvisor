use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::{BoundRaftNode, ClusterConfig, NodeId, RaftConfig, WalDurability};
use rvisor_infra_membership::{
    MembershipConfig, MembershipNode, MembershipServer, MembershipStateMachine,
};
use rvisor_protocol::{HostArch, HostProbe, JoinRequest, PROTOCOL_VERSION};

// --- Test isolation helpers ---

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-membership-cluster-{label}-{}-{n}",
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

fn sample_probe(reclaimable: bool, idx: u8) -> HostProbe {
    HostProbe {
        arch: if idx.is_multiple_of(2) {
            HostArch::Arm64
        } else {
            HostArch::X86_64
        },
        cpu_feature_fingerprint: [idx; 32],
        total_memory_mib: 65_536,
        total_cpu_millis: 16_000,
        has_kvm: true,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable,
        reclaim_notice_ms: if reclaimable { 120_000 } else { 0 },
        gpu_count: u16::from(idx % 4),
        kernel_major: 6,
        kernel_minor: 18,
        page_size_bytes: 4096,
        user_va_bits: if idx.is_multiple_of(2) { 48 } else { 47 },
        warden_build_digest: [idx.wrapping_add(0x40); 32],
        gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
        gpu_classes: Vec::new(),
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    }
}

pub(crate) fn make_join_request(
    identity: &str,
    port: u16,
    reclaimable: bool,
    idx: u8,
) -> JoinRequest {
    JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: identity.to_owned(),
        listen_addr: format!("127.0.0.1:{port}"),
        tunnel_addr: String::new(),
        probe: sample_probe(reclaimable, idx),
    }
}

pub(crate) struct MembershipCluster {
    durability: WalDurability,
    membership_cfg: MembershipConfig,
    pub(crate) nodes: HashMap<NodeId, Arc<MembershipNode>>,
    pub(crate) servers: HashMap<NodeId, MembershipServer>,
    temp_dir: TempDirGuard,
}

impl MembershipCluster {
    pub(crate) fn start_3node(
        label: &str,
        durability: WalDurability,
        cfg: MembershipConfig,
    ) -> Self {
        let temp_dir = TempDirGuard::new(label);
        let ids: [NodeId; 3] = [1, 2, 3];
        let mut bounds: Vec<BoundRaftNode<MembershipStateMachine>> = Vec::with_capacity(3);
        let mut addrs: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(3);
        for &id in &ids {
            let b = MembershipNode::bind_ephemeral().expect("bind ephemeral raft peer");
            addrs.push((id, b.addr));
            bounds.push(b);
        }
        let cluster_cfg = ClusterConfig::voters_only(addrs);
        let mut nodes = HashMap::new();
        let mut servers = HashMap::new();
        for (id, b) in ids.into_iter().zip(bounds) {
            let state_dir = if durability == WalDurability::InMemory {
                None
            } else {
                Some(temp_dir.path().join(format!("node-{id}")))
            };
            let raft_cfg = RaftConfig::new(id, cluster_cfg.clone(), durability, state_dir);
            let node = Arc::new(
                MembershipNode::spawn(cfg.clone(), raft_cfg, Some(b))
                    .expect("spawn membership replica"),
            );
            let server =
                MembershipServer::bind_ephemeral(Arc::clone(&node)).expect("bind membership rpc");
            nodes.insert(id, node);
            servers.insert(id, server);
        }
        let cluster = Self {
            durability,
            membership_cfg: cfg,
            nodes,
            servers,
            temp_dir,
        };
        cluster
            .wait_for_leader(Duration::from_secs(5), None)
            .expect("initial leader elected");
        cluster
    }

    pub(crate) fn wait_for_leader(
        &self,
        timeout: Duration,
        exclude: Option<NodeId>,
    ) -> Option<Arc<MembershipNode>> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let candidate = self
                .nodes
                .iter()
                .filter(|&(&id, n)| Some(id) != exclude && n.is_leader())
                .map(|(_, n)| n)
                .max_by_key(|n| n.leader_term())
                .cloned();
            if let Some(l) = candidate {
                return Some(l);
            }
            thread::sleep(Duration::from_millis(5));
        }
        None
    }

    pub(crate) fn rpc_addr(&self, node_id: NodeId) -> SocketAddr {
        self.servers[&node_id].local_addr()
    }

    pub(crate) fn follower_id(&self, leader_id: NodeId) -> NodeId {
        *self
            .nodes
            .keys()
            .find(|&&id| id != leader_id && !self.nodes[&id].is_stopped())
            .expect("at least one live follower")
    }

    pub(crate) fn spawn_blank_learner(&mut self, new_id: NodeId) -> SocketAddr {
        let b = MembershipNode::bind_ephemeral().expect("bind learner");
        let addr = b.addr;
        let mut addrs: Vec<(NodeId, SocketAddr)> = self
            .nodes
            .iter()
            .map(|(&id, n)| (id, n.local_addr()))
            .collect();
        addrs.push((new_id, addr));
        let cfg = ClusterConfig {
            voters: self.nodes.keys().copied().collect(),
            learners: vec![new_id],
            addrs,
        };
        let state_dir = if self.durability == WalDurability::InMemory {
            None
        } else {
            Some(self.temp_dir.path().join(format!("node-{new_id}")))
        };
        let raft_cfg = RaftConfig::new(new_id, cfg, self.durability, state_dir);
        let node = Arc::new(
            MembershipNode::spawn(self.membership_cfg.clone(), raft_cfg, Some(b))
                .expect("spawn learner"),
        );
        let server =
            MembershipServer::bind_ephemeral(Arc::clone(&node)).expect("bind learner server");
        self.nodes.insert(new_id, node);
        self.servers.insert(new_id, server);
        addr
    }

    pub(crate) fn wait_all_applied(&self, node_ids: &[NodeId], min_index: u64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if node_ids
                .iter()
                .all(|id| self.nodes[id].applied_index() >= min_index)
            {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("nodes {node_ids:?} did not apply up to index {min_index}");
    }
}

impl Drop for MembershipCluster {
    fn drop(&mut self) {
        for srv in self.servers.values() {
            srv.shutdown();
        }
        for node in self.nodes.values() {
            node.shutdown();
        }
    }
}
