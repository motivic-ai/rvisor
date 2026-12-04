use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rvisor_infra_log::raft::{
    BoundRaftNode, NodeId, RaftConfig, RaftError, RaftNode, ReplicatedLog, StateMachine,
};
use rvisor_protocol::{JobId, LeaderTerm, RequestId, WorkerId};

use crate::router::{LookupResult, PortBlockLookup};
use crate::svid_mtls::SvidMtlsTransportConfig;

use super::allocator::PortBlockAllocator;
use super::codec::{
    REQUEST_HEADER_LEN, REQUEST_WIRE_VERSION, decode_apply_reply, encode_apply_reply,
    encode_codec_err_reply,
};
use super::mtls_transport::{BoundMtlsPortBlockNode, MtlsRaftProxy};
use super::types::{
    AllocatorCommand, AllocatorError, AllocatorEvent, EgressBlock, IpDrainStatus, PoolConfig,
    PoolId, PoolStats, PortBlockSnapshot, RecentRequest, SlotOwner,
};

/// Errors returned by [`ReplicatedPortBlockGroup`] consensus-backed operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplicatedAllocatorError {
    /// Underlying Raft consensus, leadership, WAL, or transport error.
    Raft(RaftError),
    /// Deterministic domain error returned by [`PortBlockAllocator`] after quorum commit.
    Allocator(AllocatorError),
    /// Command or reply binary codec error.
    Codec(String),
}

impl fmt::Display for ReplicatedAllocatorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Raft(err) => write!(f, "raft consensus error: {err}"),
            Self::Allocator(err) => write!(f, "port-block allocator error: {err}"),
            Self::Codec(msg) => write!(f, "port-block codec error: {msg}"),
        }
    }
}

impl std::error::Error for ReplicatedAllocatorError {}

impl From<RaftError> for ReplicatedAllocatorError {
    fn from(err: RaftError) -> Self {
        Self::Raft(err)
    }
}

impl From<AllocatorError> for ReplicatedAllocatorError {
    fn from(err: AllocatorError) -> Self {
        Self::Allocator(err)
    }
}

/// Deterministic `rvisor_infra_log::raft::StateMachine` driving [`PortBlockAllocator`].
///
/// The Raft actor thread is the sole writer inside [`StateMachine::apply`] and
/// [`StateMachine::restore_snapshot`]; readers (such as [`ReplicatedPortBlockLookup`]
/// wired into [`crate::router::EdgeRouter`]) perform lock-minimal `O(1)` reads directly
/// against the committed state machine with zero duplicate memory.
pub struct PortBlockStateMachine {
    shared: Arc<RwLock<PortBlockAllocator>>,
    last_applied_raft_index: u64,
}

impl PortBlockStateMachine {
    /// Construct a new [`PortBlockStateMachine`] initialized with `config`.
    pub fn new(config: PoolConfig) -> Result<Self, AllocatorError> {
        let allocator = PortBlockAllocator::new(config)?;
        Ok(Self {
            shared: Arc::new(RwLock::new(allocator)),
            last_applied_raft_index: 0,
        })
    }

    /// Clone a shared read handle to the committed [`PortBlockAllocator`].
    pub fn shared_handle(&self) -> Arc<RwLock<PortBlockAllocator>> {
        Arc::clone(&self.shared)
    }

    /// Convenience alias matching [`StateMachine::encode_snapshot`].
    pub fn snapshot(&self) -> Result<Vec<u8>, String> {
        self.encode_snapshot()
    }

    /// Convenience alias matching [`StateMachine::restore_snapshot`].
    pub fn restore(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.restore_snapshot(bytes)
    }
}

