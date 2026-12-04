//! Shared 3-node Raft volume cluster & failover harness.

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobSlice, BlobStore, LocalDirStore};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, NoopStateMachine, RaftConfig, RaftError, RaftNode,
    ReplicatedLog, WalDurability,
};
use rvisor_infra_volume::{
    BoundAddress, ExtentBacking, ExtentDelta, InodeId, LeaseMode, ListenEndpoint, ManualClock,
    RaftVolumeLog, SessionId, VOLUME_PROTO_VERSION, VolumeClient, VolumeError, VolumeId, VolumeLog,
    VolumeRequest, VolumeRequestEnvelope, VolumeResponse, VolumeServer, VolumeServerHandle,
    VolumeService, VolumeServiceConfig,
};
use rvisor_protocol::{JobId, PlacementEpoch};

pub const ELECTION_TIMEOUT: Duration = Duration::from_secs(15);
pub const CATCHUP_TIMEOUT: Duration = Duration::from_secs(15);

// ---------------------------------------------------------------------------
// Isolation & RAII guards
// ---------------------------------------------------------------------------

pub struct TempDirGuard(PathBuf);

impl TempDirGuard {
    pub fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-raft-vol-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    pub fn path(&self) -> &Path {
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
pub struct RaftVolumeCluster {
    pub durability: WalDurability,
    pub addrs: HashMap<NodeId, SocketAddr>,
    pub nodes: HashMap<NodeId, Arc<RaftNode<NoopStateMachine>>>,
    pub blob_store: Arc<LocalDirStore>,
    pub temp_dir: TempDirGuard,
}

impl RaftVolumeCluster {
    pub fn start_3node(label: &str, durability: WalDurability) -> Self {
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

    pub fn cluster_config(&self) -> ClusterConfig {
        let mut pairs: Vec<(NodeId, SocketAddr)> =
            self.addrs.iter().map(|(&id, &addr)| (id, addr)).collect();
        pairs.sort_by_key(|(id, _)| *id);
        ClusterConfig::voters_only(pairs)
    }

    pub fn wait_for_leader(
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

    pub fn follower_of(&self, leader_id: NodeId) -> Arc<RaftNode<NoopStateMachine>> {
        self.nodes
            .iter()
            .find(|&(&id, n)| id != leader_id && !n.is_stopped() && !n.is_leader())
            .map(|(_, n)| Arc::clone(n))
            .expect("at least one live follower")
    }

    /// Kill `node_id` and remove its `Arc` so its listener socket is released
    /// (allowing a clean restart on the exact same address later).
    pub fn kill_node(&mut self, node_id: NodeId) {
        if let Some(node) = self.nodes.remove(&node_id) {
            node.kill();
            drop(node);
        }
    }

    /// Restart a previously killed node from its original `state_dir` and TCP address.
    pub fn restart_node(&mut self, node_id: NodeId) -> Arc<RaftNode<NoopStateMachine>> {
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

    pub fn wait_caught_up(&self, node_id: NodeId, min_index: u64, timeout: Duration) {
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

    pub fn open_volume_service(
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
pub fn wait_read_index(leader: &Arc<RaftNode<NoopStateMachine>>, timeout: Duration) -> u64 {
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

pub fn job(seq: u64) -> JobId {
    JobId::new(1, seq)
}

pub fn call_svc(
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

pub fn put_extent(store: &dyn BlobStore, file_offset: u64, bytes: &[u8]) -> ExtentDelta {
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

pub fn aligned_payload(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i % 251) as u8))
        .collect()
}

pub fn create_and_write_file(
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

pub fn mkdir_in(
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

pub const WIRE_CODE_IO: u16 = 26;
pub const WIRE_CODE_NOT_LEADER: u16 = 27;

pub fn is_not_leader_err(err: &VolumeError) -> bool {
    matches!(
        err,
        VolumeError::NotLeader { .. }
            | VolumeError::Remote {
                code: WIRE_CODE_NOT_LEADER,
                ..
            }
    )
}

pub fn is_retryable_failover_err(err: &VolumeError) -> bool {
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

pub struct FailoverTcpClient {
    pub endpoints: Vec<SocketAddr>,
    pub active_idx: usize,
    pub client: Option<VolumeClient>,
    pub session_id: SessionId,
    pub next_seq: u64,
    pub volume_id: VolumeId,
    pub job_id: JobId,
    pub placement_epoch: u64,
}

impl FailoverTcpClient {
    pub fn new(endpoints: Vec<SocketAddr>, volume_id: VolumeId, job_id: JobId) -> Self {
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

    pub fn set_endpoints(&mut self, endpoints: Vec<SocketAddr>) {
        self.endpoints = endpoints;
        self.active_idx = 0;
        self.client = None;
    }

    pub fn reconnect_to_leader(&mut self) -> Result<(), VolumeError> {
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

    pub fn call_with_retry(
        &mut self,
        request: VolumeRequest,
    ) -> Result<VolumeResponse, VolumeError> {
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

pub fn spawn_tcp_volume_server(svc: Arc<VolumeService>) -> (VolumeServerHandle, SocketAddr) {
    let server = VolumeServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .expect("bind TCP VolumeServer on ephemeral port");
    let addr = match *server.bound_addr() {
        BoundAddress::Tcp(sa) => sa,
        #[cfg(unix)]
        BoundAddress::Unix(_) => unreachable!("requested TCP listener"),
    };
    (server.spawn(), addr)
}