impl StateMachine for PortBlockStateMachine {
    fn apply(&mut self, index: u64, _term: LeaderTerm, payload: &[u8]) -> Vec<u8> {
        if index <= self.last_applied_raft_index {
            return Vec::new();
        }
        self.last_applied_raft_index = index;

        let (request_id, cmd_bytes) = match payload.first() {
            Some(&REQUEST_WIRE_VERSION) if payload.len() >= REQUEST_HEADER_LEN => (
                Some(RequestId::try_from(&payload[1..REQUEST_HEADER_LEN]).unwrap()),
                &payload[REQUEST_HEADER_LEN..],
            ),
            _ => (None, payload),
        };
        let (now_ms, cmd) = match AllocatorCommand::decode(cmd_bytes) {
            Ok(decoded) => decoded,
            Err(msg) => return encode_codec_err_reply(&msg),
        };
        // A retry may carry a new `now_ms`, so the stored command skips version and timestamp.
        let command = &cmd_bytes[9..];
        let mut guard = self.shared.write().unwrap_or_else(|e| e.into_inner());
        if let Some(seen) = request_id.and_then(|id| guard.recent_requests.get(&id)) {
            if seen.command == command {
                return seen.reply.clone();
            }
            return encode_apply_reply(Err(AllocatorError::RequestIdReused));
        }
        let reply = encode_apply_reply(guard.apply(cmd, now_ms));
        if let Some(id) = request_id {
            let entry = RecentRequest {
                command: command.to_vec(),
                reply: reply.clone(),
            };
            guard.recent_requests.insert(id, entry);
        }
        reply
    }

    fn encode_snapshot(&self) -> Result<Vec<u8>, String> {
        let guard = self.shared.read().unwrap_or_else(|e| e.into_inner());
        guard.encode_snapshot()
    }

    fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<(), String> {
        let restored = PortBlockAllocator::from_snapshot(bytes)?;
        let mut guard = self.shared.write().unwrap_or_else(|e| e.into_inner());
        *guard = restored;
        self.last_applied_raft_index = 0;
        Ok(())
    }
}

/// Thread-safe [`PortBlockLookup`] reading committed `(public_ipv4, port) -> JobId`
/// directly from a [`ReplicatedPortBlockGroup`]'s Raft state machine.
#[derive(Clone)]
pub struct ReplicatedPortBlockLookup {
    shared: Arc<RwLock<PortBlockAllocator>>,
}

impl ReplicatedPortBlockLookup {
    /// Inspect detailed committed ownership state for `(public_ip, port)`.
    pub fn lookup_slot(&self, public_ip: Ipv4Addr, port: u16) -> SlotOwner {
        self.shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_slot(public_ip, port)
    }
}

impl PortBlockLookup for ReplicatedPortBlockLookup {
    fn lookup_port_block(&self, public_ip: Ipv4Addr, port: u16) -> LookupResult<JobId> {
        let guard = self.shared.read().unwrap_or_else(|e| e.into_inner());
        match guard.lookup_owner(public_ip, port) {
            Some(job_id) => LookupResult::Found(job_id),
            None => LookupResult::NotFound,
        }
    }
}

/// High-level replicated egress port-block owning group backed by `rvisor-infra-log`'s
/// Multi-Raft consensus engine (`Arc<RaftNode<PortBlockStateMachine>>`).
#[derive(Clone)]
pub struct ReplicatedPortBlockGroup {
    node: Arc<RaftNode<PortBlockStateMachine>>,
    shared: Arc<RwLock<PortBlockAllocator>>,
    mtls_proxy: Option<Arc<MtlsRaftProxy>>,
}

impl ReplicatedPortBlockGroup {
    /// Pre-bind an ephemeral loopback TCP listener (`127.0.0.1:0`) for a Raft replica.
    pub fn bind_ephemeral() -> Result<BoundRaftNode<PortBlockStateMachine>, RaftError> {
        BoundRaftNode::bind_ephemeral()
    }

    /// Pre-bind an ephemeral loopback mTLS 1.3 TCP listener (`127.0.0.1:0`) for a Raft replica.
    pub fn bind_ephemeral_mtls() -> Result<BoundMtlsPortBlockNode, RaftError> {
        BoundMtlsPortBlockNode::bind_ephemeral()
    }

    /// Spawn a Raft replica owning a [`PortBlockStateMachine`] configured with `pool_config`.
    pub fn spawn(
        pool_config: PoolConfig,
        raft_config: RaftConfig,
        bound: Option<BoundRaftNode<PortBlockStateMachine>>,
    ) -> Result<Self, RaftError> {
        let sm = PortBlockStateMachine::new(pool_config)
            .map_err(|e| RaftError::InvalidConfig(e.to_string()))?;
        let shared = sm.shared_handle();
        let node = Arc::new(RaftNode::spawn(raft_config, sm, bound)?);
        Ok(Self {
            node,
            shared,
            mtls_proxy: None,
        })
    }

    /// Spawn a Raft replica whose inter-node Raft RPC links (`AppendEntries`, `RequestVote`,
    /// `InstallSnapshot`) authenticate mutually via per-connection mTLS 1.3 X.509-SVIDs.
    ///
    /// Peers failing SPIFFE trust-bundle or `PeerPolicy` verification are rejected at TLS
    /// handshake before any Raft wire frames can reach the consensus state machine.
    pub fn spawn_with_svid_mtls(
        pool_config: PoolConfig,
        mut raft_config: RaftConfig,
        bound: Option<BoundMtlsPortBlockNode>,
        svid_mtls: SvidMtlsTransportConfig,
    ) -> Result<Self, RaftError> {
        let bound_mtls = match bound {
            Some(b) => b,
            None => BoundMtlsPortBlockNode::bind_ephemeral()?,
        };
        let internal_bound = BoundRaftNode::<PortBlockStateMachine>::bind_ephemeral()?;
        let internal_addr = internal_bound.addr;

        let proxy = MtlsRaftProxy::start(bound_mtls, internal_addr, svid_mtls)?;

        // Rewrite peer addresses in `raft_config.initial_config.addrs` so the internal
        // `RaftNode` dials local mTLS forwarders for remote peers while advertising our
        // internal loopback address for `self.node_id`.
        let self_id = raft_config.node_id;
        let mut rewritten_addrs = Vec::with_capacity(raft_config.initial_config.addrs.len());
        for &(peer_id, peer_addr) in &raft_config.initial_config.addrs {
            if peer_id == self_id {
                rewritten_addrs.push((peer_id, internal_addr));
            } else {
                let fwd_addr = proxy.ensure_outbound_forwarder(peer_id, peer_addr)?;
                rewritten_addrs.push((peer_id, fwd_addr));
            }
        }
        raft_config.initial_config.addrs = rewritten_addrs;

        let sm = PortBlockStateMachine::new(pool_config)
            .map_err(|e| RaftError::InvalidConfig(e.to_string()))?;
        let shared = sm.shared_handle();
        let node = match RaftNode::spawn(raft_config, sm, Some(internal_bound)) {
            Ok(n) => Arc::new(n),
            Err(e) => {
                proxy.shutdown();
                return Err(e);
            }
        };

        Ok(Self {
            node,
            shared,
            mtls_proxy: Some(proxy),
        })
    }

    /// Wrap an already-spawned `Arc<RaftNode<PortBlockStateMachine>>`.
    pub fn from_node(node: Arc<RaftNode<PortBlockStateMachine>>) -> Result<Self, RaftError> {
        let shared = node.query_state(PortBlockStateMachine::shared_handle)?;
        Ok(Self {
            node,
            shared,
            mtls_proxy: None,
        })
    }

    /// Access the underlying `Arc<RaftNode<PortBlockStateMachine>>`.
    pub fn node(&self) -> &Arc<RaftNode<PortBlockStateMachine>> {
        &self.node
    }

    /// Build a [`ReplicatedPortBlockLookup`] suitable for wiring directly into
    /// [`crate::router::EdgeRouter`].
    pub fn lookup(&self) -> ReplicatedPortBlockLookup {
        ReplicatedPortBlockLookup {
            shared: Arc::clone(&self.shared),
        }
    }

    pub fn node_id(&self) -> NodeId {
        self.node.node_id()
    }

    pub fn local_addr(&self) -> SocketAddr {
        match &self.mtls_proxy {
            Some(proxy) => proxy.mtls_addr,
            None => self.node.local_addr(),
        }
    }

    /// Force active mTLS 1.3 Raft peer sockets to reconnect and perform fresh TLS 1.3
    /// handshakes (for example after rotating leaf SVIDs or CA trust anchors).
    ///
    /// No-op when mTLS is not enabled.
    pub fn recycle_mtls_connections(&self) {
        if let Some(proxy) = &self.mtls_proxy {
            proxy.recycle_connections();
        }
    }

    /// Returns `(accepted_handshakes, rejected_handshakes)` for the mTLS 1.3 Raft listener,
    /// or `None` if this replica runs in plaintext mode.
    pub fn mtls_handshake_counts(&self) -> Option<(u64, u64)> {
        self.mtls_proxy.as_ref().map(|p| p.handshake_counts())
    }

    pub fn is_leader(&self) -> bool {
        self.node.is_leader()
    }

    pub fn leader_id(&self) -> Option<NodeId> {
        self.node.leader_id()
    }

    pub fn leader_term(&self) -> LeaderTerm {
        self.node.leader_term()
    }

    pub fn commit_index(&self) -> u64 {
        self.node.commit_index()
    }

    pub fn applied_index(&self) -> u64 {
        self.node.applied_index()
    }

    pub fn snapshot_index(&self) -> u64 {
        self.node.snapshot_index()
    }

    pub fn read_index(&self) -> Result<u64, RaftError> {
        self.node.read_index()
    }

    pub fn compact_up_to(&self, up_to_index: u64) -> Result<(), RaftError> {
        self.node.compact_up_to(up_to_index)
    }

    pub fn add_learner(&self, node_id: NodeId, addr: SocketAddr) -> Result<u64, RaftError> {
        let target_addr = match &self.mtls_proxy {
            Some(proxy) => proxy.ensure_outbound_forwarder(node_id, addr)?,
            None => addr,
        };
        self.node.add_learner(node_id, target_addr)
    }

    pub fn promote_learner(&self, node_id: NodeId) -> Result<u64, RaftError> {
        self.node.promote_learner(node_id)
    }

    pub fn remove_voter(&self, node_id: NodeId) -> Result<u64, RaftError> {
        self.node.remove_voter(node_id)
    }

    pub fn wait_learner_caught_up(
        &self,
        learner_id: NodeId,
        target_index: u64,
        timeout: Duration,
    ) -> Result<(), RaftError> {
        self.node
            .wait_learner_caught_up(learner_id, target_index, timeout)
    }

    pub fn set_partitioned(&self, isolated: bool) {
        if let Some(proxy) = &self.mtls_proxy {
            proxy.set_partitioned(isolated);
        }
        self.node.set_partitioned(isolated);
    }

    pub fn shutdown(&self) {
        if let Some(proxy) = &self.mtls_proxy {
            proxy.shutdown();
        }
        self.node.shutdown();
    }

    pub fn kill(&self) {
        if let Some(proxy) = &self.mtls_proxy {
            proxy.shutdown();
        }
        self.node.kill();
    }

    /// Propose any [`AllocatorCommand`] at timestamp `now_ms` through Raft and wait for commit.
    ///
    /// A `Timeout` or `OutcomeUnknown` error does not mean the command was not applied
    /// (`NotLeader` means the proposal was never appended). Pick one
    /// `request_id` per logical operation and pass the same one on every retry: the group
    /// applies it at most once and answers retries with the original reply while the request
    /// is still in the window ([`RECENT_REQUEST_WINDOW`] requests, [`RECENT_REQUEST_BYTES`]).
    pub fn propose_command(
        &self,
        request_id: RequestId,
        cmd: AllocatorCommand,
        now_ms: u64,
    ) -> Result<AllocatorEvent, ReplicatedAllocatorError> {
        let payload = cmd
            .encode_request(now_ms, request_id)
            .map_err(ReplicatedAllocatorError::Codec)?;
        let receipt = self.node.propose(payload)?;
        decode_apply_reply(&receipt.response)
    }

    /// Register a single public IPv4 address into `pool` (`PoolId::Shared` or `PoolId::Tenant(id)`).
    pub fn register_address(
        &self,
        request_id: RequestId,
        pool: PoolId,
        ip: Ipv4Addr,
        region_id: u16,
    ) -> Result<usize, ReplicatedAllocatorError> {
        match self.propose_command(
            request_id,
            AllocatorCommand::RegisterAddress {
                pool,
                ip,
                region_id,
            },
            0,
        )? {
            AllocatorEvent::AddressRegistered { blocks_added, .. } => Ok(blocks_added),
            other => Err(ReplicatedAllocatorError::Codec(format!(
                "unexpected event for RegisterAddress: {other:?}"
            ))),
        }
    }

    /// Atomically add one or more public IPv4 addresses into `pool` (`PoolId::Shared` or
    /// `PoolId::Tenant(tenant_id)`).
    pub fn add_pool(
        &self,
        request_id: RequestId,
        pool: PoolId,
        ips: &[Ipv4Addr],
        region_id: u16,
    ) -> Result<usize, ReplicatedAllocatorError> {
        match self.propose_command(
            request_id,
            AllocatorCommand::RegisterAddresses {
                pool,
                ips: ips.to_vec(),
                region_id,
            },
            0,
        )? {
            AllocatorEvent::AddressesRegistered { blocks_added, .. } => Ok(blocks_added),
            other => Err(ReplicatedAllocatorError::Codec(format!(
                "unexpected event for RegisterAddresses: {other:?}"
            ))),
        }
    }

    /// Assign an initial egress port block to `job_id` from `pool` at `now_ms`.
    pub fn assign_placement(
        &self,
        request_id: RequestId,
        job_id: JobId,
        pool: PoolId,
        now_ms: u64,
    ) -> Result<EgressBlock, ReplicatedAllocatorError> {
        match self.propose_command(
            request_id,
            AllocatorCommand::AllocateInitial { pool, job_id },
            now_ms,
        )? {
            AllocatorEvent::BlockAllocated(block) => Ok(block),
            other => Err(ReplicatedAllocatorError::Codec(format!(
                "unexpected event for AllocateInitial: {other:?}"
            ))),
        }
    }

    /// Allocate an additional growth port block for `job_id` on port exhaustion at `now_ms`.
    pub fn grow_block(
        &self,
        request_id: RequestId,
        job_id: JobId,
        pool: PoolId,
        now_ms: u64,
    ) -> Result<EgressBlock, ReplicatedAllocatorError> {
        match self.propose_command(
            request_id,
            AllocatorCommand::AllocateGrowth { pool, job_id },
            now_ms,
        )? {
            AllocatorEvent::BlockAllocated(block) => Ok(block),
            other => Err(ReplicatedAllocatorError::Codec(format!(
                "unexpected event for AllocateGrowth: {other:?}"
            ))),
        }
    }

    /// Lease a chunk of `chunk_size` blocks from `pool` to `worker_id` (Decision 7 `Leased-Chunk+Detach`).
    pub fn allocate_chunk(
        &self,
        request_id: RequestId,
        worker_id: WorkerId,
        pool: PoolId,
        chunk_size: u16,
        now_ms: u64,
    ) -> Result<Vec<EgressBlock>, ReplicatedAllocatorError> {
        match self.propose_command(
            request_id,
            AllocatorCommand::AllocateChunk {
                worker_id,
                pool,
                chunk_size,
            },
            now_ms,
        )? {
            AllocatorEvent::ChunkAllocated { blocks, .. } => Ok(blocks),
            other => Err(ReplicatedAllocatorError::Codec(format!(
                "unexpected event for AllocateChunk: {other:?}"
            ))),
        }
    }

    /// Detach `block` from `worker_id`'s leased chunk into owning-group ownership for `job_id`
    /// when `job_id` moves off `worker_id`.
    pub fn detach_block(
        &self,
        request_id: RequestId,
        job_id: JobId,
        block: EgressBlock,
        worker_id: WorkerId,
        now_ms: u64,
    ) -> Result<EgressBlock, ReplicatedAllocatorError> {
        match self.propose_command(
            request_id,
            AllocatorCommand::DetachBlock {
                job_id,
                ip: block.public_ip,
                block_index: block.block_index,
                worker_id,
            },
            now_ms,
        )? {
            AllocatorEvent::BlockDetached { block, .. } => Ok(block),
            other => Err(ReplicatedAllocatorError::Codec(format!(
                "unexpected event for DetachBlock: {other:?}"
            ))),
        }
    }

    /// Reclaim non-detached blocks still leased to `worker_id` in `pool` on worker eviction/departure,
    /// preserving any blocks previously detached to live moved sandboxes.
    pub fn release_worker_chunk(
        &self,
        request_id: RequestId,
        worker_id: WorkerId,
        pool: PoolId,
        chunk_blocks: &[(Ipv4Addr, u16)],
        was_used: bool,
        now_ms: u64,
    ) -> Result<Vec<EgressBlock>, ReplicatedAllocatorError> {
        match self.propose_command(
            request_id,
            AllocatorCommand::ReleaseWorkerChunk {
                worker_id,
                pool,
                chunk_blocks: chunk_blocks.to_vec(),
                was_used,
            },
            now_ms,
        )? {
            AllocatorEvent::BlocksReleased { released, .. } => Ok(released),
            other => Err(ReplicatedAllocatorError::Codec(format!(
                "unexpected event for ReleaseWorkerChunk: {other:?}"
            ))),
        }
    }

    /// Release all port blocks owned by `job_id` on exit (`was_used == true` enters `TIME_WAIT` quarantine).
    pub fn release_sandbox(
        &self,
        request_id: RequestId,
        job_id: JobId,
        was_used: bool,
        now_ms: u64,
    ) -> Result<Vec<EgressBlock>, ReplicatedAllocatorError> {
        match self.propose_command(
            request_id,
            AllocatorCommand::ReleaseSandbox { job_id, was_used },
            now_ms,
        )? {
            AllocatorEvent::BlocksReleased { released, .. } => Ok(released),
            other => Err(ReplicatedAllocatorError::Codec(format!(
                "unexpected event for ReleaseSandbox: {other:?}"
            ))),
        }
    }

    /// Release a single assigned port block.
    pub fn release_block(
        &self,
        request_id: RequestId,
        ip: Ipv4Addr,
        block_index: u16,
        was_used: bool,
        now_ms: u64,
    ) -> Result<EgressBlock, ReplicatedAllocatorError> {
        match self.propose_command(
            request_id,
            AllocatorCommand::ReleaseBlock {
                ip,
                block_index,
                was_used,
            },
            now_ms,
        )? {
            AllocatorEvent::BlocksReleased { mut released, .. } => {
                released.pop().ok_or_else(|| {
                    ReplicatedAllocatorError::Codec("ReleaseBlock returned empty list".into())
                })
            }
            other => Err(ReplicatedAllocatorError::Codec(format!(
                "unexpected event for ReleaseBlock: {other:?}"
            ))),
        }
    }

    /// Deterministically advance logical allocator time in the Raft log and reap all
    /// expired `TIME_WAIT` quarantines across every pool.
    pub fn advance_time(
        &self,
        request_id: RequestId,
        now_ms: u64,
    ) -> Result<usize, ReplicatedAllocatorError> {
        match self.propose_command(request_id, AllocatorCommand::ReapExpiredQuarantine, now_ms)? {
            AllocatorEvent::QuarantineReaped { reclaimed_blocks } => Ok(reclaimed_blocks),
            other => Err(ReplicatedAllocatorError::Codec(format!(
                "unexpected event for ReapExpiredQuarantine: {other:?}"
            ))),
        }
    }

    /// Begin draining `public_ip` in `pool` via Raft consensus.
    ///
    /// Refuses new allocations from `public_ip` while keeping existing allocated blocks active and
    /// routable across the cluster.
    pub fn begin_ip_drain(
        &self,
        request_id: RequestId,
        pool: PoolId,
        public_ip: Ipv4Addr,
        now_ms: u64,
    ) -> Result<IpDrainStatus, ReplicatedAllocatorError> {
        match self.propose_command(
            request_id,
            AllocatorCommand::BeginIpDrain { pool, public_ip },
            now_ms,
        )? {
            AllocatorEvent::IpDrainStarted(status) => Ok(status),
            other => Err(ReplicatedAllocatorError::Codec(format!(
                "unexpected event for BeginIpDrain: {other:?}"
            ))),
        }
    }

    /// Permanently retire a fully drained `public_ip` from `pool` via Raft consensus.
    pub fn retire_drained_ip(
        &self,
        request_id: RequestId,
        pool: PoolId,
        public_ip: Ipv4Addr,
        now_ms: u64,
    ) -> Result<(), ReplicatedAllocatorError> {
        match self.propose_command(
            request_id,
            AllocatorCommand::RetireDrainedIp { pool, public_ip },
            now_ms,
        )? {
            AllocatorEvent::IpRetired { .. } => Ok(()),
            other => Err(ReplicatedAllocatorError::Codec(format!(
                "unexpected event for RetireDrainedIp: {other:?}"
            ))),
        }
    }

    /// Return all registered `(PoolId, Ipv4Addr)` pairs belonging to `region_id` on local applied state.
    pub fn addresses_in_region(&self, region_id: u16) -> Vec<(PoolId, Ipv4Addr)> {
        self.shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .addresses_in_region(region_id)
    }

    /// Read-only query of live drain status for `public_ip` in `pool` on local applied state.
    pub fn ip_drain_status(&self, pool: PoolId, public_ip: Ipv4Addr, now_ms: u64) -> IpDrainStatus {
        self.shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .ip_drain_status(pool, public_ip, now_ms)
    }

    /// Fast `O(1)` lookup of the committed owning [`JobId`] for `(public_ipv4, port)`.
    pub fn lookup_owner(&self, public_ipv4: Ipv4Addr, port: u16) -> LookupResult<JobId> {
        let guard = self.shared.read().unwrap_or_else(|e| e.into_inner());
        match guard.lookup_owner(public_ipv4, port) {
            Some(job_id) => LookupResult::Found(job_id),
            None => LookupResult::NotFound,
        }
    }

    /// Linearizable quorum-confirmed lookup of `(public_ipv4, port)` via Raft `ReadIndex`.
    pub fn linearizable_lookup_owner(
        &self,
        public_ipv4: Ipv4Addr,
        port: u16,
    ) -> Result<LookupResult<JobId>, RaftError> {
        let _idx = self.node.read_index()?;
        Ok(self.lookup_owner(public_ipv4, port))
    }

    /// Inspect detailed committed ownership state for `(public_ipv4, port)`.
    pub fn lookup_slot(&self, public_ipv4: Ipv4Addr, port: u16) -> SlotOwner {
        self.shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_slot(public_ipv4, port)
    }

    /// Return current committed statistics for `pool`.
    pub fn pool_stats(&self, pool: PoolId) -> Option<PoolStats> {
        self.shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .pool_stats(pool)
    }

    /// Return all blocks currently held directly by `job_id`.
    pub fn blocks_for_sandbox(&self, job_id: JobId) -> Vec<EgressBlock> {
        self.shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .blocks_for_sandbox(job_id)
    }

    /// Return all non-detached chunk blocks currently leased to `worker_id`.
    pub fn worker_chunk_blocks(&self, worker_id: WorkerId) -> Vec<EgressBlock> {
        self.shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .worker_chunk_blocks(worker_id)
    }

    /// Capture a canonical point-in-time summary snapshot of the committed allocator state.
    pub fn snapshot_state(&self) -> PortBlockSnapshot {
        self.shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot_state()
    }

    /// Encode the full committed allocator state into `RVPB` binary snapshot bytes.
    pub fn encode_snapshot(&self) -> Result<Vec<u8>, String> {
        self.shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .encode_snapshot()
    }
}
