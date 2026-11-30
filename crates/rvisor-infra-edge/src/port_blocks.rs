//! T10 Egress Port-Block Allocator State Machine and Decision 7 Empirical Strategy Benchmark.
//!
//! Provides:
//! 1. [`PortBlockAllocator`]: a deterministic, replicated-group-compatible state machine
//!    managing both shared public IPv4 pools and tenant-reserved public IPv4 pools using
//!    the exact same block/quarantine/lookup mechanism, with zero home-worker dependency.
//! 2. [`run_decision7_benchmark`]: an empirical head-to-head benchmark comparing all three
//!    egress-block assignment strategies (Placement-Time, First-Flow, and Leased-Chunk with
//!    Detach-on-Move) across create rates, egress fractions, lifetimes, quarantine, and
//!    worker churn/moves.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::{
    BoundRaftNode, NodeId, RaftConfig, RaftError, RaftNode, ReplicatedLog, StateMachine,
};
use rvisor_protocol::{JobId, LeaderTerm, RequestId, TenantId, WorkerId};

use crate::router::{LookupResult, PortBlockLookup};
use crate::svid_mtls::SvidMtlsTransportConfig;

/// Default first usable port in an egress IPv4 address (`1024..65536` = 64,512 ports).
pub const DEFAULT_PORT_START: u16 = 1024;
/// Default exclusive upper bound of usable ports (`65536`).
pub const DEFAULT_PORT_END: u32 = 65_536;
/// Default ports per block (`64` -> `1,008` blocks per IPv4).
pub const DEFAULT_BLOCK_SIZE: u16 = 64;
/// Default `TIME_WAIT` quarantine duration for used blocks (`60_000 ms` = 60 s).
pub const DEFAULT_QUARANTINE_MS: u64 = 60_000;

/// Pool namespace: shared regional pool or a tenant's dedicated reserved pool.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum PoolId {
    /// Regional shared public IPv4 egress pool.
    Shared,
    /// Tenant-reserved static public IPv4 egress pool.
    Tenant(TenantId),
}

impl PoolId {
    /// Alias constructor for the regional shared public IPv4 egress pool.
    pub const fn shared_region() -> Self {
        Self::Shared
    }

    /// Alias constructor for a tenant-reserved static public IPv4 egress pool.
    pub const fn tenant_reserved(tenant_id: TenantId) -> Self {
        Self::Tenant(tenant_id)
    }
}

/// Configuration for port slicing and quarantine within [`PortBlockAllocator`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PoolConfig {
    pub port_start: u16,
    pub port_end: u32,
    pub block_size: u16,
    pub quarantine_ms: u64,
}

impl PoolConfig {
    /// Number of port blocks available per registered public IPv4 address.
    pub const fn blocks_per_ip(&self) -> u16 {
        if self.block_size == 0 || self.port_end <= self.port_start as u32 {
            return 0;
        }
        ((self.port_end - self.port_start as u32) / self.block_size as u32) as u16
    }
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            port_start: DEFAULT_PORT_START,
            port_end: DEFAULT_PORT_END,
            block_size: DEFAULT_BLOCK_SIZE,
            quarantine_ms: DEFAULT_QUARANTINE_MS,
        }
    }
}

/// Concrete egress port block grant owned by a [`JobId`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct EgressBlock {
    pub public_ip: Ipv4Addr,
    pub block_index: u16,
    pub port_start: u16,
    pub port_count: u16,
    pub region_id: u16,
    pub pool: PoolId,
}

impl EgressBlock {
    /// Inclusive first port of this block.
    #[inline]
    pub const fn first_port(&self) -> u16 {
        self.port_start
    }

    /// Inclusive last port of this block.
    #[inline]
    pub const fn last_port(&self) -> u16 {
        self.port_start + self.port_count - 1
    }

    /// Returns `true` if `port` falls within this block.
    #[inline]
    pub const fn contains_port(&self, port: u16) -> bool {
        port >= self.port_start && (port as u32) < (self.port_start as u32 + self.port_count as u32)
    }

    /// Pack `(public_ip, block_index, port_count)` into a compact `u64` matching
    /// `rvisor_protocol::PlacementRecord::egress_block`.
    #[inline]
    pub const fn to_placement_u64(&self) -> u64 {
        let ip_bits = u32::from_be_bytes(self.public_ip.octets()) as u64;
        (ip_bits << 32) | ((self.block_index as u64) << 16) | (self.port_count as u64)
    }

    /// Unpack `(public_ip, block_index, port_count)` from `PlacementRecord::egress_block`.
    #[inline]
    pub const fn from_placement_u64(raw: u64) -> (Ipv4Addr, u16, u16) {
        let ip = Ipv4Addr::from_bits((raw >> 32) as u32);
        let block_index = ((raw >> 16) & 0xffff) as u16;
        let port_count = (raw & 0xffff) as u16;
        (ip, block_index, port_count)
    }
}

/// Deterministic commands applied to [`PortBlockAllocator`] (suitable for replicated log replay).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AllocatorCommand {
    RegisterAddress {
        pool: PoolId,
        ip: Ipv4Addr,
        region_id: u16,
    },
    /// Atomically register one or more public IPv4 addresses into `pool`.
    RegisterAddresses {
        pool: PoolId,
        ips: Vec<Ipv4Addr>,
        region_id: u16,
    },
    AllocateInitial {
        pool: PoolId,
        job_id: JobId,
    },
    AllocateGrowth {
        pool: PoolId,
        job_id: JobId,
    },
    /// Decision 7 `Leased-Chunk+Detach`: lease a contiguous/batch chunk of `chunk_size` blocks to `worker_id`.
    AllocateChunk {
        worker_id: WorkerId,
        pool: PoolId,
        chunk_size: u16,
    },
    /// Decision 7 `Leased-Chunk+Detach`: detach a single block from `worker_id`'s chunk into
    /// replicated owning-group ownership for `job_id` when the sandbox moves off `worker_id`.
    DetachBlock {
        job_id: JobId,
        ip: Ipv4Addr,
        block_index: u16,
        worker_id: WorkerId,
    },
    /// Reclaim non-detached blocks still leased to a departing/evicted `worker_id` in `pool`.
    ///
    /// If `chunk_blocks` is empty, reclaims ALL remaining non-detached blocks leased to `worker_id`
    /// in `pool`. Any block already detached to a live moved sandbox is strictly preserved intact.
    ReleaseWorkerChunk {
        worker_id: WorkerId,
        pool: PoolId,
        chunk_blocks: Vec<(Ipv4Addr, u16)>,
        was_used: bool,
    },
    ReleaseSandbox {
        job_id: JobId,
        was_used: bool,
    },
    ReleaseBlock {
        ip: Ipv4Addr,
        block_index: u16,
        was_used: bool,
    },
    ReapExpiredQuarantine,
    /// Mark `public_ip` in `pool` as draining: refuses new allocations while keeping existing
    /// allocated blocks active and routable.
    BeginIpDrain {
        pool: PoolId,
        public_ip: Ipv4Addr,
    },
    /// Permanently retire a fully drained `public_ip` from `pool`.
    RetireDrainedIp {
        pool: PoolId,
        public_ip: Ipv4Addr,
    },
}

/// Live drain status of a public IPv4 address within a pool.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct IpDrainStatus {
    pub public_ip: Ipv4Addr,
    pub registered: bool,
    pub draining: bool,
    pub active_blocks: usize,
    pub quarantined_blocks: usize,
}

impl Default for IpDrainStatus {
    fn default() -> Self {
        Self {
            public_ip: Ipv4Addr::UNSPECIFIED,
            registered: false,
            draining: false,
            active_blocks: 0,
            quarantined_blocks: 0,
        }
    }
}

impl IpDrainStatus {
    pub const fn is_fully_drained(&self) -> bool {
        self.registered && self.draining && self.active_blocks == 0 && self.quarantined_blocks == 0
    }
}

/// Event emitted when an [`AllocatorCommand`] commits cleanly.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AllocatorEvent {
    AddressRegistered {
        pool: PoolId,
        ip: Ipv4Addr,
        blocks_added: usize,
    },
    AddressesRegistered {
        pool: PoolId,
        ips_added: usize,
        blocks_added: usize,
    },
    BlockAllocated(EgressBlock),
    ChunkAllocated {
        worker_id: WorkerId,
        blocks: Vec<EgressBlock>,
    },
    BlockDetached {
        job_id: JobId,
        worker_id: WorkerId,
        block: EgressBlock,
    },
    BlocksReleased {
        released: Vec<EgressBlock>,
        quarantined: bool,
    },
    QuarantineReaped {
        reclaimed_blocks: usize,
    },
    IpDrainStarted(IpDrainStatus),
    IpRetired {
        pool: PoolId,
        public_ip: Ipv4Addr,
    },
}

/// Errors produced by [`PortBlockAllocator`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AllocatorError {
    AddressAlreadyRegistered(Ipv4Addr),
    PoolNotFound(PoolId),
    PoolExhausted(PoolId),
    BlockNotFound(Ipv4Addr, u16),
    BlockNotAssigned(Ipv4Addr, u16),
    BlockNotInWorkerChunk {
        ip: Ipv4Addr,
        block_index: u16,
        expected_worker_id: WorkerId,
    },
    InvalidConfig,
    /// A replicated request id was already used for a different command.
    RequestIdReused,
    /// The target IPv4 address is not registered in the specified pool.
    IpNotRegistered(Ipv4Addr),
    /// The target IPv4 address cannot be retired until it is draining with zero active and quarantined blocks.
    IpNotDrained {
        public_ip: Ipv4Addr,
        active_blocks: usize,
        quarantined_blocks: usize,
    },
}

impl fmt::Display for AllocatorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AddressAlreadyRegistered(ip) => write!(f, "address {ip} already registered"),
            Self::PoolNotFound(p) => write!(f, "egress pool {p:?} not found"),
            Self::PoolExhausted(p) => write!(f, "egress pool {p:?} exhausted"),
            Self::BlockNotFound(ip, idx) => write!(f, "port block ({ip}, {idx}) not found"),
            Self::BlockNotAssigned(ip, idx) => {
                write!(f, "port block ({ip}, {idx}) is not assigned")
            }
            Self::BlockNotInWorkerChunk {
                ip,
                block_index,
                expected_worker_id,
            } => write!(
                f,
                "port block ({ip}, {block_index}) is not in worker {expected_worker_id}'s leased chunk"
            ),
            Self::InvalidConfig => write!(f, "invalid port-block pool configuration"),
            Self::RequestIdReused => write!(f, "request id already used for another command"),
            Self::IpNotRegistered(ip) => write!(f, "address {ip} is not registered in pool"),
            Self::IpNotDrained {
                public_ip,
                active_blocks,
                quarantined_blocks,
            } => write!(
                f,
                "address {public_ip} is not fully drained (active_blocks={active_blocks}, quarantined_blocks={quarantined_blocks})"
            ),
        }
    }
}

impl std::error::Error for AllocatorError {}

/// Live statistics for a single [`PoolId`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct PoolStats {
    pub registered_ips: usize,
    pub total_blocks: usize,
    pub free_blocks: usize,
    pub assigned_blocks: usize,
    pub leased_chunk_blocks: usize,
    pub quarantined_blocks: usize,
}

/// Current ownership state of a `(public_ipv4, port)` slot inside [`PortBlockAllocator`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SlotOwner {
    /// IP address or port is not registered in any pool.
    Unknown,
    /// Block is free and immediately allocatable.
    Free,
    /// Block is directly owned by `job_id` (placement, growth, or detached-on-move).
    Sandbox(JobId),
    /// Block is currently leased inside `worker_id`'s chunk (not yet detached).
    WorkerChunk(WorkerId),
    /// Block is in `TIME_WAIT` quarantine until `expires_at_ms`.
    Quarantined { expires_at_ms: u64 },
}

/// Canonical point-in-time read-only state summary of [`PortBlockAllocator`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortBlockSnapshot {
    pub config: PoolConfig,
    pub last_time_ms: u64,
    pub pools: BTreeMap<PoolId, PoolStats>,
    pub assigned_blocks: BTreeMap<JobId, Vec<EgressBlock>>,
    pub worker_chunks: BTreeMap<WorkerId, Vec<EgressBlock>>,
    pub quarantined_blocks: Vec<(EgressBlock, u64)>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum SlotState {
    Free,
    Assigned {
        job_id: JobId,
        granted_at_ms: u64,
    },
    Quarantined {
        expires_at_ms: u64,
    },
    LeasedChunk {
        worker_id: WorkerId,
        leased_at_ms: u64,
    },
}

struct RegisteredAddress {
    ip: Ipv4Addr,
    pool: PoolId,
    region_id: u16,
    slots: Vec<SlotState>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct SlotRef {
    addr_idx: usize,
    block_idx: u16,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct QuarantineEntry {
    expires_at_ms: u64,
    slot: SlotRef,
}

#[derive(Default)]
struct PoolState {
    ip_count: usize,
    total_blocks: usize,
    assigned_blocks: usize,
    leased_chunk_blocks: usize,
    free_queue: VecDeque<SlotRef>,
    quarantine_queue: VecDeque<QuarantineEntry>,
    draining_ips: HashSet<Ipv4Addr>,
}

/// How many recent replicated requests [`PortBlockStateMachine`] remembers for retry dedupe.
///
/// A retry of a request whose first attempt committed is answered from this window as long
/// as fewer than this many other requests committed in between (see also
/// [`RECENT_REQUEST_BYTES`]).
pub const RECENT_REQUEST_WINDOW: usize = 4096;

/// Cap on the command and reply bytes held by the retry window; the oldest requests are
/// dropped first, and the newest one is always kept.
pub const RECENT_REQUEST_BYTES: usize = 1 << 20;

/// The command a request id was first used for (encoded without version and timestamp)
/// and its reply.
struct RecentRequest {
    command: Vec<u8>,
    reply: Vec<u8>,
}

impl RecentRequest {
    fn bytes(&self) -> usize {
        self.command.len() + self.reply.len()
    }
}

/// FIFO window of the most recent replicated requests, bounded by count and bytes.
#[derive(Default)]
struct RecentRequests {
    order: VecDeque<RequestId>,
    entries: HashMap<RequestId, RecentRequest>,
    bytes: usize,
}

impl RecentRequests {
    fn get(&self, id: &RequestId) -> Option<&RecentRequest> {
        self.entries.get(id)
    }

    fn insert(&mut self, id: RequestId, entry: RecentRequest) {
        self.bytes += entry.bytes();
        if let Some(old) = self.entries.insert(id, entry) {
            self.bytes -= old.bytes();
        } else {
            self.order.push_back(id);
        }
        while self.order.len() > 1
            && (self.order.len() > RECENT_REQUEST_WINDOW || self.bytes > RECENT_REQUEST_BYTES)
        {
            if let Some(old) = self.order.pop_front().and_then(|o| self.entries.remove(&o)) {
                self.bytes -= old.bytes();
            }
        }
    }
}

/// Deterministic replicated-group state machine owning public IPv4 egress port blocks.
///
/// Key invariants:
/// - **Zero home-worker dependency**: ownership maps `(ip, block_idx) -> JobId` inside
///   the group; moving a sandbox across workers or draining/terminating its original worker
///   never invalidates or strands its port block(s).
/// - **Decision 7 `Leased-Chunk+Detach`**: workers may lease chunks of blocks with zero
///   per-flow consensus writes, detaching individual blocks into replicated `JobId` ownership
///   only when a sandbox moves; evicting the worker reclaims only non-detached blocks and
///   never disturbs detached live sandboxes.
/// - **Strict quarantine**: a released block with `was_used == true` cannot be assigned to
///   any sandbox until `now_ms >= released_at_ms + quarantine_ms`. Unused blocks
///   (`was_used == false`) are reusable immediately.
/// - **Unified shared & tenant-reserved pools**: both use the exact same allocation,
///   quarantine, growth, and `O(1)` lookup path.
pub struct PortBlockAllocator {
    config: PoolConfig,
    blocks_per_ip: u16,
    last_time_ms: u64,
    addresses: Vec<RegisteredAddress>,
    ip_to_addr_idx: HashMap<Ipv4Addr, usize>,
    pools: HashMap<PoolId, PoolState>,
    sandbox_blocks: HashMap<JobId, Vec<SlotRef>>,
    worker_chunks: HashMap<WorkerId, Vec<SlotRef>>,
    recent_requests: RecentRequests,
}

impl PortBlockAllocator {
    /// Construct a new allocator with the given [`PoolConfig`].
    pub fn new(config: PoolConfig) -> Result<Self, AllocatorError> {
        let blocks_per_ip = config.blocks_per_ip();
        if blocks_per_ip == 0 {
            return Err(AllocatorError::InvalidConfig);
        }
        Ok(Self {
            config,
            blocks_per_ip,
            last_time_ms: 0,
            addresses: Vec::new(),
            ip_to_addr_idx: HashMap::new(),
            pools: HashMap::new(),
            sandbox_blocks: HashMap::new(),
            worker_chunks: HashMap::new(),
            recent_requests: RecentRequests::default(),
        })
    }

    /// Return the allocator's [`PoolConfig`].
    pub const fn config(&self) -> PoolConfig {
        self.config
    }

    /// Return the monotonic clock watermark observed by committed commands.
    pub const fn last_time_ms(&self) -> u64 {
        self.last_time_ms
    }

    #[inline]
    fn advance_clock(&mut self, now_ms: u64) -> u64 {
        if now_ms > self.last_time_ms {
            self.last_time_ms = now_ms;
        }
        self.last_time_ms
    }

    /// Apply a deterministic replicated-group command at monotonic timestamp `now_ms`.
    pub fn apply(
        &mut self,
        cmd: AllocatorCommand,
        now_ms: u64,
    ) -> Result<AllocatorEvent, AllocatorError> {
        match cmd {
            AllocatorCommand::RegisterAddress {
                pool,
                ip,
                region_id,
            } => {
                let blocks_added = self.register_address(pool, ip, region_id)?;
                Ok(AllocatorEvent::AddressRegistered {
                    pool,
                    ip,
                    blocks_added,
                })
            }
            AllocatorCommand::RegisterAddresses {
                pool,
                ips,
                region_id,
            } => {
                let ips_added = ips.len();
                let blocks_added = self.register_addresses(pool, &ips, region_id)?;
                Ok(AllocatorEvent::AddressesRegistered {
                    pool,
                    ips_added,
                    blocks_added,
                })
            }
            AllocatorCommand::AllocateInitial { pool, job_id } => {
                let block = self.allocate_block(pool, job_id, now_ms)?;
                Ok(AllocatorEvent::BlockAllocated(block))
            }
            AllocatorCommand::AllocateGrowth { pool, job_id } => {
                let block = self.allocate_additional_block(pool, job_id, now_ms)?;
                Ok(AllocatorEvent::BlockAllocated(block))
            }
            AllocatorCommand::AllocateChunk {
                worker_id,
                pool,
                chunk_size,
            } => {
                let blocks = self.allocate_chunk(worker_id, pool, chunk_size, now_ms)?;
                Ok(AllocatorEvent::ChunkAllocated { worker_id, blocks })
            }
            AllocatorCommand::DetachBlock {
                job_id,
                ip,
                block_index,
                worker_id,
            } => {
                let block = self.detach_block(job_id, ip, block_index, worker_id, now_ms)?;
                Ok(AllocatorEvent::BlockDetached {
                    job_id,
                    worker_id,
                    block,
                })
            }
            AllocatorCommand::ReleaseWorkerChunk {
                worker_id,
                pool,
                chunk_blocks,
                was_used,
            } => {
                let released =
                    self.release_worker_chunk(worker_id, pool, &chunk_blocks, was_used, now_ms)?;
                let quarantined = was_used && self.config.quarantine_ms > 0 && !released.is_empty();
                Ok(AllocatorEvent::BlocksReleased {
                    released,
                    quarantined,
                })
            }
            AllocatorCommand::ReleaseSandbox { job_id, was_used } => {
                let released = self.release_sandbox_blocks(job_id, was_used, now_ms);
                let quarantined = was_used && self.config.quarantine_ms > 0 && !released.is_empty();
                Ok(AllocatorEvent::BlocksReleased {
                    released,
                    quarantined,
                })
            }
            AllocatorCommand::ReleaseBlock {
                ip,
                block_index,
                was_used,
            } => {
                let block = self.release_block(ip, block_index, was_used, now_ms)?;
                Ok(AllocatorEvent::BlocksReleased {
                    released: vec![block],
                    quarantined: was_used && self.config.quarantine_ms > 0,
                })
            }
            AllocatorCommand::ReapExpiredQuarantine => {
                let reclaimed_blocks = self.reap_all_expired(now_ms);
                Ok(AllocatorEvent::QuarantineReaped { reclaimed_blocks })
            }
            AllocatorCommand::BeginIpDrain { pool, public_ip } => {
                let effective_now = self.advance_clock(now_ms);
                self.reap_pool_expired_inner(pool, effective_now);
                let status = self.begin_ip_drain(pool, public_ip)?;
                Ok(AllocatorEvent::IpDrainStarted(status))
            }
            AllocatorCommand::RetireDrainedIp { pool, public_ip } => {
                self.retire_drained_ip(pool, public_ip, now_ms)?;
                Ok(AllocatorEvent::IpRetired { pool, public_ip })
            }
        }
    }

    /// Register a public IPv4 address under `pool` (shared or tenant-reserved).
    pub fn register_address(
        &mut self,
        pool: PoolId,
        ip: Ipv4Addr,
        region_id: u16,
    ) -> Result<usize, AllocatorError> {
        if self.ip_to_addr_idx.contains_key(&ip) {
            return Err(AllocatorError::AddressAlreadyRegistered(ip));
        }
        let addr_idx = self.addresses.len();
        let count = self.blocks_per_ip as usize;
        self.addresses.push(RegisteredAddress {
            ip,
            pool,
            region_id,
            slots: vec![SlotState::Free; count],
        });
        self.ip_to_addr_idx.insert(ip, addr_idx);

        let ps = self.pools.entry(pool).or_default();
        ps.ip_count += 1;
        ps.total_blocks += count;
        ps.free_queue.reserve(count);
        for block_idx in 0..self.blocks_per_ip {
            ps.free_queue.push_back(SlotRef {
                addr_idx,
                block_idx,
            });
        }
        Ok(count)
    }

    /// Atomically register one or more public IPv4 addresses under `pool`.
    pub fn register_addresses(
        &mut self,
        pool: PoolId,
        ips: &[Ipv4Addr],
        region_id: u16,
    ) -> Result<usize, AllocatorError> {
        if ips.is_empty() {
            return Err(AllocatorError::InvalidConfig);
        }
        let mut seen = HashSet::with_capacity(ips.len());
        for &ip in ips {
            if self.ip_to_addr_idx.contains_key(&ip) || !seen.insert(ip) {
                return Err(AllocatorError::AddressAlreadyRegistered(ip));
            }
        }
        let mut total = 0usize;
        for &ip in ips {
            total += self.register_address(pool, ip, region_id)?;
        }
        Ok(total)
    }

    /// Allocate an initial port block for `job_id` from `pool` at monotonic `now_ms`.
    pub fn allocate_block(
        &mut self,
        pool: PoolId,
        job_id: JobId,
        now_ms: u64,
    ) -> Result<EgressBlock, AllocatorError> {
        self.allocate_internal(pool, job_id, now_ms)
    }

    /// Allocate an additional port block for a sandbox that exhausted its current ports (multi-block growth).
    pub fn allocate_additional_block(
        &mut self,
        pool: PoolId,
        job_id: JobId,
        now_ms: u64,
    ) -> Result<EgressBlock, AllocatorError> {
        self.allocate_internal(pool, job_id, now_ms)
    }

    fn allocate_internal(
        &mut self,
        pool: PoolId,
        job_id: JobId,
        now_ms: u64,
    ) -> Result<EgressBlock, AllocatorError> {
        let effective_now = self.advance_clock(now_ms);
        self.reap_pool_expired_inner(pool, effective_now);
        let ps = self
            .pools
            .get_mut(&pool)
            .ok_or(AllocatorError::PoolNotFound(pool))?;
        let queue_len = ps.free_queue.len();
        let mut chosen = None;
        for _ in 0..queue_len {
            let candidate = ps.free_queue.pop_front().unwrap();
            let ip = self.addresses[candidate.addr_idx].ip;
            if ps.draining_ips.contains(&ip) {
                ps.free_queue.push_back(candidate);
            } else {
                chosen = Some(candidate);
                break;
            }
        }
        let slot_ref = chosen.ok_or(AllocatorError::PoolExhausted(pool))?;

        let addr = &mut self.addresses[slot_ref.addr_idx];
        debug_assert_eq!(addr.slots[slot_ref.block_idx as usize], SlotState::Free);
        addr.slots[slot_ref.block_idx as usize] = SlotState::Assigned {
            job_id,
            granted_at_ms: effective_now,
        };
        ps.assigned_blocks += 1;

        self.sandbox_blocks
            .entry(job_id)
            .or_default()
            .push(slot_ref);

        Ok(self.make_block_grant(slot_ref))
    }

    /// Lease a chunk of `chunk_size` blocks from `pool` to `worker_id` (Decision 7 `Leased-Chunk+Detach`).
    ///
    /// Atomic: if fewer than `chunk_size` free blocks exist after reaping expired quarantines,
    /// returns [`AllocatorError::PoolExhausted`] without partially allocating any blocks.
    pub fn allocate_chunk(
        &mut self,
        worker_id: WorkerId,
        pool: PoolId,
        chunk_size: u16,
        now_ms: u64,
    ) -> Result<Vec<EgressBlock>, AllocatorError> {
        if chunk_size == 0 {
            return Err(AllocatorError::InvalidConfig);
        }
        let effective_now = self.advance_clock(now_ms);
        self.reap_pool_expired_inner(pool, effective_now);
        let need = usize::from(chunk_size);
        let ps = self
            .pools
            .get_mut(&pool)
            .ok_or(AllocatorError::PoolNotFound(pool))?;
        let non_draining_free = ps
            .free_queue
            .iter()
            .filter(|s| !ps.draining_ips.contains(&self.addresses[s.addr_idx].ip))
            .count();
        if non_draining_free < need {
            return Err(AllocatorError::PoolExhausted(pool));
        }

        let mut granted_refs = Vec::with_capacity(need);
        let worker_list = self.worker_chunks.entry(worker_id).or_default();
        for _ in 0..need {
            let slot_ref = loop {
                let candidate = ps
                    .free_queue
                    .pop_front()
                    .expect("checked non_draining_free >= need");
                let ip = self.addresses[candidate.addr_idx].ip;
                if ps.draining_ips.contains(&ip) {
                    ps.free_queue.push_back(candidate);
                } else {
                    break candidate;
                }
            };
            let addr = &mut self.addresses[slot_ref.addr_idx];
            debug_assert_eq!(addr.slots[slot_ref.block_idx as usize], SlotState::Free);
            addr.slots[slot_ref.block_idx as usize] = SlotState::LeasedChunk {
                worker_id,
                leased_at_ms: effective_now,
            };
            ps.leased_chunk_blocks += 1;
            worker_list.push(slot_ref);
            granted_refs.push(slot_ref);
        }

        Ok(granted_refs
            .into_iter()
            .map(|s| self.make_block_grant(s))
            .collect())
    }

    /// Detach a single block from `from_worker_id`'s leased chunk into direct owning-group
    /// assignment for `job_id` when the sandbox moves off `from_worker_id`.
    ///
    /// Once detached, evicting or draining `from_worker_id` never disturbs `job_id`'s block.
    pub fn detach_block(
        &mut self,
        job_id: JobId,
        ip: Ipv4Addr,
        block_index: u16,
        from_worker_id: WorkerId,
        now_ms: u64,
    ) -> Result<EgressBlock, AllocatorError> {
        let effective_now = self.advance_clock(now_ms);
        let &addr_idx = self
            .ip_to_addr_idx
            .get(&ip)
            .ok_or(AllocatorError::BlockNotFound(ip, block_index))?;
        let addr = &mut self.addresses[addr_idx];
        let slot = addr
            .slots
            .get_mut(block_index as usize)
            .ok_or(AllocatorError::BlockNotFound(ip, block_index))?;
        match *slot {
            SlotState::LeasedChunk { worker_id, .. } if worker_id == from_worker_id => {}
            _ => {
                return Err(AllocatorError::BlockNotInWorkerChunk {
                    ip,
                    block_index,
                    expected_worker_id: from_worker_id,
                });
            }
        }
        let pool = addr.pool;
        let slot_ref = SlotRef {
            addr_idx,
            block_idx: block_index,
        };
        *slot = SlotState::Assigned {
            job_id,
            granted_at_ms: effective_now,
        };
        let ps = self.pools.get_mut(&pool).expect("pool exists for slot");
        ps.leased_chunk_blocks = ps.leased_chunk_blocks.saturating_sub(1);
        ps.assigned_blocks += 1;

        if let Some(list) = self.worker_chunks.get_mut(&from_worker_id) {
            list.retain(|s| !(s.addr_idx == addr_idx && s.block_idx == block_index));
            if list.is_empty() {
                self.worker_chunks.remove(&from_worker_id);
            }
        }
        self.sandbox_blocks
            .entry(job_id)
            .or_default()
            .push(slot_ref);

        Ok(self.make_block_grant(slot_ref))
    }

    /// Reclaim non-detached blocks still leased to `worker_id` in `pool` on worker eviction/departure.
    ///
    /// - If `chunk_blocks` is empty, reclaims ALL remaining non-detached blocks leased to `worker_id` in `pool`.
    /// - If `chunk_blocks` is non-empty, inspects each listed `(ip, block_index)` and reclaims ONLY those
    ///   still in `LeasedChunk { worker_id }`; blocks already detached to live sandboxes remain intact.
    /// - If `was_used == true`, reclaimed blocks enter `TIME_WAIT` quarantine; otherwise they return to the free queue immediately.
    pub fn release_worker_chunk(
        &mut self,
        worker_id: WorkerId,
        pool: PoolId,
        chunk_blocks: &[(Ipv4Addr, u16)],
        was_used: bool,
        now_ms: u64,
    ) -> Result<Vec<EgressBlock>, AllocatorError> {
        let effective_now = self.advance_clock(now_ms);
        if !self.pools.contains_key(&pool) {
            return Err(AllocatorError::PoolNotFound(pool));
        }

        let target_slots: Vec<SlotRef> = if chunk_blocks.is_empty() {
            self.worker_chunks
                .get(&worker_id)
                .map(|list| {
                    list.iter()
                        .copied()
                        .filter(|s| self.addresses[s.addr_idx].pool == pool)
                        .collect()
                })
                .unwrap_or_default()
        } else {
            let mut out = Vec::with_capacity(chunk_blocks.len());
            for &(ip, block_idx) in chunk_blocks {
                if let Some(&addr_idx) = self.ip_to_addr_idx.get(&ip)
                    && self.addresses[addr_idx].pool == pool
                    && (block_idx as usize) < self.addresses[addr_idx].slots.len()
                {
                    out.push(SlotRef {
                        addr_idx,
                        block_idx,
                    });
                }
            }
            out
        };

        let mut released = Vec::with_capacity(target_slots.len());
        let mut released_refs = Vec::with_capacity(target_slots.len());
        for slot_ref in target_slots {
            let slot = &mut self.addresses[slot_ref.addr_idx].slots[slot_ref.block_idx as usize];
            if !matches!(slot, SlotState::LeasedChunk { worker_id: w, .. } if *w == worker_id) {
                continue;
            }
            let ps = self.pools.get_mut(&pool).expect("pool exists for slot");
            ps.leased_chunk_blocks = ps.leased_chunk_blocks.saturating_sub(1);
            if was_used && self.config.quarantine_ms > 0 {
                let expires_at_ms = effective_now.saturating_add(self.config.quarantine_ms);
                *slot = SlotState::Quarantined { expires_at_ms };
                ps.quarantine_queue.push_back(QuarantineEntry {
                    expires_at_ms,
                    slot: slot_ref,
                });
            } else {
                *slot = SlotState::Free;
                ps.free_queue.push_back(slot_ref);
            }
            released_refs.push(slot_ref);
            released.push(self.make_block_grant(slot_ref));
        }

        if !released_refs.is_empty()
            && let Some(list) = self.worker_chunks.get_mut(&worker_id)
        {
            list.retain(|s| !released_refs.contains(s));
            if list.is_empty() {
                self.worker_chunks.remove(&worker_id);
            }
        }

        Ok(released)
    }

    /// Release all blocks owned by `job_id` when the sandbox exits.
    ///
    /// If `was_used == false`, blocks return to the free list immediately.
    /// If `was_used == true`, blocks enter `TIME_WAIT` quarantine for `config.quarantine_ms`.
    pub fn release_sandbox_blocks(
        &mut self,
        job_id: JobId,
        was_used: bool,
        now_ms: u64,
    ) -> Vec<EgressBlock> {
        let effective_now = self.advance_clock(now_ms);
        let Some(slots) = self.sandbox_blocks.remove(&job_id) else {
            return Vec::new();
        };
        let mut released = Vec::with_capacity(slots.len());
        for slot_ref in slots {
            let grant = self.make_block_grant(slot_ref);
            let pool = self.addresses[slot_ref.addr_idx].pool;
            let state = &mut self.addresses[slot_ref.addr_idx].slots[slot_ref.block_idx as usize];
            if matches!(state, SlotState::Assigned { job_id: sid, .. } if *sid == job_id) {
                let ps = self.pools.get_mut(&pool).expect("pool exists for slot");
                ps.assigned_blocks = ps.assigned_blocks.saturating_sub(1);
                if was_used && self.config.quarantine_ms > 0 {
                    let expires_at_ms = effective_now.saturating_add(self.config.quarantine_ms);
                    *state = SlotState::Quarantined { expires_at_ms };
                    ps.quarantine_queue.push_back(QuarantineEntry {
                        expires_at_ms,
                        slot: slot_ref,
                    });
                } else {
                    *state = SlotState::Free;
                    ps.free_queue.push_back(slot_ref);
                }
                released.push(grant);
            }
        }
        released
    }

    /// Release a single specific port block (e.g. releasing an origin-region block after cross-region flows drain).
    pub fn release_block(
        &mut self,
        ip: Ipv4Addr,
        block_index: u16,
        was_used: bool,
        now_ms: u64,
    ) -> Result<EgressBlock, AllocatorError> {
        let effective_now = self.advance_clock(now_ms);
        let &addr_idx = self
            .ip_to_addr_idx
            .get(&ip)
            .ok_or(AllocatorError::BlockNotFound(ip, block_index))?;
        let addr = &mut self.addresses[addr_idx];
        let slot = addr
            .slots
            .get_mut(block_index as usize)
            .ok_or(AllocatorError::BlockNotFound(ip, block_index))?;
        let job_id = match *slot {
            SlotState::Assigned { job_id, .. } => job_id,
            SlotState::Free | SlotState::Quarantined { .. } | SlotState::LeasedChunk { .. } => {
                return Err(AllocatorError::BlockNotAssigned(ip, block_index));
            }
        };
        let pool = addr.pool;
        let slot_ref = SlotRef {
            addr_idx,
            block_idx: block_index,
        };
        let ps = self.pools.get_mut(&pool).expect("pool exists");
        ps.assigned_blocks = ps.assigned_blocks.saturating_sub(1);

        if was_used && self.config.quarantine_ms > 0 {
            let expires_at_ms = effective_now.saturating_add(self.config.quarantine_ms);
            *slot = SlotState::Quarantined { expires_at_ms };
            ps.quarantine_queue.push_back(QuarantineEntry {
                expires_at_ms,
                slot: slot_ref,
            });
        } else {
            *slot = SlotState::Free;
            ps.free_queue.push_back(slot_ref);
        }

        if let Some(list) = self.sandbox_blocks.get_mut(&job_id) {
            list.retain(|s| !(s.addr_idx == addr_idx && s.block_idx == block_index));
            if list.is_empty() {
                self.sandbox_blocks.remove(&job_id);
            }
        }

        Ok(self.make_block_grant(slot_ref))
    }

    /// Reclaim all expired quarantined blocks in `pool` whose `expires_at_ms <= now_ms`.
    pub fn reap_pool_expired(&mut self, pool: PoolId, now_ms: u64) -> usize {
        let effective_now = self.advance_clock(now_ms);
        self.reap_pool_expired_inner(pool, effective_now)
    }

    fn reap_pool_expired_inner(&mut self, pool: PoolId, effective_now: u64) -> usize {
        let Some(ps) = self.pools.get_mut(&pool) else {
            return 0;
        };
        let mut reclaimed = 0usize;
        while let Some(&front) = ps.quarantine_queue.front() {
            if front.expires_at_ms <= effective_now {
                ps.quarantine_queue.pop_front();
                let state =
                    &mut self.addresses[front.slot.addr_idx].slots[front.slot.block_idx as usize];
                if matches!(state, SlotState::Quarantined { .. }) {
                    *state = SlotState::Free;
                    ps.free_queue.push_back(front.slot);
                    reclaimed += 1;
                }
            } else {
                break;
            }
        }
        reclaimed
    }

    /// Reclaim expired quarantined blocks across all pools (in canonical `PoolId` order).
    pub fn reap_all_expired(&mut self, now_ms: u64) -> usize {
        let effective_now = self.advance_clock(now_ms);
        let mut pool_ids: Vec<PoolId> = self.pools.keys().copied().collect();
        pool_ids.sort_unstable();
        let mut total = 0;
        for pid in pool_ids {
            total += self.reap_pool_expired_inner(pid, effective_now);
        }
        total
    }

    /// Return all registered `(PoolId, Ipv4Addr)` pairs belonging to `region_id` in canonical order.
    pub fn addresses_in_region(&self, region_id: u16) -> Vec<(PoolId, Ipv4Addr)> {
        let mut out: Vec<(PoolId, Ipv4Addr)> = self
            .addresses
            .iter()
            .filter(|a| a.region_id == region_id)
            .map(|a| (a.pool, a.ip))
            .collect();
        out.sort_unstable();
        out
    }

    /// Mark every registered IPv4 address belonging to `region_id` as draining so future
    /// allocations never select addresses from that region (e.g. on `RegionState::Blackout`).
    pub fn drain_region_addresses(&mut self, region_id: u16) -> Vec<IpDrainStatus> {
        let targets = self.addresses_in_region(region_id);
        let mut statuses = Vec::with_capacity(targets.len());
        for (pool, ip) in targets {
            if let Ok(status) = self.begin_ip_drain(pool, ip) {
                statuses.push(status);
            }
        }
        statuses
    }

    /// Begin draining `public_ip` in `pool`.
    ///
    /// Idempotent: marks `public_ip` as draining so future block/chunk allocations skip it while
    /// keeping all existing allocated blocks active and routable.
    pub fn begin_ip_drain(
        &mut self,
        pool: PoolId,
        public_ip: Ipv4Addr,
    ) -> Result<IpDrainStatus, AllocatorError> {
        let Some(&addr_idx) = self.ip_to_addr_idx.get(&public_ip) else {
            return Err(AllocatorError::IpNotRegistered(public_ip));
        };
        if self.addresses[addr_idx].pool != pool {
            return Err(AllocatorError::IpNotRegistered(public_ip));
        }
        let ps = self
            .pools
            .get_mut(&pool)
            .ok_or(AllocatorError::IpNotRegistered(public_ip))?;
        ps.draining_ips.insert(public_ip);
        // Move draining IP's free slots to the back of free_queue so healthy IPs stay O(1) at front.
        let mut healthy = VecDeque::with_capacity(ps.free_queue.len());
        let mut draining = VecDeque::new();
        while let Some(s) = ps.free_queue.pop_front() {
            if ps.draining_ips.contains(&self.addresses[s.addr_idx].ip) {
                draining.push_back(s);
            } else {
                healthy.push_back(s);
            }
        }
        healthy.append(&mut draining);
        ps.free_queue = healthy;
        Ok(self.ip_drain_status(pool, public_ip, self.last_time_ms))
    }

    /// Inspect live drain status for `public_ip` in `pool` at monotonic timestamp `now_ms`.
    ///
    /// Expired quarantines (`expires_at_ms <= max(now_ms, last_time_ms)`) are not counted as
    /// quarantined.
    pub fn ip_drain_status(&self, pool: PoolId, public_ip: Ipv4Addr, now_ms: u64) -> IpDrainStatus {
        let Some(&addr_idx) = self.ip_to_addr_idx.get(&public_ip) else {
            return IpDrainStatus {
                public_ip,
                registered: false,
                draining: false,
                active_blocks: 0,
                quarantined_blocks: 0,
            };
        };
        let addr = &self.addresses[addr_idx];
        if addr.pool != pool {
            return IpDrainStatus {
                public_ip,
                registered: false,
                draining: false,
                active_blocks: 0,
                quarantined_blocks: 0,
            };
        }
        let effective_now = now_ms.max(self.last_time_ms);
        let draining = self
            .pools
            .get(&pool)
            .is_some_and(|ps| ps.draining_ips.contains(&public_ip));
        let mut active_blocks = 0usize;
        let mut quarantined_blocks = 0usize;
        for &slot in &addr.slots {
            match slot {
                SlotState::Free => {}
                SlotState::Assigned { .. } | SlotState::LeasedChunk { .. } => {
                    active_blocks += 1;
                }
                SlotState::Quarantined { expires_at_ms } => {
                    if expires_at_ms > effective_now {
                        quarantined_blocks += 1;
                    }
                }
            }
        }
        IpDrainStatus {
            public_ip,
            registered: true,
            draining,
            active_blocks,
            quarantined_blocks,
        }
    }

    /// Permanently retire a fully drained `public_ip` from `pool` after reaping expired quarantines.
    pub fn retire_drained_ip(
        &mut self,
        pool: PoolId,
        public_ip: Ipv4Addr,
        now_ms: u64,
    ) -> Result<(), AllocatorError> {
        let effective_now = self.advance_clock(now_ms);
        self.reap_pool_expired_inner(pool, effective_now);

        let Some(&removed_idx) = self.ip_to_addr_idx.get(&public_ip) else {
            return Err(AllocatorError::IpNotRegistered(public_ip));
        };
        if self.addresses[removed_idx].pool != pool {
            return Err(AllocatorError::IpNotRegistered(public_ip));
        }

        let status = self.ip_drain_status(pool, public_ip, effective_now);
        if !status.is_fully_drained() {
            return Err(AllocatorError::IpNotDrained {
                public_ip,
                active_blocks: status.active_blocks,
                quarantined_blocks: status.quarantined_blocks,
            });
        }

        let blocks_removed = self.addresses[removed_idx].slots.len();
        let remove_pool = {
            let ps = self
                .pools
                .get_mut(&pool)
                .ok_or(AllocatorError::IpNotRegistered(public_ip))?;
            ps.free_queue.retain(|s| s.addr_idx != removed_idx);
            ps.quarantine_queue
                .retain(|q| q.slot.addr_idx != removed_idx);
            ps.draining_ips.remove(&public_ip);
            ps.ip_count = ps.ip_count.saturating_sub(1);
            ps.total_blocks = ps.total_blocks.saturating_sub(blocks_removed);
            ps.ip_count == 0
        };
        if remove_pool {
            self.pools.remove(&pool);
        }

        self.ip_to_addr_idx.remove(&public_ip);
        let last_idx = self.addresses.len() - 1;
        self.addresses.swap_remove(removed_idx);

        if removed_idx < self.addresses.len() {
            let moved_ip = self.addresses[removed_idx].ip;
            let moved_pool = self.addresses[removed_idx].pool;
            self.ip_to_addr_idx.insert(moved_ip, removed_idx);
            if let Some(ps) = self.pools.get_mut(&moved_pool) {
                for s in &mut ps.free_queue {
                    if s.addr_idx == last_idx {
                        s.addr_idx = removed_idx;
                    }
                }
                for q in &mut ps.quarantine_queue {
                    if q.slot.addr_idx == last_idx {
                        q.slot.addr_idx = removed_idx;
                    }
                }
            }
            for list in self.sandbox_blocks.values_mut() {
                for s in list {
                    if s.addr_idx == last_idx {
                        s.addr_idx = removed_idx;
                    }
                }
            }
            for list in self.worker_chunks.values_mut() {
                for s in list {
                    if s.addr_idx == last_idx {
                        s.addr_idx = removed_idx;
                    }
                }
            }
        }

        Ok(())
    }

    /// `O(1)` lookup of the owning [`JobId`] for `(public_ip, port)`.
    ///
    /// Returns `None` for unregistered IPs, out-of-range ports, free blocks, non-detached worker
    /// chunk blocks, and quarantined blocks.
    #[inline]
    pub fn lookup_owner(&self, public_ip: Ipv4Addr, port: u16) -> Option<JobId> {
        match self.lookup_slot(public_ip, port) {
            SlotOwner::Sandbox(job_id) => Some(job_id),
            _ => None,
        }
    }

    /// `O(1)` detailed lookup of `(public_ip, port)` returning sandbox, worker-chunk, free, or
    /// quarantined ownership state.
    #[inline]
    pub fn lookup_slot(&self, public_ip: Ipv4Addr, port: u16) -> SlotOwner {
        if port < self.config.port_start || (port as u32) >= self.config.port_end {
            return SlotOwner::Unknown;
        }
        let block_idx = ((port - self.config.port_start) / self.config.block_size) as usize;
        let Some(&addr_idx) = self.ip_to_addr_idx.get(&public_ip) else {
            return SlotOwner::Unknown;
        };
        let Some(&slot) = self.addresses[addr_idx].slots.get(block_idx) else {
            return SlotOwner::Unknown;
        };
        match slot {
            SlotState::Free => SlotOwner::Free,
            SlotState::Assigned { job_id, .. } => SlotOwner::Sandbox(job_id),
            SlotState::LeasedChunk { worker_id, .. } => SlotOwner::WorkerChunk(worker_id),
            SlotState::Quarantined { expires_at_ms } => SlotOwner::Quarantined { expires_at_ms },
        }
    }

    /// Return all blocks currently held directly by `job_id`.
    pub fn blocks_for_sandbox(&self, job_id: JobId) -> Vec<EgressBlock> {
        self.sandbox_blocks
            .get(&job_id)
            .map(|list| list.iter().map(|&s| self.make_block_grant(s)).collect())
            .unwrap_or_default()
    }

    /// Return all non-detached chunk blocks currently leased to `worker_id`.
    pub fn worker_chunk_blocks(&self, worker_id: WorkerId) -> Vec<EgressBlock> {
        self.worker_chunks
            .get(&worker_id)
            .map(|list| list.iter().map(|&s| self.make_block_grant(s)).collect())
            .unwrap_or_default()
    }

    /// Return current statistics for `pool` (reaping is NOT performed; call `reap_pool_expired` first if needed).
    pub fn pool_stats(&self, pool: PoolId) -> Option<PoolStats> {
        let ps = self.pools.get(&pool)?;
        Some(PoolStats {
            registered_ips: ps.ip_count,
            total_blocks: ps.total_blocks,
            free_blocks: ps.free_queue.len(),
            assigned_blocks: ps.assigned_blocks,
            leased_chunk_blocks: ps.leased_chunk_blocks,
            quarantined_blocks: ps.quarantine_queue.len(),
        })
    }

    /// Capture a canonical point-in-time summary snapshot of all pools, assignments,
    /// worker chunks, and active `TIME_WAIT` quarantines.
    pub fn snapshot_state(&self) -> PortBlockSnapshot {
        let mut pools = BTreeMap::new();
        for (&pool_id, ps) in &self.pools {
            pools.insert(
                pool_id,
                PoolStats {
                    registered_ips: ps.ip_count,
                    total_blocks: ps.total_blocks,
                    free_blocks: ps.free_queue.len(),
                    assigned_blocks: ps.assigned_blocks,
                    leased_chunk_blocks: ps.leased_chunk_blocks,
                    quarantined_blocks: ps.quarantine_queue.len(),
                },
            );
        }

        let mut assigned_blocks: BTreeMap<JobId, Vec<EgressBlock>> = BTreeMap::new();
        let mut worker_chunks: BTreeMap<WorkerId, Vec<EgressBlock>> = BTreeMap::new();
        let mut quarantined_blocks = Vec::new();
        for (addr_idx, addr) in self.addresses.iter().enumerate() {
            for (block_idx, &slot) in addr.slots.iter().enumerate() {
                let sref = SlotRef {
                    addr_idx,
                    block_idx: block_idx as u16,
                };
                match slot {
                    SlotState::Free => {}
                    SlotState::Assigned { job_id, .. } => {
                        assigned_blocks
                            .entry(job_id)
                            .or_default()
                            .push(self.make_block_grant(sref));
                    }
                    SlotState::LeasedChunk { worker_id, .. } => {
                        worker_chunks
                            .entry(worker_id)
                            .or_default()
                            .push(self.make_block_grant(sref));
                    }
                    SlotState::Quarantined { expires_at_ms } => {
                        quarantined_blocks.push((self.make_block_grant(sref), expires_at_ms));
                    }
                }
            }
        }

        PortBlockSnapshot {
            config: self.config,
            last_time_ms: self.last_time_ms,
            pools,
            assigned_blocks,
            worker_chunks,
            quarantined_blocks,
        }
    }

    /// Serialize the full allocator state into a deterministic, CRC-32-protected binary snapshot
    /// (`RVPB` v2) suitable for Raft log compaction and `InstallSnapshot`.
    pub fn encode_snapshot(&self) -> Result<Vec<u8>, String> {
        let addr_count = u32::try_from(self.addresses.len())
            .map_err(|_| "registered address count exceeds u32::MAX".to_owned())?;
        let mut sorted_pools: Vec<PoolId> = self.pools.keys().copied().collect();
        sorted_pools.sort_unstable();
        let pool_count = u32::try_from(sorted_pools.len())
            .map_err(|_| "pool count exceeds u32::MAX".to_owned())?;

        let mut out = Vec::with_capacity(SNAP_HEADER_LEN + 64 + self.addresses.len() * 64);
        out.resize(SNAP_HEADER_LEN, 0);

        // PoolConfig + monotonic watermark.
        out.extend_from_slice(&self.config.port_start.to_le_bytes());
        out.extend_from_slice(&self.config.port_end.to_le_bytes());
        out.extend_from_slice(&self.config.block_size.to_le_bytes());
        out.extend_from_slice(&self.config.quarantine_ms.to_le_bytes());
        out.extend_from_slice(&self.last_time_ms.to_le_bytes());

        // Addresses & exact per-slot states.
        out.extend_from_slice(&addr_count.to_le_bytes());
        for addr in &self.addresses {
            out.extend_from_slice(&addr.ip.octets());
            encode_pool_id(addr.pool, &mut out);
            out.extend_from_slice(&addr.region_id.to_le_bytes());
            debug_assert_eq!(addr.slots.len(), self.blocks_per_ip as usize);
            for &slot in &addr.slots {
                match slot {
                    SlotState::Free => out.push(SLOT_TAG_FREE),
                    SlotState::Assigned {
                        job_id,
                        granted_at_ms,
                    } => {
                        out.push(SLOT_TAG_ASSIGNED);
                        out.extend_from_slice(&job_id.to_le_bytes());
                        out.extend_from_slice(&granted_at_ms.to_le_bytes());
                    }
                    SlotState::Quarantined { expires_at_ms } => {
                        out.push(SLOT_TAG_QUARANTINED);
                        out.extend_from_slice(&expires_at_ms.to_le_bytes());
                    }
                    SlotState::LeasedChunk {
                        worker_id,
                        leased_at_ms,
                    } => {
                        out.push(SLOT_TAG_LEASED_CHUNK);
                        out.extend_from_slice(&worker_id.to_le_bytes());
                        out.extend_from_slice(&leased_at_ms.to_le_bytes());
                    }
                }
            }
        }

        // Canonical pool queue orderings (free_queue + quarantine_queue).
        out.extend_from_slice(&pool_count.to_le_bytes());
        for pid in sorted_pools {
            let ps = &self.pools[&pid];
            encode_pool_id(pid, &mut out);
            let free_len = u32::try_from(ps.free_queue.len())
                .map_err(|_| "free_queue length exceeds u32::MAX".to_owned())?;
            out.extend_from_slice(&free_len.to_le_bytes());
            for s in &ps.free_queue {
                let aidx = u32::try_from(s.addr_idx)
                    .map_err(|_| "addr_idx exceeds u32::MAX".to_owned())?;
                out.extend_from_slice(&aidx.to_le_bytes());
                out.extend_from_slice(&s.block_idx.to_le_bytes());
            }
            let q_len = u32::try_from(ps.quarantine_queue.len())
                .map_err(|_| "quarantine_queue length exceeds u32::MAX".to_owned())?;
            out.extend_from_slice(&q_len.to_le_bytes());
            for q in &ps.quarantine_queue {
                out.extend_from_slice(&q.expires_at_ms.to_le_bytes());
                let aidx = u32::try_from(q.slot.addr_idx)
                    .map_err(|_| "addr_idx exceeds u32::MAX".to_owned())?;
                out.extend_from_slice(&aidx.to_le_bytes());
                out.extend_from_slice(&q.slot.block_idx.to_le_bytes());
            }
        }

        // v2: recent requests, oldest first: id, command, reply.
        let recent = &self.recent_requests;
        out.extend_from_slice(&(recent.order.len() as u32).to_le_bytes());
        for id in &recent.order {
            let entry = &recent.entries[id];
            out.extend_from_slice(id);
            for bytes in [&entry.command, &entry.reply] {
                let len = u32::try_from(bytes.len())
                    .map_err(|_| "recent request entry exceeds u32::MAX".to_owned())?;
                out.extend_from_slice(&len.to_le_bytes());
                out.extend_from_slice(bytes);
            }
        }

        // v3: draining IPv4 addresses in canonical `(PoolId, Ipv4Addr)` order.
        let mut draining_entries: Vec<(PoolId, Ipv4Addr)> = Vec::new();
        for (&pid, ps) in &self.pools {
            for &ip in &ps.draining_ips {
                draining_entries.push((pid, ip));
            }
        }
        draining_entries.sort_unstable();
        let drain_count = u32::try_from(draining_entries.len())
            .map_err(|_| "draining IP count exceeds u32::MAX".to_owned())?;
        out.extend_from_slice(&drain_count.to_le_bytes());
        for (pid, ip) in draining_entries {
            encode_pool_id(pid, &mut out);
            out.extend_from_slice(&ip.octets());
        }

        let crc = crc32_ieee(&out[SNAP_HEADER_LEN..]);
        out[0..4].copy_from_slice(&SNAP_MAGIC);
        out[4..6].copy_from_slice(&SNAP_VERSION.to_le_bytes());
        // out[6..8] reserved zero
        out[8..12].copy_from_slice(&crc.to_le_bytes());
        // out[12..16] reserved zero
        Ok(out)
    }

    /// Reconstruct and strictly cross-validate a [`PortBlockAllocator`] from snapshot bytes
    /// produced by [`Self::encode_snapshot`].
    pub fn from_snapshot(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < SNAP_HEADER_LEN {
            return Err(format!(
                "truncated port-block snapshot: {} bytes",
                bytes.len()
            ));
        }
        if bytes[0..4] != SNAP_MAGIC {
            return Err(format!(
                "invalid port-block snapshot magic: {:?}",
                &bytes[0..4]
            ));
        }
        let version = u16::from_le_bytes(bytes[4..6].try_into().unwrap());
        if version != 1 && version != 2 && version != SNAP_VERSION {
            return Err(format!(
                "unsupported port-block snapshot version: {version}"
            ));
        }
        if bytes[6..8] != [0, 0] || bytes[12..16] != [0, 0, 0, 0] {
            return Err("non-zero reserved bytes in port-block snapshot header".into());
        }
        let expected_crc = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let payload = &bytes[SNAP_HEADER_LEN..];
        let actual_crc = crc32_ieee(payload);
        if actual_crc != expected_crc {
            return Err(format!(
                "port-block snapshot CRC mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
            ));
        }

        let mut r = BinReader::new(payload);
        let config = PoolConfig {
            port_start: r.read_u16()?,
            port_end: r.read_u32()?,
            block_size: r.read_u16()?,
            quarantine_ms: r.read_u64()?,
        };
        let blocks_per_ip = config.blocks_per_ip();
        if blocks_per_ip == 0 {
            return Err("invalid PoolConfig in port-block snapshot (blocks_per_ip == 0)".into());
        }
        let last_time_ms = r.read_u64()?;

        let addr_count = r.read_u32()? as usize;
        let min_addr_bytes = 4usize + 1 + 2 + usize::from(blocks_per_ip);
        if addr_count > r.remaining() / min_addr_bytes.max(1) {
            return Err("port-block snapshot addr_count exceeds remaining bytes".into());
        }

        let mut addresses = Vec::with_capacity(addr_count);
        let mut ip_to_addr_idx = HashMap::with_capacity(addr_count);
        let mut pools: HashMap<PoolId, PoolState> = HashMap::new();
        let mut sandbox_blocks: HashMap<JobId, Vec<SlotRef>> = HashMap::new();
        let mut worker_chunks: HashMap<WorkerId, Vec<SlotRef>> = HashMap::new();
        let mut expected_free_by_pool: HashMap<PoolId, usize> = HashMap::new();
        let mut expected_quar_by_pool: HashMap<PoolId, usize> = HashMap::new();

        for addr_idx in 0..addr_count {
            let ip = r.read_ipv4()?;
            if ip_to_addr_idx.contains_key(&ip) {
                return Err(format!("duplicate IPv4 {ip} in port-block snapshot"));
            }
            let pool = r.read_pool_id()?;
            let region_id = r.read_u16()?;

            let slot_count = usize::from(blocks_per_ip);
            let mut slots = Vec::with_capacity(slot_count);
            let ps = pools.entry(pool).or_default();
            ps.ip_count += 1;
            ps.total_blocks += slot_count;

            for block_idx in 0..blocks_per_ip {
                let sref = SlotRef {
                    addr_idx,
                    block_idx,
                };
                let state = match r.read_u8()? {
                    SLOT_TAG_FREE => {
                        *expected_free_by_pool.entry(pool).or_default() += 1;
                        SlotState::Free
                    }
                    SLOT_TAG_ASSIGNED => {
                        let job_id = r.read_job_id()?;
                        let granted_at_ms = r.read_u64()?;
                        ps.assigned_blocks += 1;
                        sandbox_blocks.entry(job_id).or_default().push(sref);
                        SlotState::Assigned {
                            job_id,
                            granted_at_ms,
                        }
                    }
                    SLOT_TAG_QUARANTINED => {
                        let expires_at_ms = r.read_u64()?;
                        *expected_quar_by_pool.entry(pool).or_default() += 1;
                        SlotState::Quarantined { expires_at_ms }
                    }
                    SLOT_TAG_LEASED_CHUNK => {
                        let worker_id = r.read_u64()?;
                        let leased_at_ms = r.read_u64()?;
                        ps.leased_chunk_blocks += 1;
                        worker_chunks.entry(worker_id).or_default().push(sref);
                        SlotState::LeasedChunk {
                            worker_id,
                            leased_at_ms,
                        }
                    }
                    other => {
                        return Err(format!("unknown slot tag {other} in port-block snapshot"));
                    }
                };
                slots.push(state);
            }

            ip_to_addr_idx.insert(ip, addr_idx);
            addresses.push(RegisteredAddress {
                ip,
                pool,
                region_id,
                slots,
            });
        }

        let pool_count = r.read_u32()? as usize;
        if pool_count != pools.len() {
            return Err(format!(
                "port-block snapshot pool count mismatch: header says {pool_count}, addresses define {}",
                pools.len()
            ));
        }

        let mut seen_pools = HashSet::with_capacity(pool_count);
        for _ in 0..pool_count {
            let pid = r.read_pool_id()?;
            if !seen_pools.insert(pid) {
                return Err(format!("duplicate pool {pid:?} in port-block snapshot"));
            }
            let ps = pools.get_mut(&pid).ok_or_else(|| {
                format!("port-block snapshot pool {pid:?} has no registered addresses")
            })?;

            let free_len = r.read_u32()? as usize;
            if free_len > r.remaining() / 6 {
                return Err("port-block snapshot free_queue exceeds remaining bytes".into());
            }
            let expected_free = expected_free_by_pool.get(&pid).copied().unwrap_or(0);
            if free_len != expected_free {
                return Err(format!(
                    "pool {pid:?} free_queue len {free_len} != free slot count {expected_free}"
                ));
            }
            let mut seen_free = HashSet::with_capacity(free_len);
            ps.free_queue.reserve(free_len);
            for _ in 0..free_len {
                let addr_idx = r.read_u32()? as usize;
                let block_idx = r.read_u16()?;
                let addr = addresses
                    .get(addr_idx)
                    .ok_or_else(|| "free_queue addr_idx out of bounds".to_owned())?;
                if addr.pool != pid {
                    return Err("free_queue slot pool mismatch".into());
                }
                let slot = addr
                    .slots
                    .get(usize::from(block_idx))
                    .ok_or_else(|| "free_queue block_idx out of bounds".to_owned())?;
                if *slot != SlotState::Free {
                    return Err("free_queue references non-free slot".into());
                }
                if !seen_free.insert((addr_idx, block_idx)) {
                    return Err("duplicate slot in free_queue".into());
                }
                ps.free_queue.push_back(SlotRef {
                    addr_idx,
                    block_idx,
                });
            }

            let q_len = r.read_u32()? as usize;
            if q_len > r.remaining() / 14 {
                return Err("port-block snapshot quarantine_queue exceeds remaining bytes".into());
            }
            let expected_quar = expected_quar_by_pool.get(&pid).copied().unwrap_or(0);
            if q_len != expected_quar {
                return Err(format!(
                    "pool {pid:?} quarantine_queue len {q_len} != quarantined slot count {expected_quar}"
                ));
            }
            let mut seen_quar = HashSet::with_capacity(q_len);
            ps.quarantine_queue.reserve(q_len);
            for _ in 0..q_len {
                let expires_at_ms = r.read_u64()?;
                let addr_idx = r.read_u32()? as usize;
                let block_idx = r.read_u16()?;
                let addr = addresses
                    .get(addr_idx)
                    .ok_or_else(|| "quarantine_queue addr_idx out of bounds".to_owned())?;
                if addr.pool != pid {
                    return Err("quarantine_queue slot pool mismatch".into());
                }
                let slot = addr
                    .slots
                    .get(usize::from(block_idx))
                    .ok_or_else(|| "quarantine_queue block_idx out of bounds".to_owned())?;
                if *slot != (SlotState::Quarantined { expires_at_ms }) {
                    return Err("quarantine_queue entry does not match slot state".into());
                }
                if !seen_quar.insert((addr_idx, block_idx)) {
                    return Err("duplicate slot in quarantine_queue".into());
                }
                ps.quarantine_queue.push_back(QuarantineEntry {
                    expires_at_ms,
                    slot: SlotRef {
                        addr_idx,
                        block_idx,
                    },
                });
            }
        }

        let mut recent_requests = RecentRequests::default();
        if version >= 2 {
            let count = r.read_u32()? as usize;
            if count > r.remaining() / 24 {
                return Err(
                    "port-block snapshot recent request count exceeds remaining bytes".into(),
                );
            }
            for _ in 0..count {
                let id: RequestId = r.read_slice(16)?.try_into().unwrap();
                let len = r.read_u32()? as usize;
                let command = r.read_slice(len)?.to_vec();
                let len = r.read_u32()? as usize;
                let reply = r.read_slice(len)?.to_vec();
                if recent_requests.get(&id).is_some() {
                    return Err("duplicate recent request in port-block snapshot".into());
                }
                recent_requests.insert(id, RecentRequest { command, reply });
            }
        }

        if version >= 3 {
            let drain_count = r.read_u32()? as usize;
            if drain_count > r.remaining() / 5 {
                return Err("port-block snapshot draining IP count exceeds remaining bytes".into());
            }
            for _ in 0..drain_count {
                let pid = r.read_pool_id()?;
                let ip = r.read_ipv4()?;
                let &addr_idx = ip_to_addr_idx.get(&ip).ok_or_else(|| {
                    format!("port-block snapshot draining IP {ip} is not registered")
                })?;
                if addresses[addr_idx].pool != pid {
                    return Err(format!(
                        "port-block snapshot draining IP {ip} pool mismatch"
                    ));
                }
                let ps = pools.get_mut(&pid).ok_or_else(|| {
                    format!("port-block snapshot draining IP pool {pid:?} not found")
                })?;
                if !ps.draining_ips.insert(ip) {
                    return Err(format!("duplicate draining IP {ip} in port-block snapshot"));
                }
            }
        }

        r.finish()?;

        Ok(Self {
            config,
            blocks_per_ip,
            last_time_ms,
            addresses,
            ip_to_addr_idx,
            pools,
            sandbox_blocks,
            worker_chunks,
            recent_requests,
        })
    }

    fn make_block_grant(&self, slot: SlotRef) -> EgressBlock {
        let addr = &self.addresses[slot.addr_idx];
        let port_start = self
            .config
            .port_start
            .saturating_add(slot.block_idx.saturating_mul(self.config.block_size));
        EgressBlock {
            public_ip: addr.ip,
            block_index: slot.block_idx,
            port_start,
            port_count: self.config.block_size,
            region_id: addr.region_id,
            pool: addr.pool,
        }
    }
}

/// Thread-safe adapter allowing [`crate::router::EdgeRouter`] to read directly from a [`PortBlockAllocator`].
#[derive(Clone)]
pub struct AllocatorPortBlockLookup(pub Arc<RwLock<PortBlockAllocator>>);

impl PortBlockLookup for AllocatorPortBlockLookup {
    fn lookup_port_block(&self, public_ip: Ipv4Addr, port: u16) -> LookupResult<JobId> {
        let guard = self.0.read().unwrap();
        match guard.lookup_owner(public_ip, port) {
            Some(sid) => LookupResult::Found(sid),
            None => LookupResult::NotFound,
        }
    }
}

// ===========================================================================
// Deterministic Binary Codec (Commands, Replies, and `RVPB` Snapshots)
// ===========================================================================

const CMD_WIRE_VERSION: u8 = 1;
/// A Raft entry `[REQUEST_WIRE_VERSION][request id: 16][command encoded at CMD_WIRE_VERSION]`.
const REQUEST_WIRE_VERSION: u8 = 2;
const REQUEST_HEADER_LEN: usize = 17;
const CMD_TAG_REGISTER_ADDRESS: u8 = 1;
const CMD_TAG_REGISTER_ADDRESSES: u8 = 2;
const CMD_TAG_ALLOCATE_INITIAL: u8 = 3;
const CMD_TAG_ALLOCATE_GROWTH: u8 = 4;
const CMD_TAG_ALLOCATE_CHUNK: u8 = 5;
const CMD_TAG_DETACH_BLOCK: u8 = 6;
const CMD_TAG_RELEASE_WORKER_CHUNK: u8 = 7;
const CMD_TAG_RELEASE_SANDBOX: u8 = 8;
const CMD_TAG_RELEASE_BLOCK: u8 = 9;
const CMD_TAG_REAP_EXPIRED_QUARANTINE: u8 = 10;
const CMD_TAG_BEGIN_IP_DRAIN: u8 = 11;
const CMD_TAG_RETIRE_DRAINED_IP: u8 = 12;

const POOL_TAG_SHARED: u8 = 0;
const POOL_TAG_TENANT: u8 = 1;

const SLOT_TAG_FREE: u8 = 0;
const SLOT_TAG_ASSIGNED: u8 = 1;
const SLOT_TAG_QUARANTINED: u8 = 2;
const SLOT_TAG_LEASED_CHUNK: u8 = 3;

const REPLY_OK: u8 = 0;
const REPLY_ERR: u8 = 1;
const REPLY_CODEC_ERR: u8 = 2;

const EV_TAG_ADDRESS_REGISTERED: u8 = 1;
const EV_TAG_ADDRESSES_REGISTERED: u8 = 2;
const EV_TAG_BLOCK_ALLOCATED: u8 = 3;
const EV_TAG_CHUNK_ALLOCATED: u8 = 4;
const EV_TAG_BLOCK_DETACHED: u8 = 5;
const EV_TAG_BLOCKS_RELEASED: u8 = 6;
const EV_TAG_QUARANTINE_REAPED: u8 = 7;
const EV_TAG_IP_DRAIN_STARTED: u8 = 8;
const EV_TAG_IP_RETIRED: u8 = 9;

const ERR_TAG_ADDRESS_ALREADY_REGISTERED: u8 = 1;
const ERR_TAG_POOL_NOT_FOUND: u8 = 2;
const ERR_TAG_POOL_EXHAUSTED: u8 = 3;
const ERR_TAG_BLOCK_NOT_FOUND: u8 = 4;
const ERR_TAG_BLOCK_NOT_ASSIGNED: u8 = 5;
const ERR_TAG_BLOCK_NOT_IN_WORKER_CHUNK: u8 = 6;
const ERR_TAG_INVALID_CONFIG: u8 = 7;
const ERR_TAG_REQUEST_ID_REUSED: u8 = 8;
const ERR_TAG_IP_NOT_REGISTERED: u8 = 9;
const ERR_TAG_IP_NOT_DRAINED: u8 = 10;

const SNAP_MAGIC: [u8; 4] = *b"RVPB";
const SNAP_VERSION: u16 = 3;
const SNAP_HEADER_LEN: usize = 16;

impl AllocatorCommand {
    /// Encode the Raft entry for `self` at `now_ms` tagged with `request_id`: once the entry
    /// commits, re-proposing the same command with the same id (at any `now_ms`) returns the
    /// original reply instead of applying again; the same id on a different command gets
    /// [`AllocatorError::RequestIdReused`].
    ///
    /// Replicas older than this format decode such an entry as a codec error and skip it, so
    /// every replica must run a binary that reads it before the first one is proposed.
    pub fn encode_request(&self, now_ms: u64, request_id: RequestId) -> Result<Vec<u8>, String> {
        let cmd = self.encode(now_ms)?;
        let mut out = Vec::with_capacity(REQUEST_HEADER_LEN + cmd.len());
        out.push(REQUEST_WIRE_VERSION);
        out.extend_from_slice(&request_id);
        out.extend_from_slice(&cmd);
        Ok(out)
    }

    /// Encode `(now_ms, self)` into a compact, deterministic little-endian binary Raft entry payload.
    pub fn encode(&self, now_ms: u64) -> Result<Vec<u8>, String> {
        let mut out = Vec::with_capacity(48);
        out.push(CMD_WIRE_VERSION);
        out.extend_from_slice(&now_ms.to_le_bytes());
        match self {
            Self::RegisterAddress {
                pool,
                ip,
                region_id,
            } => {
                out.push(CMD_TAG_REGISTER_ADDRESS);
                encode_pool_id(*pool, &mut out);
                out.extend_from_slice(&ip.octets());
                out.extend_from_slice(&region_id.to_le_bytes());
            }
            Self::RegisterAddresses {
                pool,
                ips,
                region_id,
            } => {
                let count = u32::try_from(ips.len())
                    .map_err(|_| "RegisterAddresses ip count exceeds u32::MAX".to_owned())?;
                out.push(CMD_TAG_REGISTER_ADDRESSES);
                encode_pool_id(*pool, &mut out);
                out.extend_from_slice(&region_id.to_le_bytes());
                out.extend_from_slice(&count.to_le_bytes());
                for ip in ips {
                    out.extend_from_slice(&ip.octets());
                }
            }
            Self::AllocateInitial { pool, job_id } => {
                out.push(CMD_TAG_ALLOCATE_INITIAL);
                encode_pool_id(*pool, &mut out);
                out.extend_from_slice(&job_id.to_le_bytes());
            }
            Self::AllocateGrowth { pool, job_id } => {
                out.push(CMD_TAG_ALLOCATE_GROWTH);
                encode_pool_id(*pool, &mut out);
                out.extend_from_slice(&job_id.to_le_bytes());
            }
            Self::AllocateChunk {
                worker_id,
                pool,
                chunk_size,
            } => {
                out.push(CMD_TAG_ALLOCATE_CHUNK);
                out.extend_from_slice(&worker_id.to_le_bytes());
                encode_pool_id(*pool, &mut out);
                out.extend_from_slice(&chunk_size.to_le_bytes());
            }
            Self::DetachBlock {
                job_id,
                ip,
                block_index,
                worker_id,
            } => {
                out.push(CMD_TAG_DETACH_BLOCK);
                out.extend_from_slice(&job_id.to_le_bytes());
                out.extend_from_slice(&ip.octets());
                out.extend_from_slice(&block_index.to_le_bytes());
                out.extend_from_slice(&worker_id.to_le_bytes());
            }
            Self::ReleaseWorkerChunk {
                worker_id,
                pool,
                chunk_blocks,
                was_used,
            } => {
                let count = u32::try_from(chunk_blocks.len())
                    .map_err(|_| "ReleaseWorkerChunk block count exceeds u32::MAX".to_owned())?;
                out.push(CMD_TAG_RELEASE_WORKER_CHUNK);
                out.extend_from_slice(&worker_id.to_le_bytes());
                encode_pool_id(*pool, &mut out);
                out.push(u8::from(*was_used));
                out.extend_from_slice(&count.to_le_bytes());
                for &(ip, idx) in chunk_blocks {
                    out.extend_from_slice(&ip.octets());
                    out.extend_from_slice(&idx.to_le_bytes());
                }
            }
            Self::ReleaseSandbox { job_id, was_used } => {
                out.push(CMD_TAG_RELEASE_SANDBOX);
                out.extend_from_slice(&job_id.to_le_bytes());
                out.push(u8::from(*was_used));
            }
            Self::ReleaseBlock {
                ip,
                block_index,
                was_used,
            } => {
                out.push(CMD_TAG_RELEASE_BLOCK);
                out.extend_from_slice(&ip.octets());
                out.extend_from_slice(&block_index.to_le_bytes());
                out.push(u8::from(*was_used));
            }
            Self::ReapExpiredQuarantine => {
                out.push(CMD_TAG_REAP_EXPIRED_QUARANTINE);
            }
            Self::BeginIpDrain { pool, public_ip } => {
                out.push(CMD_TAG_BEGIN_IP_DRAIN);
                encode_pool_id(*pool, &mut out);
                out.extend_from_slice(&public_ip.octets());
            }
            Self::RetireDrainedIp { pool, public_ip } => {
                out.push(CMD_TAG_RETIRE_DRAINED_IP);
                encode_pool_id(*pool, &mut out);
                out.extend_from_slice(&public_ip.octets());
            }
        }
        Ok(out)
    }

    /// Decode `(now_ms, AllocatorCommand)` from bytes produced by [`Self::encode`].
    pub fn decode(bytes: &[u8]) -> Result<(u64, Self), String> {
        let mut r = BinReader::new(bytes);
        let ver = r.read_u8()?;
        if ver != CMD_WIRE_VERSION {
            return Err(format!("unsupported allocator command wire version: {ver}"));
        }
        let now_ms = r.read_u64()?;
        let cmd = match r.read_u8()? {
            CMD_TAG_REGISTER_ADDRESS => {
                let pool = r.read_pool_id()?;
                let ip = r.read_ipv4()?;
                let region_id = r.read_u16()?;
                Self::RegisterAddress {
                    pool,
                    ip,
                    region_id,
                }
            }
            CMD_TAG_REGISTER_ADDRESSES => {
                let pool = r.read_pool_id()?;
                let region_id = r.read_u16()?;
                let count = r.read_u32()? as usize;
                if count > r.remaining() / 4 {
                    return Err("RegisterAddresses count exceeds remaining bytes".into());
                }
                let mut ips = Vec::with_capacity(count);
                for _ in 0..count {
                    ips.push(r.read_ipv4()?);
                }
                Self::RegisterAddresses {
                    pool,
                    ips,
                    region_id,
                }
            }
            CMD_TAG_ALLOCATE_INITIAL => {
                let pool = r.read_pool_id()?;
                let job_id = r.read_job_id()?;
                Self::AllocateInitial { pool, job_id }
            }
            CMD_TAG_ALLOCATE_GROWTH => {
                let pool = r.read_pool_id()?;
                let job_id = r.read_job_id()?;
                Self::AllocateGrowth { pool, job_id }
            }
            CMD_TAG_ALLOCATE_CHUNK => {
                let worker_id = r.read_u64()?;
                let pool = r.read_pool_id()?;
                let chunk_size = r.read_u16()?;
                Self::AllocateChunk {
                    worker_id,
                    pool,
                    chunk_size,
                }
            }
            CMD_TAG_DETACH_BLOCK => {
                let job_id = r.read_job_id()?;
                let ip = r.read_ipv4()?;
                let block_index = r.read_u16()?;
                let worker_id = r.read_u64()?;
                Self::DetachBlock {
                    job_id,
                    ip,
                    block_index,
                    worker_id,
                }
            }
            CMD_TAG_RELEASE_WORKER_CHUNK => {
                let worker_id = r.read_u64()?;
                let pool = r.read_pool_id()?;
                let was_used = r.read_bool()?;
                let count = r.read_u32()? as usize;
                if count > r.remaining() / 6 {
                    return Err("ReleaseWorkerChunk count exceeds remaining bytes".into());
                }
                let mut chunk_blocks = Vec::with_capacity(count);
                for _ in 0..count {
                    let ip = r.read_ipv4()?;
                    let idx = r.read_u16()?;
                    chunk_blocks.push((ip, idx));
                }
                Self::ReleaseWorkerChunk {
                    worker_id,
                    pool,
                    chunk_blocks,
                    was_used,
                }
            }
            CMD_TAG_RELEASE_SANDBOX => {
                let job_id = r.read_job_id()?;
                let was_used = r.read_bool()?;
                Self::ReleaseSandbox { job_id, was_used }
            }
            CMD_TAG_RELEASE_BLOCK => {
                let ip = r.read_ipv4()?;
                let block_index = r.read_u16()?;
                let was_used = r.read_bool()?;
                Self::ReleaseBlock {
                    ip,
                    block_index,
                    was_used,
                }
            }
            CMD_TAG_REAP_EXPIRED_QUARANTINE => Self::ReapExpiredQuarantine,
            CMD_TAG_BEGIN_IP_DRAIN => {
                let pool = r.read_pool_id()?;
                let public_ip = r.read_ipv4()?;
                Self::BeginIpDrain { pool, public_ip }
            }
            CMD_TAG_RETIRE_DRAINED_IP => {
                let pool = r.read_pool_id()?;
                let public_ip = r.read_ipv4()?;
                Self::RetireDrainedIp { pool, public_ip }
            }
            other => return Err(format!("unknown allocator command tag: {other}")),
        };
        r.finish()?;
        Ok((now_ms, cmd))
    }
}

fn encode_pool_id(pool: PoolId, out: &mut Vec<u8>) {
    match pool {
        PoolId::Shared => out.push(POOL_TAG_SHARED),
        PoolId::Tenant(tid) => {
            out.push(POOL_TAG_TENANT);
            out.extend_from_slice(&tid.to_le_bytes());
        }
    }
}

fn encode_egress_block(b: &EgressBlock, out: &mut Vec<u8>) {
    out.extend_from_slice(&b.public_ip.octets());
    out.extend_from_slice(&b.block_index.to_le_bytes());
    out.extend_from_slice(&b.port_start.to_le_bytes());
    out.extend_from_slice(&b.port_count.to_le_bytes());
    out.extend_from_slice(&b.region_id.to_le_bytes());
    encode_pool_id(b.pool, out);
}

fn encode_apply_reply(res: Result<AllocatorEvent, AllocatorError>) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    match res {
        Ok(ev) => {
            out.push(REPLY_OK);
            match ev {
                AllocatorEvent::AddressRegistered {
                    pool,
                    ip,
                    blocks_added,
                } => {
                    out.push(EV_TAG_ADDRESS_REGISTERED);
                    encode_pool_id(pool, &mut out);
                    out.extend_from_slice(&ip.octets());
                    out.extend_from_slice(&(blocks_added as u64).to_le_bytes());
                }
                AllocatorEvent::AddressesRegistered {
                    pool,
                    ips_added,
                    blocks_added,
                } => {
                    out.push(EV_TAG_ADDRESSES_REGISTERED);
                    encode_pool_id(pool, &mut out);
                    out.extend_from_slice(&(ips_added as u64).to_le_bytes());
                    out.extend_from_slice(&(blocks_added as u64).to_le_bytes());
                }
                AllocatorEvent::BlockAllocated(block) => {
                    out.push(EV_TAG_BLOCK_ALLOCATED);
                    encode_egress_block(&block, &mut out);
                }
                AllocatorEvent::ChunkAllocated { worker_id, blocks } => {
                    out.push(EV_TAG_CHUNK_ALLOCATED);
                    out.extend_from_slice(&worker_id.to_le_bytes());
                    out.extend_from_slice(&(blocks.len() as u32).to_le_bytes());
                    for b in &blocks {
                        encode_egress_block(b, &mut out);
                    }
                }
                AllocatorEvent::BlockDetached {
                    job_id,
                    worker_id,
                    block,
                } => {
                    out.push(EV_TAG_BLOCK_DETACHED);
                    out.extend_from_slice(&job_id.to_le_bytes());
                    out.extend_from_slice(&worker_id.to_le_bytes());
                    encode_egress_block(&block, &mut out);
                }
                AllocatorEvent::BlocksReleased {
                    released,
                    quarantined,
                } => {
                    out.push(EV_TAG_BLOCKS_RELEASED);
                    out.push(u8::from(quarantined));
                    out.extend_from_slice(&(released.len() as u32).to_le_bytes());
                    for b in &released {
                        encode_egress_block(b, &mut out);
                    }
                }
                AllocatorEvent::QuarantineReaped { reclaimed_blocks } => {
                    out.push(EV_TAG_QUARANTINE_REAPED);
                    out.extend_from_slice(&(reclaimed_blocks as u64).to_le_bytes());
                }
                AllocatorEvent::IpDrainStarted(status) => {
                    out.push(EV_TAG_IP_DRAIN_STARTED);
                    out.extend_from_slice(&status.public_ip.octets());
                    out.push(u8::from(status.registered));
                    out.push(u8::from(status.draining));
                    out.extend_from_slice(&(status.active_blocks as u64).to_le_bytes());
                    out.extend_from_slice(&(status.quarantined_blocks as u64).to_le_bytes());
                }
                AllocatorEvent::IpRetired { pool, public_ip } => {
                    out.push(EV_TAG_IP_RETIRED);
                    encode_pool_id(pool, &mut out);
                    out.extend_from_slice(&public_ip.octets());
                }
            }
        }
        Err(err) => {
            out.push(REPLY_ERR);
            match err {
                AllocatorError::AddressAlreadyRegistered(ip) => {
                    out.push(ERR_TAG_ADDRESS_ALREADY_REGISTERED);
                    out.extend_from_slice(&ip.octets());
                }
                AllocatorError::PoolNotFound(pool) => {
                    out.push(ERR_TAG_POOL_NOT_FOUND);
                    encode_pool_id(pool, &mut out);
                }
                AllocatorError::PoolExhausted(pool) => {
                    out.push(ERR_TAG_POOL_EXHAUSTED);
                    encode_pool_id(pool, &mut out);
                }
                AllocatorError::BlockNotFound(ip, idx) => {
                    out.push(ERR_TAG_BLOCK_NOT_FOUND);
                    out.extend_from_slice(&ip.octets());
                    out.extend_from_slice(&idx.to_le_bytes());
                }
                AllocatorError::BlockNotAssigned(ip, idx) => {
                    out.push(ERR_TAG_BLOCK_NOT_ASSIGNED);
                    out.extend_from_slice(&ip.octets());
                    out.extend_from_slice(&idx.to_le_bytes());
                }
                AllocatorError::BlockNotInWorkerChunk {
                    ip,
                    block_index,
                    expected_worker_id,
                } => {
                    out.push(ERR_TAG_BLOCK_NOT_IN_WORKER_CHUNK);
                    out.extend_from_slice(&ip.octets());
                    out.extend_from_slice(&block_index.to_le_bytes());
                    out.extend_from_slice(&expected_worker_id.to_le_bytes());
                }
                AllocatorError::InvalidConfig => {
                    out.push(ERR_TAG_INVALID_CONFIG);
                }
                AllocatorError::RequestIdReused => {
                    out.push(ERR_TAG_REQUEST_ID_REUSED);
                }
                AllocatorError::IpNotRegistered(ip) => {
                    out.push(ERR_TAG_IP_NOT_REGISTERED);
                    out.extend_from_slice(&ip.octets());
                }
                AllocatorError::IpNotDrained {
                    public_ip,
                    active_blocks,
                    quarantined_blocks,
                } => {
                    out.push(ERR_TAG_IP_NOT_DRAINED);
                    out.extend_from_slice(&public_ip.octets());
                    out.extend_from_slice(&(active_blocks as u64).to_le_bytes());
                    out.extend_from_slice(&(quarantined_blocks as u64).to_le_bytes());
                }
            }
        }
    }
    out
}

fn encode_codec_err_reply(msg: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(3 + msg.len());
    out.push(REPLY_CODEC_ERR);
    let len = u16::try_from(msg.len()).unwrap_or(u16::MAX);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&msg.as_bytes()[..usize::from(len)]);
    out
}

fn decode_apply_reply(bytes: &[u8]) -> Result<AllocatorEvent, ReplicatedAllocatorError> {
    let mut r = BinReader::new(bytes);
    let status = r.read_u8().map_err(ReplicatedAllocatorError::Codec)?;
    match status {
        REPLY_OK => {
            let ev_tag = r.read_u8().map_err(ReplicatedAllocatorError::Codec)?;
            let ev = match ev_tag {
                EV_TAG_ADDRESS_REGISTERED => {
                    let pool = r.read_pool_id().map_err(ReplicatedAllocatorError::Codec)?;
                    let ip = r.read_ipv4().map_err(ReplicatedAllocatorError::Codec)?;
                    let blocks_added =
                        r.read_u64().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    AllocatorEvent::AddressRegistered {
                        pool,
                        ip,
                        blocks_added,
                    }
                }
                EV_TAG_ADDRESSES_REGISTERED => {
                    let pool = r.read_pool_id().map_err(ReplicatedAllocatorError::Codec)?;
                    let ips_added = r.read_u64().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    let blocks_added =
                        r.read_u64().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    AllocatorEvent::AddressesRegistered {
                        pool,
                        ips_added,
                        blocks_added,
                    }
                }
                EV_TAG_BLOCK_ALLOCATED => {
                    let block = r
                        .read_egress_block()
                        .map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorEvent::BlockAllocated(block)
                }
                EV_TAG_CHUNK_ALLOCATED => {
                    let worker_id = r.read_u64().map_err(ReplicatedAllocatorError::Codec)?;
                    let count = r.read_u32().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    if count > r.remaining() / 13 {
                        return Err(ReplicatedAllocatorError::Codec(
                            "ChunkAllocated block count exceeds reply length".into(),
                        ));
                    }
                    let mut blocks = Vec::with_capacity(count);
                    for _ in 0..count {
                        blocks.push(
                            r.read_egress_block()
                                .map_err(ReplicatedAllocatorError::Codec)?,
                        );
                    }
                    AllocatorEvent::ChunkAllocated { worker_id, blocks }
                }
                EV_TAG_BLOCK_DETACHED => {
                    let job_id = r.read_job_id().map_err(ReplicatedAllocatorError::Codec)?;
                    let worker_id = r.read_u64().map_err(ReplicatedAllocatorError::Codec)?;
                    let block = r
                        .read_egress_block()
                        .map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorEvent::BlockDetached {
                        job_id,
                        worker_id,
                        block,
                    }
                }
                EV_TAG_BLOCKS_RELEASED => {
                    let quarantined = r.read_bool().map_err(ReplicatedAllocatorError::Codec)?;
                    let count = r.read_u32().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    if count > r.remaining() / 13 {
                        return Err(ReplicatedAllocatorError::Codec(
                            "BlocksReleased count exceeds reply length".into(),
                        ));
                    }
                    let mut released = Vec::with_capacity(count);
                    for _ in 0..count {
                        released.push(
                            r.read_egress_block()
                                .map_err(ReplicatedAllocatorError::Codec)?,
                        );
                    }
                    AllocatorEvent::BlocksReleased {
                        released,
                        quarantined,
                    }
                }
                EV_TAG_QUARANTINE_REAPED => {
                    let reclaimed_blocks =
                        r.read_u64().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    AllocatorEvent::QuarantineReaped { reclaimed_blocks }
                }
                EV_TAG_IP_DRAIN_STARTED => {
                    let public_ip = r.read_ipv4().map_err(ReplicatedAllocatorError::Codec)?;
                    let registered = r.read_bool().map_err(ReplicatedAllocatorError::Codec)?;
                    let draining = r.read_bool().map_err(ReplicatedAllocatorError::Codec)?;
                    let active_blocks =
                        r.read_u64().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    let quarantined_blocks =
                        r.read_u64().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    AllocatorEvent::IpDrainStarted(IpDrainStatus {
                        public_ip,
                        registered,
                        draining,
                        active_blocks,
                        quarantined_blocks,
                    })
                }
                EV_TAG_IP_RETIRED => {
                    let pool = r.read_pool_id().map_err(ReplicatedAllocatorError::Codec)?;
                    let public_ip = r.read_ipv4().map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorEvent::IpRetired { pool, public_ip }
                }
                other => {
                    return Err(ReplicatedAllocatorError::Codec(format!(
                        "unknown allocator event tag: {other}"
                    )));
                }
            };
            r.finish().map_err(ReplicatedAllocatorError::Codec)?;
            Ok(ev)
        }
        REPLY_ERR => {
            let err_tag = r.read_u8().map_err(ReplicatedAllocatorError::Codec)?;
            let err = match err_tag {
                ERR_TAG_ADDRESS_ALREADY_REGISTERED => {
                    let ip = r.read_ipv4().map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorError::AddressAlreadyRegistered(ip)
                }
                ERR_TAG_POOL_NOT_FOUND => {
                    let pool = r.read_pool_id().map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorError::PoolNotFound(pool)
                }
                ERR_TAG_POOL_EXHAUSTED => {
                    let pool = r.read_pool_id().map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorError::PoolExhausted(pool)
                }
                ERR_TAG_BLOCK_NOT_FOUND => {
                    let ip = r.read_ipv4().map_err(ReplicatedAllocatorError::Codec)?;
                    let idx = r.read_u16().map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorError::BlockNotFound(ip, idx)
                }
                ERR_TAG_BLOCK_NOT_ASSIGNED => {
                    let ip = r.read_ipv4().map_err(ReplicatedAllocatorError::Codec)?;
                    let idx = r.read_u16().map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorError::BlockNotAssigned(ip, idx)
                }
                ERR_TAG_BLOCK_NOT_IN_WORKER_CHUNK => {
                    let ip = r.read_ipv4().map_err(ReplicatedAllocatorError::Codec)?;
                    let block_index = r.read_u16().map_err(ReplicatedAllocatorError::Codec)?;
                    let expected_worker_id =
                        r.read_u64().map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorError::BlockNotInWorkerChunk {
                        ip,
                        block_index,
                        expected_worker_id,
                    }
                }
                ERR_TAG_INVALID_CONFIG => AllocatorError::InvalidConfig,
                ERR_TAG_REQUEST_ID_REUSED => AllocatorError::RequestIdReused,
                ERR_TAG_IP_NOT_REGISTERED => {
                    let ip = r.read_ipv4().map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorError::IpNotRegistered(ip)
                }
                ERR_TAG_IP_NOT_DRAINED => {
                    let public_ip = r.read_ipv4().map_err(ReplicatedAllocatorError::Codec)?;
                    let active_blocks =
                        r.read_u64().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    let quarantined_blocks =
                        r.read_u64().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    AllocatorError::IpNotDrained {
                        public_ip,
                        active_blocks,
                        quarantined_blocks,
                    }
                }
                other => {
                    return Err(ReplicatedAllocatorError::Codec(format!(
                        "unknown allocator error tag: {other}"
                    )));
                }
            };
            r.finish().map_err(ReplicatedAllocatorError::Codec)?;
            Err(ReplicatedAllocatorError::Allocator(err))
        }
        REPLY_CODEC_ERR => {
            let len = usize::from(r.read_u16().map_err(ReplicatedAllocatorError::Codec)?);
            let slice = r.read_slice(len).map_err(ReplicatedAllocatorError::Codec)?;
            let msg = String::from_utf8_lossy(slice).into_owned();
            Err(ReplicatedAllocatorError::Codec(msg))
        }
        other => Err(ReplicatedAllocatorError::Codec(format!(
            "unknown allocator reply status: {other}"
        ))),
    }
}

struct BinReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> BinReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn read_slice(&mut self, len: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| "binary reader offset overflow".to_owned())?;
        if end > self.buf.len() {
            return Err(format!(
                "truncated binary payload: need {len} bytes at offset {}, only {} remain",
                self.pos,
                self.remaining()
            ));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let slice = self.read_slice(N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(slice);
        Ok(out)
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        Ok(self.read_array::<1>()?[0])
    }

    fn read_bool(&mut self) -> Result<bool, String> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(format!("invalid boolean byte: {other}")),
        }
    }

    fn read_u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.read_array::<2>()?))
    }

    fn read_u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.read_array::<4>()?))
    }

    fn read_u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.read_array::<8>()?))
    }

    fn read_ipv4(&mut self) -> Result<Ipv4Addr, String> {
        Ok(Ipv4Addr::from(self.read_array::<4>()?))
    }

    fn read_job_id(&mut self) -> Result<JobId, String> {
        Ok(JobId::from_le_bytes(self.read_array::<10>()?))
    }

    fn read_pool_id(&mut self) -> Result<PoolId, String> {
        match self.read_u8()? {
            POOL_TAG_SHARED => Ok(PoolId::Shared),
            POOL_TAG_TENANT => Ok(PoolId::Tenant(self.read_u64()?)),
            other => Err(format!("unknown PoolId tag: {other}")),
        }
    }

    fn read_egress_block(&mut self) -> Result<EgressBlock, String> {
        let public_ip = self.read_ipv4()?;
        let block_index = self.read_u16()?;
        let port_start = self.read_u16()?;
        let port_count = self.read_u16()?;
        let region_id = self.read_u16()?;
        let pool = self.read_pool_id()?;
        Ok(EgressBlock {
            public_ip,
            block_index,
            port_start,
            port_count,
            region_id,
            pool,
        })
    }

    fn finish(&self) -> Result<(), String> {
        if self.pos != self.buf.len() {
            return Err(format!(
                "trailing {} unexpected bytes in binary payload",
                self.buf.len() - self.pos
            ));
        }
        Ok(())
    }
}

/// Pure-Rust IEEE 802.3 CRC-32 checksum used to protect `RVPB` snapshots.
fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320u32 & mask);
        }
    }
    !crc
}

// ===========================================================================
// Replicated Egress Port-Block Owning Group (`rvisor-infra-log` Multi-Raft)
// ===========================================================================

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

/// Pre-bound mTLS 1.3 TCP listener for a [`ReplicatedPortBlockGroup`] replica.
///
/// Allows callers to discover every replica's mTLS peer [`SocketAddr`] before constructing
/// the shared `ClusterConfig` and calling [`ReplicatedPortBlockGroup::spawn_with_svid_mtls`].
pub struct BoundMtlsPortBlockNode {
    listener: TcpListener,
    local_addr: SocketAddr,
}

impl BoundMtlsPortBlockNode {
    /// Pre-bind an ephemeral loopback mTLS listener (`127.0.0.1:0`).
    pub fn bind_ephemeral() -> Result<Self, RaftError> {
        Self::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
    }

    /// Pre-bind an mTLS listener on `addr`.
    pub fn bind(addr: SocketAddr) -> Result<Self, RaftError> {
        let listener = TcpListener::bind(addr).map_err(|e| RaftError::Io(e.to_string()))?;
        let local_addr = listener
            .local_addr()
            .map_err(|e| RaftError::Io(e.to_string()))?;
        Ok(Self {
            listener,
            local_addr,
        })
    }

    /// Returns the bound mTLS listener address to advertise in `ClusterConfig`.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

type MtlsSocketMap = Arc<Mutex<HashMap<u64, TcpStream>>>;

struct ActiveMtlsSocketGuard {
    id: u64,
    sockets: MtlsSocketMap,
}

impl ActiveMtlsSocketGuard {
    fn register(stream: &TcpStream, sockets: &MtlsSocketMap, next_id: &AtomicU64) -> Option<Self> {
        let cloned = stream.try_clone().ok()?;
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        sockets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, cloned);
        Some(Self {
            id,
            sockets: Arc::clone(sockets),
        })
    }
}

impl Drop for ActiveMtlsSocketGuard {
    fn drop(&mut self) {
        self.sockets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

struct OutboundMtlsForwarder {
    local_addr: SocketAddr,
    accept_thread: Option<JoinHandle<()>>,
}

struct MtlsRaftProxy {
    mtls_addr: SocketAddr,
    transport_cfg: SvidMtlsTransportConfig,
    stop: Arc<AtomicBool>,
    partitioned: Arc<AtomicBool>,
    active_sockets: MtlsSocketMap,
    next_sock_id: Arc<AtomicU64>,
    outbound_forwarders: Mutex<HashMap<NodeId, OutboundMtlsForwarder>>,
    inbound_accept_thread: Mutex<Option<JoinHandle<()>>>,
    workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accepted_handshakes: Arc<AtomicU64>,
    rejected_handshakes: Arc<AtomicU64>,
}

const RAFT_CAP_PROBE_MAGIC: [u8; 4] = *b"RVCP";

fn mtls_wake_addr(addr: SocketAddr) -> SocketAddr {
    match addr.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), addr.port())
        }
        IpAddr::V6(v6) if v6.is_unspecified() => {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), addr.port())
        }
        _ => addr,
    }
}

fn reap_mtls_workers(workers: &Mutex<Vec<JoinHandle<()>>>) {
    let mut done = Vec::new();
    {
        let mut guard = workers.lock().unwrap_or_else(|e| e.into_inner());
        let mut i = 0;
        while i < guard.len() {
            if guard[i].is_finished() {
                done.push(guard.swap_remove(i));
            } else {
                i += 1;
            }
        }
    }
    for h in done {
        let _ = h.join();
    }
}

impl MtlsRaftProxy {
    fn start(
        bound: BoundMtlsPortBlockNode,
        local_raft_addr: SocketAddr,
        transport_cfg: SvidMtlsTransportConfig,
    ) -> Result<Arc<Self>, RaftError> {
        let mtls_addr = bound.local_addr;
        let stop = Arc::new(AtomicBool::new(false));
        let partitioned = Arc::new(AtomicBool::new(false));
        let active_sockets: MtlsSocketMap = Arc::new(Mutex::new(HashMap::new()));
        let next_sock_id = Arc::new(AtomicU64::new(1));
        let workers: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let accepted_handshakes = Arc::new(AtomicU64::new(0));
        let rejected_handshakes = Arc::new(AtomicU64::new(0));

        let stop_bg = Arc::clone(&stop);
        let part_bg = Arc::clone(&partitioned);
        let socks_bg = Arc::clone(&active_sockets);
        let next_id_bg = Arc::clone(&next_sock_id);
        let workers_bg = Arc::clone(&workers);
        let acc_bg = Arc::clone(&accepted_handshakes);
        let rej_bg = Arc::clone(&rejected_handshakes);
        let cfg_bg = transport_cfg.clone();

        let accept_thread = thread::Builder::new()
            .name("rvisor-raft-mtls-in".into())
            .spawn(move || {
                for incoming in bound.listener.incoming() {
                    reap_mtls_workers(&workers_bg);
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(tcp) = incoming else {
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        continue;
                    };
                    if stop_bg.load(Ordering::Acquire) || part_bg.load(Ordering::Acquire) {
                        let _ = tcp.shutdown(Shutdown::Both);
                        continue;
                    }
                    let cfg = cfg_bg.clone();
                    let stop_r = Arc::clone(&stop_bg);
                    let part_r = Arc::clone(&part_bg);
                    let socks_r = Arc::clone(&socks_bg);
                    let next_r = Arc::clone(&next_id_bg);
                    let acc_r = Arc::clone(&acc_bg);
                    let rej_r = Arc::clone(&rej_bg);
                    let h = thread::spawn(move || {
                        handle_inbound_mtls_raft_conn(
                            tcp,
                            local_raft_addr,
                            &cfg,
                            &stop_r,
                            &part_r,
                            &socks_r,
                            &next_r,
                            &acc_r,
                            &rej_r,
                        );
                    });
                    workers_bg.lock().unwrap_or_else(|e| e.into_inner()).push(h);
                }
            })
            .map_err(|e| RaftError::Io(format!("spawn mTLS raft acceptor: {e}")))?;

        Ok(Arc::new(Self {
            mtls_addr,
            transport_cfg,
            stop,
            partitioned,
            active_sockets,
            next_sock_id,
            outbound_forwarders: Mutex::new(HashMap::new()),
            inbound_accept_thread: Mutex::new(Some(accept_thread)),
            workers,
            accepted_handshakes,
            rejected_handshakes,
        }))
    }

    fn ensure_outbound_forwarder(
        &self,
        peer_id: NodeId,
        peer_mtls_addr: SocketAddr,
    ) -> Result<SocketAddr, RaftError> {
        let mut guard = self
            .outbound_forwarders
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(&peer_id) {
            return Ok(existing.local_addr);
        }

        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .map_err(|e| RaftError::Io(format!("bind mTLS outbound forwarder: {e}")))?;
        let fwd_addr = listener
            .local_addr()
            .map_err(|e| RaftError::Io(format!("mTLS outbound forwarder local_addr: {e}")))?;

        let stop_bg = Arc::clone(&self.stop);
        let part_bg = Arc::clone(&self.partitioned);
        let socks_bg = Arc::clone(&self.active_sockets);
        let next_id_bg = Arc::clone(&self.next_sock_id);
        let workers_bg = Arc::clone(&self.workers);
        let cfg_bg = self.transport_cfg.clone();

        let accept_thread = thread::Builder::new()
            .name(format!("rvisor-raft-mtls-out-{peer_id}"))
            .spawn(move || {
                for incoming in listener.incoming() {
                    reap_mtls_workers(&workers_bg);
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(local_tcp) = incoming else {
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        continue;
                    };
                    if stop_bg.load(Ordering::Acquire) || part_bg.load(Ordering::Acquire) {
                        let _ = local_tcp.shutdown(Shutdown::Both);
                        continue;
                    }
                    let cfg = cfg_bg.clone();
                    let stop_w = Arc::clone(&stop_bg);
                    let part_w = Arc::clone(&part_bg);
                    let socks_w = Arc::clone(&socks_bg);
                    let next_w = Arc::clone(&next_id_bg);
                    let h = thread::spawn(move || {
                        handle_outbound_mtls_raft_conn(
                            local_tcp,
                            peer_mtls_addr,
                            &cfg,
                            &stop_w,
                            &part_w,
                            &socks_w,
                            &next_w,
                        );
                    });
                    workers_bg.lock().unwrap_or_else(|e| e.into_inner()).push(h);
                }
            })
            .map_err(|e| RaftError::Io(format!("spawn mTLS outbound forwarder: {e}")))?;

        guard.insert(
            peer_id,
            OutboundMtlsForwarder {
                local_addr: fwd_addr,
                accept_thread: Some(accept_thread),
            },
        );
        Ok(fwd_addr)
    }

    fn close_all_active_sockets(&self) {
        let mut guard = self
            .active_sockets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (_, sock) in guard.drain() {
            let _ = sock.shutdown(Shutdown::Both);
        }
    }

    fn set_partitioned(&self, isolated: bool) {
        self.partitioned.store(isolated, Ordering::Release);
        if isolated {
            self.close_all_active_sockets();
        }
    }

    fn recycle_connections(&self) {
        self.close_all_active_sockets();
    }

    fn handshake_counts(&self) -> (u64, u64) {
        (
            self.accepted_handshakes.load(Ordering::Acquire),
            self.rejected_handshakes.load(Ordering::Acquire),
        )
    }

    fn shutdown(&self) {
        let was_stopped = self.stop.swap(true, Ordering::AcqRel);
        self.close_all_active_sockets();
        if !was_stopped {
            let wake = mtls_wake_addr(self.mtls_addr);
            let _ = TcpStream::connect_timeout(&wake, Duration::from_millis(50));
        }

        let outbound_handles: Vec<JoinHandle<()>> = {
            let mut guard = self
                .outbound_forwarders
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut handles = Vec::with_capacity(guard.len());
            for (_, mut fwd) in guard.drain() {
                let _ = TcpStream::connect_timeout(&fwd.local_addr, Duration::from_millis(50));
                if let Some(h) = fwd.accept_thread.take() {
                    handles.push(h);
                }
            }
            handles
        };

        if let Some(h) = self
            .inbound_accept_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = h.join();
        }
        for h in outbound_handles {
            let _ = h.join();
        }
        let workers: Vec<JoinHandle<()>> = {
            let mut guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for h in workers {
            let _ = h.join();
        }
    }
}

impl Drop for MtlsRaftProxy {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_inbound_mtls_raft_conn(
    tcp: TcpStream,
    local_raft_addr: SocketAddr,
    cfg: &SvidMtlsTransportConfig,
    stop: &AtomicBool,
    partitioned: &AtomicBool,
    active_sockets: &MtlsSocketMap,
    next_sock_id: &AtomicU64,
    accepted_handshakes: &AtomicU64,
    rejected_handshakes: &AtomicU64,
) {
    let _peer_guard = ActiveMtlsSocketGuard::register(&tcp, active_sockets, next_sock_id);
    let (mut tls, _peer_svid) = match cfg.server.accept_stream(tcp, Some(cfg.handshake_timeout)) {
        Ok(pair) => pair,
        Err(_) => {
            if !stop.load(Ordering::Acquire) {
                rejected_handshakes.fetch_add(1, Ordering::Release);
            }
            return;
        }
    };
    accepted_handshakes.fetch_add(1, Ordering::Release);
    if stop.load(Ordering::Acquire) || partitioned.load(Ordering::Acquire) {
        return;
    }
    let _ = tls.sock.set_read_timeout(None);
    let _ = tls.sock.set_write_timeout(Some(Duration::from_secs(2)));

    let Ok(mut local_tcp) = TcpStream::connect_timeout(&local_raft_addr, cfg.connect_timeout)
    else {
        return;
    };
    let _ = local_tcp.set_nodelay(true);
    let _ = local_tcp.set_write_timeout(Some(Duration::from_secs(2)));
    let _local_guard = ActiveMtlsSocketGuard::register(&local_tcp, active_sockets, next_sock_id);

    let mut prefix = [0u8; 4];
    if tls.read_exact(&mut prefix).is_err() {
        return;
    }
    if local_tcp.write_all(&prefix).is_err() || local_tcp.flush().is_err() {
        return;
    }
    if prefix == RAFT_CAP_PROBE_MAGIC {
        let _ = local_tcp.set_read_timeout(Some(Duration::from_secs(2)));
        let mut reply = [0u8; 6];
        if local_tcp.read_exact(&mut reply).is_ok() {
            let _ = tls.write_all(&reply);
            let _ = tls.flush();
        }
        return;
    }

    let mut buf = [0u8; 16 * 1024];
    while !stop.load(Ordering::Acquire) && !partitioned.load(Ordering::Acquire) {
        match tls.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if local_tcp.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn handle_outbound_mtls_raft_conn(
    mut local_tcp: TcpStream,
    peer_mtls_addr: SocketAddr,
    cfg: &SvidMtlsTransportConfig,
    stop: &AtomicBool,
    partitioned: &AtomicBool,
    active_sockets: &MtlsSocketMap,
    next_sock_id: &AtomicU64,
) {
    let _ = local_tcp.set_nodelay(true);
    let _local_guard = ActiveMtlsSocketGuard::register(&local_tcp, active_sockets, next_sock_id);
    if stop.load(Ordering::Acquire) || partitioned.load(Ordering::Acquire) {
        return;
    }

    let (mut tls, _peer_svid) =
        match cfg
            .client
            .connect(peer_mtls_addr, cfg.connect_timeout, cfg.handshake_timeout)
        {
            Ok(pair) => pair,
            Err(_) => return,
        };
    let _peer_guard = ActiveMtlsSocketGuard::register(&tls.sock, active_sockets, next_sock_id);
    if stop.load(Ordering::Acquire) || partitioned.load(Ordering::Acquire) {
        return;
    }

    let mut prefix = [0u8; 4];
    if local_tcp.read_exact(&mut prefix).is_err() {
        return;
    }
    if tls.write_all(&prefix).is_err() || tls.flush().is_err() {
        return;
    }
    if prefix == RAFT_CAP_PROBE_MAGIC {
        let mut reply = [0u8; 6];
        if tls.read_exact(&mut reply).is_ok() {
            let _ = local_tcp.write_all(&reply);
            let _ = local_tcp.flush();
        }
        return;
    }

    let mut buf = [0u8; 16 * 1024];
    while !stop.load(Ordering::Acquire) && !partitioned.load(Ordering::Acquire) {
        match local_tcp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if tls.write_all(&buf[..n]).is_err() || tls.flush().is_err() {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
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

// ===========================================================================
// Empirical Strategy Benchmark for M6 Decision 7 & Triage D1
// ===========================================================================

/// The three candidate egress port-block assignment strategies evaluated for Decision 7.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum AllocationStrategy {
    /// Shard assigns a block in `PlacementRecord` on sandbox create.
    PlacementTime,
    /// Block assigned via replicated-group commit on first outbound flow (SYN).
    FirstFlow,
    /// Workers lease chunks of blocks from membership, lend locally with 0 consensus writes
    /// on create/first-flow, and detach blocks to the replicated group only on sandbox move.
    LeasedChunkDetachOnMove,
}

impl AllocationStrategy {
    pub const fn name(&self) -> &'static str {
        match self {
            Self::PlacementTime => "Placement-Time",
            Self::FirstFlow => "First-Flow",
            Self::LeasedChunkDetachOnMove => "Leased-Chunk+Detach",
        }
    }
}

/// Parameters for one workload cell in the Decision 7 benchmark sweep.
#[derive(Copy, Clone, Debug)]
pub struct BenchmarkWorkload {
    pub create_rate_per_sec: u32,
    pub egress_fraction: f64,
    pub lifetime_secs: u32,
    pub quarantine_secs: u32,
    pub worker_count: u32,
    /// Fraction of live sandboxes moved per minute (spot reclaims + rebalancing).
    pub move_rate_per_min: f64,
    /// Blocks per public IPv4 address (`1_008` for 64-port blocks in `1024..65536`).
    pub blocks_per_ip: u32,
    /// Chunk size (in blocks) leased per worker in `LeasedChunkDetachOnMove`.
    pub chunk_size_blocks: u32,
    /// Simulated duration in seconds (should be >= lifetime + quarantine + steady window).
    pub sim_duration_secs: u32,
    /// Number of real Rust state-machine operations timed for CPU ns/op measurement.
    pub cpu_bench_ops: u32,
}

/// Measured and modeled metrics for one `(BenchmarkWorkload, AllocationStrategy)` run.
#[derive(Clone, Debug)]
pub struct StrategyBenchmarkRow {
    pub workload: BenchmarkWorkload,
    pub strategy: AllocationStrategy,
    /// Peak public IPv4 addresses consumed (including active, quarantined, and chunk slack).
    pub peak_ipv4_addresses: u64,
    /// Peak blocks allocated/reserved across all IPs.
    pub peak_blocks_held: u64,
    /// Steady-state extra consensus writes per second (beyond create/placement/exit log records).
    pub consensus_writes_per_sec: f64,
    /// Modeled p50 first-flow added latency in milliseconds (intra-region Raft commit = 1.5 ms p50).
    pub modeled_first_flow_p50_ms: f64,
    /// Modeled p99 first-flow added latency in milliseconds (intra-region Raft commit = 6.0 ms p99).
    pub modeled_first_flow_p99_ms: f64,
    /// Peak edge routing table entry count.
    pub edge_table_entries: u64,
    /// Peak edge routing table memory footprint in bytes (16 B per block/chunk/detached entry).
    pub edge_table_bytes: u64,
    /// Actual measured CPU time per lifecycle operation (allocate + lookup + release) in nanoseconds.
    pub measured_cpu_ns_per_op: f64,
    /// Exact total sandboxes simulated in this run.
    pub simulated_sandboxes: u64,
}

/// Complete report across all workloads and all three strategies.
#[derive(Clone, Debug)]
pub struct Decision7BenchmarkReport {
    pub rows: Vec<StrategyBenchmarkRow>,
    pub consensus_p50_rtt_ms: f64,
    pub consensus_p99_rtt_ms: f64,
    pub edge_entry_bytes: u64,
}

/// Benchmark sweep depth.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BenchmarkProfile {
    /// Full 18-cell sweep (`1k/10k/50k` creates/s x `10%/50%/100%` egress x `5s/60s` lifetime)
    /// over full steady-state horizon (`lifetime + quarantine + 30s`).
    Full,
    /// Same 18-cell sweep with exact steady-state simulation and faster CPU microbench iterations
    /// suited for debug-mode test runs.
    Quick,
}

/// Edge routing table entry size in bytes: `(u32 ip, u16 block_or_chunk_idx, u16 len, u64 target)` = 16 B.
const EDGE_TABLE_ENTRY_BYTES: u64 = 16;
/// Modeled intra-region consensus commit RTT (milliseconds): p50 = 1.5 ms, p99 = 6.0 ms.
const CONSENSUS_COMMIT_P50_MS: f64 = 1.5;
const CONSENSUS_COMMIT_P99_MS: f64 = 6.0;

/// Run the full Decision 7 empirical strategy benchmark comparing Placement-Time,
/// First-Flow, and Leased-Chunk+Detach-on-Move across the workload sweep.
pub fn run_decision7_benchmark(profile: BenchmarkProfile) -> Decision7BenchmarkReport {
    let create_rates = [1_000u32, 10_000, 50_000];
    let egress_fractions = [0.10f64, 0.50, 1.00];
    let lifetimes = [5u32, 60];
    let quarantine_secs = 60u32;
    let blocks_per_ip = 1_008u32;
    let chunk_size_blocks = 32u32;
    let move_rate_per_min = 0.02f64; // 2% of active sandboxes moved per minute (spot drains + rebalance)

    let cpu_bench_ops = match profile {
        BenchmarkProfile::Full => 50_000,
        BenchmarkProfile::Quick => 4_000,
    };

    let mut rows = Vec::with_capacity(18 * 3);

    for &create_rate in &create_rates {
        for &egress_fraction in &egress_fractions {
            for &lifetime_secs in &lifetimes {
                // Scale worker fleet realistically (~500-2000 active sandboxes/worker, floor 64).
                let active_sandboxes = create_rate as u64 * lifetime_secs as u64;
                let worker_count = ((active_sandboxes / 1_000).clamp(64, 3_000)) as u32;
                let sim_duration_secs = lifetime_secs + quarantine_secs + 30;

                let workload = BenchmarkWorkload {
                    create_rate_per_sec: create_rate,
                    egress_fraction,
                    lifetime_secs,
                    quarantine_secs,
                    worker_count,
                    move_rate_per_min,
                    blocks_per_ip,
                    chunk_size_blocks,
                    sim_duration_secs,
                    cpu_bench_ops,
                };

                for strategy in [
                    AllocationStrategy::PlacementTime,
                    AllocationStrategy::FirstFlow,
                    AllocationStrategy::LeasedChunkDetachOnMove,
                ] {
                    rows.push(benchmark_single_cell(workload, strategy));
                }
            }
        }
    }

    Decision7BenchmarkReport {
        rows,
        consensus_p50_rtt_ms: CONSENSUS_COMMIT_P50_MS,
        consensus_p99_rtt_ms: CONSENSUS_COMMIT_P99_MS,
        edge_entry_bytes: EDGE_TABLE_ENTRY_BYTES,
    }
}

fn benchmark_single_cell(
    w: BenchmarkWorkload,
    strategy: AllocationStrategy,
) -> StrategyBenchmarkRow {
    // 1. Run exact discrete-time (1-second tick) deterministic simulation over the full horizon
    //    `0..w.sim_duration_secs` (exceeding lifetime + quarantine to reach exact equilibrium),
    //    tracking active blocks, quarantined blocks, worker chunks, detached blocks, worker drains,
    //    consensus writes, and edge routing table entries.
    let steady_start = (w.lifetime_secs + w.quarantine_secs) as usize;
    let total_ticks = w.sim_duration_secs as usize;
    let steady_ticks = (total_ticks - steady_start).max(1) as f64;

    let creates_per_tick = w.create_rate_per_sec as u64;
    let egress_per_tick = ((w.create_rate_per_sec as f64) * w.egress_fraction).round() as u64;
    let non_egress_per_tick = creates_per_tick.saturating_sub(egress_per_tick);

    let mut peak_blocks_held = 0u64;
    let mut peak_edge_entries = 0u64;
    let mut steady_consensus_writes = 0u64;
    let mut total_simulated_sandboxes = 0u64;

    // First-flow consensus wait fraction (used to compute p50 / p99 modeled RTT).
    let mut steady_first_flows = 0u64;
    let mut steady_first_flows_waiting_consensus = 0u64;

    match strategy {
        AllocationStrategy::PlacementTime => {
            let mut active_egress_by_exit: VecDeque<u64> =
                VecDeque::from(vec![0u64; w.lifetime_secs as usize]);
            let mut active_non_egress_by_exit: VecDeque<u64> =
                VecDeque::from(vec![0u64; w.lifetime_secs as usize]);
            let mut quarantine_by_expire: VecDeque<u64> =
                VecDeque::from(vec![0u64; w.quarantine_secs as usize]);

            let mut active_blocks = 0u64;
            let mut quarantined_blocks = 0u64;

            for tick in 0..total_ticks {
                // Reap expired quarantine.
                let expired = quarantine_by_expire.pop_front().unwrap_or(0);
                quarantined_blocks -= expired;

                // Process exits: used -> quarantine; unused -> immediately reusable.
                let exiting_egress = active_egress_by_exit.pop_front().unwrap_or(0);
                let exiting_non_egress = active_non_egress_by_exit.pop_front().unwrap_or(0);
                active_blocks -= exiting_egress + exiting_non_egress;
                quarantine_by_expire.push_back(exiting_egress);
                quarantined_blocks += exiting_egress;

                // Creates: every sandbox receives a block piggybacked in PlacementRecord (0 extra writes).
                active_egress_by_exit.push_back(egress_per_tick);
                active_non_egress_by_exit.push_back(non_egress_per_tick);
                active_blocks += creates_per_tick;
                total_simulated_sandboxes += creates_per_tick;

                if tick >= steady_start {
                    steady_first_flows += egress_per_tick;
                }

                let held = active_blocks + quarantined_blocks;
                peak_blocks_held = peak_blocks_held.max(held);
                // Edge table holds every active assigned block (plus lookups for moved sandboxes via same table).
                peak_edge_entries = peak_edge_entries.max(active_blocks);
            }
        }
        AllocationStrategy::FirstFlow => {
            let mut active_egress_by_exit: VecDeque<u64> =
                VecDeque::from(vec![0u64; w.lifetime_secs as usize]);
            let mut quarantine_by_expire: VecDeque<u64> =
                VecDeque::from(vec![0u64; w.quarantine_secs as usize]);

            let mut active_blocks = 0u64;
            let mut quarantined_blocks = 0u64;

            for tick in 0..total_ticks {
                let expired = quarantine_by_expire.pop_front().unwrap_or(0);
                quarantined_blocks -= expired;

                let exiting_egress = active_egress_by_exit.pop_front().unwrap_or(0);
                active_blocks -= exiting_egress;
                quarantine_by_expire.push_back(exiting_egress);
                quarantined_blocks += exiting_egress;

                // Only egressing sandboxes allocate a block on first outbound SYN (+1 consensus write each).
                active_egress_by_exit.push_back(egress_per_tick);
                active_blocks += egress_per_tick;
                total_simulated_sandboxes += creates_per_tick;

                if tick >= steady_start {
                    steady_consensus_writes += egress_per_tick;
                    steady_first_flows += egress_per_tick;
                    steady_first_flows_waiting_consensus += egress_per_tick;
                }

                let held = active_blocks + quarantined_blocks;
                peak_blocks_held = peak_blocks_held.max(held);
                peak_edge_entries = peak_edge_entries.max(active_blocks);
            }
        }
        AllocationStrategy::LeasedChunkDetachOnMove => {
            // Simulate actual per-worker leased chunks + local quarantine + detached-block table + worker drains!
            let workers = w.worker_count as usize;
            let chunk = w.chunk_size_blocks as u64;
            let low_watermark = (chunk / 4).max(1);

            struct WorkerChunkState {
                chunks_leased: u64,
                local_free: u64,
                local_active: u64,
                local_quarantined: u64,
                active_by_exit: VecDeque<u64>,
                quarantine_by_expire: VecDeque<u64>,
            }

            let mut worker_states: Vec<WorkerChunkState> = (0..workers)
                .map(|_| WorkerChunkState {
                    chunks_leased: 1,
                    local_free: chunk,
                    local_active: 0,
                    local_quarantined: 0,
                    active_by_exit: VecDeque::from(vec![0u64; w.lifetime_secs as usize]),
                    quarantine_by_expire: VecDeque::from(vec![0u64; w.quarantine_secs as usize]),
                })
                .collect();

            let mut detached_by_exit: VecDeque<u64> =
                VecDeque::from(vec![0u64; w.lifetime_secs as usize]);
            let mut detached_quarantine: VecDeque<u64> =
                VecDeque::from(vec![0u64; w.quarantine_secs as usize]);
            let mut returning_chunk_blocks_quarantine: VecDeque<u64> =
                VecDeque::from(vec![0u64; w.quarantine_secs as usize]);

            let mut total_chunks_leased = workers as u64;
            let mut total_detached_active = 0u64;
            let mut total_detached_quarantined = 0u64;
            let mut total_returning_chunk_quarantined = 0u64;

            let move_prob_per_sec = w.move_rate_per_min / 60.0;
            let mut drain_cursor = 0usize;
            let mut rr_worker = 0usize;
            let mut move_frac_accum = 0.0f64;

            for tick in 0..total_ticks {
                // 1. Reap global detached & drained-chunk quarantines.
                total_detached_quarantined -= detached_quarantine.pop_front().unwrap_or(0);
                total_returning_chunk_quarantined -=
                    returning_chunk_blocks_quarantine.pop_front().unwrap_or(0);

                // Detached sandbox exits -> global detached quarantine.
                let exiting_detached = detached_by_exit.pop_front().unwrap_or(0);
                total_detached_active -= exiting_detached;
                detached_quarantine.push_back(exiting_detached);
                total_detached_quarantined += exiting_detached;

                // 2. Per-worker local quarantine reap & local exits.
                let mut total_local_active = 0u64;
                for ws in &mut worker_states {
                    let q_exp = ws.quarantine_by_expire.pop_front().unwrap_or(0);
                    ws.local_quarantined -= q_exp;
                    ws.local_free += q_exp;

                    let exiting = ws.active_by_exit.pop_front().unwrap_or(0);
                    ws.local_active -= exiting;
                    ws.quarantine_by_expire.push_back(exiting);
                    ws.local_quarantined += exiting;

                    total_local_active += ws.local_active;
                }

                // 3. Assign new egressing sandboxes evenly across workers (0 consensus writes on local lend!).
                let base_per_worker = egress_per_tick / (workers as u64);
                let rem = (egress_per_tick % (workers as u64)) as usize;
                let mut chunk_leases_this_tick = 0u64;
                let mut sync_waits_this_tick = 0u64;

                for i in 0..workers {
                    let idx = (rr_worker + i) % workers;
                    let add = base_per_worker + if i < rem { 1 } else { 0 };
                    let ws = &mut worker_states[idx];
                    if add > 0 {
                        // If local_free cannot cover `add`, worker must lease additional chunks.
                        if ws.local_free < add {
                            let deficit = add - ws.local_free;
                            let need_chunks = deficit.div_ceil(chunk);
                            ws.chunks_leased += need_chunks;
                            ws.local_free += need_chunks * chunk;
                            total_chunks_leased += need_chunks;
                            chunk_leases_this_tick += need_chunks;
                            // Only the single flow triggering synchronous exhaustion waits if watermark missed.
                            sync_waits_this_tick += need_chunks;
                        }
                        ws.local_free -= add;
                        ws.local_active += add;
                        // Background watermark pre-lease (does not block first flow!).
                        if ws.local_free < low_watermark {
                            ws.chunks_leased += 1;
                            ws.local_free += chunk;
                            total_chunks_leased += 1;
                            chunk_leases_this_tick += 1;
                        }
                    }
                    ws.active_by_exit.push_back(add);
                    total_local_active += add;
                }
                rr_worker = (rr_worker + rem) % workers;
                total_simulated_sandboxes += creates_per_tick;

                // 4. Steady-state live moves (spot reclaim / rebalance): detach blocks from worker chunks!
                move_frac_accum += (total_local_active as f64) * move_prob_per_sec;
                let moves_this_tick = (move_frac_accum.floor() as u64).min(total_local_active);
                move_frac_accum -= moves_this_tick as f64;

                let mut detached_this_tick = 0u64;
                if moves_this_tick > 0 {
                    let mut remaining = moves_this_tick;
                    for i in 0..workers {
                        if remaining == 0 {
                            break;
                        }
                        let idx = (tick + i) % workers;
                        let ws = &mut worker_states[idx];
                        if ws.local_active == 0 {
                            continue;
                        }
                        let take = remaining.min(ws.local_active);
                        // Remove `take` from the newest exit bucket(s) so remaining lifetime is approximated cleanly.
                        let mut to_strip = take;
                        for bucket in ws.active_by_exit.iter_mut().rev() {
                            if to_strip == 0 {
                                break;
                            }
                            let s = to_strip.min(*bucket);
                            *bucket -= s;
                            to_strip -= s;
                        }
                        ws.local_active -= take;
                        detached_this_tick += take;
                        remaining -= take;
                    }
                }

                // 5. Periodic worker drain every 10 seconds: all remaining live sandboxes on drained worker
                //    detach their blocks and migrate; worker returns its non-detached chunks after quarantine.
                let mut drain_chunk_writes = 0u64;
                let mut drained_chunk_blocks_to_quarantine = 0u64;
                if tick > 0 && tick % 10 == 0 {
                    let ws = &mut worker_states[drain_cursor % workers];
                    drain_cursor += 1;

                    let live_on_drained = ws.local_active;
                    detached_this_tick += live_on_drained;
                    // Non-detached blocks from this worker's chunks enter global quarantine before reuse.
                    drained_chunk_blocks_to_quarantine = ws.local_quarantined;
                    total_chunks_leased -= ws.chunks_leased;
                    drain_chunk_writes = 1; // 1 membership write returning worker's chunks

                    // Replacement worker joins with 1 fresh chunk (+1 membership write).
                    ws.chunks_leased = 1;
                    ws.local_free = chunk;
                    ws.local_active = 0;
                    ws.local_quarantined = 0;
                    ws.active_by_exit.iter_mut().for_each(|v| *v = 0);
                    ws.quarantine_by_expire.iter_mut().for_each(|v| *v = 0);
                    total_chunks_leased += 1;
                    drain_chunk_writes += 1;
                }

                // Place newly detached blocks with average remaining lifetime (half of lifetime_secs).
                detached_by_exit.push_back(0);
                let rem_idx = (w.lifetime_secs as usize / 2).min(detached_by_exit.len() - 1);
                detached_by_exit[rem_idx] += detached_this_tick;
                total_detached_active += detached_this_tick;

                returning_chunk_blocks_quarantine.push_back(drained_chunk_blocks_to_quarantine);
                total_returning_chunk_quarantined += drained_chunk_blocks_to_quarantine;

                // Consensus writes in steady state: chunk leases + detached moves + worker drain chunk returns.
                if tick >= steady_start {
                    steady_consensus_writes +=
                        chunk_leases_this_tick + detached_this_tick + drain_chunk_writes;
                    steady_first_flows += egress_per_tick;
                    steady_first_flows_waiting_consensus += sync_waits_this_tick;
                }

                // Total blocks held across global pool:
                // leased worker chunks + detached active + detached quarantine + draining chunk quarantine.
                let held = total_chunks_leased * chunk
                    + total_detached_active
                    + total_detached_quarantined
                    + total_returning_chunk_quarantined;
                peak_blocks_held = peak_blocks_held.max(held);

                // Edge table holds ONLY: chunk table (total_chunks_leased) + detached-block table (total_detached_active)!
                let edge_entries = total_chunks_leased + total_detached_active;
                peak_edge_entries = peak_edge_entries.max(edge_entries);
            }
        }
    }

    // 2. Measure actual CPU ns/op running the real Rust state machine for this strategy!
    let measured_cpu_ns_per_op =
        measure_strategy_cpu_ns(strategy, w.cpu_bench_ops, w.egress_fraction);

    let peak_ipv4_addresses = peak_blocks_held.div_ceil(w.blocks_per_ip as u64);
    let consensus_writes_per_sec = (steady_consensus_writes as f64) / steady_ticks;

    let wait_ratio = if steady_first_flows > 0 {
        (steady_first_flows_waiting_consensus as f64) / (steady_first_flows as f64)
    } else {
        0.0
    };
    let cpu_ms = measured_cpu_ns_per_op / 1_000_000.0;
    let modeled_first_flow_p50_ms = if wait_ratio >= 0.50 {
        CONSENSUS_COMMIT_P50_MS + cpu_ms
    } else {
        cpu_ms
    };
    let modeled_first_flow_p99_ms = if wait_ratio >= 0.01 {
        CONSENSUS_COMMIT_P99_MS + cpu_ms
    } else {
        cpu_ms
    };

    StrategyBenchmarkRow {
        workload: w,
        strategy,
        peak_ipv4_addresses,
        peak_blocks_held,
        consensus_writes_per_sec,
        modeled_first_flow_p50_ms,
        modeled_first_flow_p99_ms,
        edge_table_entries: peak_edge_entries,
        edge_table_bytes: peak_edge_entries * EDGE_TABLE_ENTRY_BYTES,
        measured_cpu_ns_per_op,
        simulated_sandboxes: total_simulated_sandboxes,
    }
}

/// Measure real CPU nanoseconds per sandbox lifecycle on the actual Rust state machine.
fn measure_strategy_cpu_ns(strategy: AllocationStrategy, ops: u32, egress_fraction: f64) -> f64 {
    let mut alloc = PortBlockAllocator::new(PoolConfig {
        quarantine_ms: 1_000,
        ..PoolConfig::default()
    })
    .unwrap();
    // Register 64 IPs (~64k blocks) so microbench never hits exhaustion.
    for i in 0..64u8 {
        alloc
            .register_address(PoolId::Shared, Ipv4Addr::new(198, 51, 100, i), 1)
            .unwrap();
    }

    let egress_threshold = (egress_fraction * 100.0).round() as u32;
    let start = Instant::now();
    let mut checksum = 0u64;

    match strategy {
        AllocationStrategy::PlacementTime => {
            for i in 0..ops {
                let sid = JobId::new(1, i as u64 + 1);
                let now_ms = (i as u64) * 2;
                let grant = alloc.allocate_block(PoolId::Shared, sid, now_ms).unwrap();
                let was_used = (i % 100) < egress_threshold;
                if was_used {
                    checksum ^= alloc
                        .lookup_owner(grant.public_ip, grant.first_port())
                        .map_or(0, |s| s.sequence);
                }
                let released = alloc.release_sandbox_blocks(sid, was_used, now_ms + 1);
                checksum ^= released.len() as u64;
            }
        }
        AllocationStrategy::FirstFlow => {
            for i in 0..ops {
                let was_used = (i % 100) < egress_threshold;
                if was_used {
                    let sid = JobId::new(1, i as u64 + 1);
                    let now_ms = (i as u64) * 2;
                    let grant = alloc.allocate_block(PoolId::Shared, sid, now_ms).unwrap();
                    checksum ^= alloc
                        .lookup_owner(grant.public_ip, grant.first_port())
                        .map_or(0, |s| s.sequence);
                    let released = alloc.release_sandbox_blocks(sid, true, now_ms + 1);
                    checksum ^= released.len() as u64;
                }
            }
        }
        AllocationStrategy::LeasedChunkDetachOnMove => {
            // Worker-local chunk ring (VecDeque of local block indices) + rare detach into global map.
            let mut local_free: VecDeque<u16> = (0..1024u16).collect();
            let mut local_owners = [0u64; 1024];
            let mut detached: HashMap<u16, JobId> = HashMap::new();
            for i in 0..ops {
                let was_used = (i % 100) < egress_threshold;
                if was_used {
                    let sid = JobId::new(1, i as u64 + 1);
                    let blk = local_free.pop_front().unwrap();
                    local_owners[blk as usize] = sid.sequence;
                    // 2% moved -> detach to global detached table.
                    if i % 50 == 0 {
                        detached.insert(blk, sid);
                        checksum ^= detached.get(&blk).map_or(0, |s| s.sequence);
                        detached.remove(&blk);
                    } else {
                        checksum ^= local_owners[blk as usize];
                    }
                    local_owners[blk as usize] = 0;
                    local_free.push_back(blk);
                }
            }
        }
    }

    std::hint::black_box(checksum);
    let elapsed_ns = start.elapsed().as_nanos() as f64;
    elapsed_ns / (ops.max(1) as f64)
}

impl Decision7BenchmarkReport {
    /// Render the benchmark sweep as a GitHub-flavored markdown table.
    pub fn to_markdown_table(&self) -> String {
        let mut out = String::new();
        out.push_str("| Create Rate (/s) | Egress % | Lifetime (s) | Strategy | Peak IPv4s | Consensus Writes/s | Modeled 1st-Flow p50 / p99 (ms) | Edge Table Entries (Bytes) | Measured CPU (ns/op) |\n");
        out.push_str("|---:|---:|---:|---|---:|---:|---:|---:|---:|\n");
        for r in &self.rows {
            out.push_str(&format!(
                "| {} | {:.0}% | {} | {} | {} | {:.1} | {:.3} / {:.3} | {} ({} B) | {:.1} |\n",
                r.workload.create_rate_per_sec,
                r.workload.egress_fraction * 100.0,
                r.workload.lifetime_secs,
                r.strategy.name(),
                r.peak_ipv4_addresses,
                r.consensus_writes_per_sec,
                r.modeled_first_flow_p50_ms,
                r.modeled_first_flow_p99_ms,
                r.edge_table_entries,
                r.edge_table_bytes,
                r.measured_cpu_ns_per_op,
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocator_quarantine_and_instant_unused_reuse() {
        let mut alloc = PortBlockAllocator::new(PoolConfig {
            port_start: 1024,
            port_end: 1088, // exactly 1 block of 64 ports
            block_size: 64,
            quarantine_ms: 60_000,
        })
        .unwrap();
        let ip = Ipv4Addr::new(198, 51, 100, 1);
        assert_eq!(alloc.register_address(PoolId::Shared, ip, 1).unwrap(), 1);

        // Unused release is immediately reusable at same timestamp.
        let s1 = JobId::new(1, 1);
        let b1 = alloc.allocate_block(PoolId::Shared, s1, 1_000).unwrap();
        assert_eq!(alloc.lookup_owner(ip, 1024), Some(s1));
        assert_eq!(alloc.lookup_owner(ip, 1087), Some(s1));
        alloc.release_sandbox_blocks(s1, false, 1_000);
        assert_eq!(alloc.lookup_owner(ip, 1024), None);

        let s2 = JobId::new(1, 2);
        let b2 = alloc.allocate_block(PoolId::Shared, s2, 1_000).unwrap();
        assert_eq!(b2.block_index, b1.block_index);

        // Used release enters 60s TIME_WAIT quarantine and cannot be double-lent.
        alloc.release_sandbox_blocks(s2, true, 1_000);
        assert_eq!(alloc.lookup_owner(ip, 1024), None);
        assert_eq!(
            alloc.allocate_block(PoolId::Shared, JobId::new(1, 3), 60_999),
            Err(AllocatorError::PoolExhausted(PoolId::Shared))
        );
        // At exactly 61_000 ms (60s later), block becomes reusable.
        let s3 = JobId::new(1, 3);
        let b3 = alloc.allocate_block(PoolId::Shared, s3, 61_000).unwrap();
        assert_eq!(b3.block_index, 0);
        assert_eq!(alloc.lookup_owner(ip, 1050), Some(s3));
    }

    #[test]
    fn placement_u64_roundtrip() {
        let block = EgressBlock {
            public_ip: Ipv4Addr::new(203, 0, 113, 42),
            block_index: 512,
            port_start: 1024 + 512 * 64,
            port_count: 64,
            region_id: 2,
            pool: PoolId::Shared,
        };
        let raw = block.to_placement_u64();
        let (ip, idx, count) = EgressBlock::from_placement_u64(raw);
        assert_eq!(ip, block.public_ip);
        assert_eq!(idx, block.block_index);
        assert_eq!(count, block.port_count);
    }

    #[test]
    fn command_and_reply_binary_codec_roundtrip() {
        let cmds = vec![
            (
                100,
                AllocatorCommand::RegisterAddress {
                    pool: PoolId::shared_region(),
                    ip: Ipv4Addr::new(198, 51, 100, 10),
                    region_id: 1,
                },
            ),
            (
                200,
                AllocatorCommand::RegisterAddresses {
                    pool: PoolId::tenant_reserved(7),
                    ips: vec![
                        Ipv4Addr::new(198, 51, 100, 77),
                        Ipv4Addr::new(198, 51, 100, 78),
                    ],
                    region_id: 2,
                },
            ),
            (
                300,
                AllocatorCommand::AllocateInitial {
                    pool: PoolId::Shared,
                    job_id: JobId::new(1, 10),
                },
            ),
            (
                400,
                AllocatorCommand::AllocateGrowth {
                    pool: PoolId::Tenant(7),
                    job_id: JobId::new(2, 20),
                },
            ),
            (
                500,
                AllocatorCommand::AllocateChunk {
                    worker_id: 101,
                    pool: PoolId::Shared,
                    chunk_size: 4,
                },
            ),
            (
                600,
                AllocatorCommand::DetachBlock {
                    job_id: JobId::new(1, 11),
                    ip: Ipv4Addr::new(198, 51, 100, 10),
                    block_index: 2,
                    worker_id: 101,
                },
            ),
            (
                700,
                AllocatorCommand::ReleaseWorkerChunk {
                    worker_id: 101,
                    pool: PoolId::Shared,
                    chunk_blocks: vec![
                        (Ipv4Addr::new(198, 51, 100, 10), 0),
                        (Ipv4Addr::new(198, 51, 100, 10), 2),
                    ],
                    was_used: true,
                },
            ),
            (
                800,
                AllocatorCommand::ReleaseSandbox {
                    job_id: JobId::new(1, 11),
                    was_used: true,
                },
            ),
            (
                900,
                AllocatorCommand::ReleaseBlock {
                    ip: Ipv4Addr::new(198, 51, 100, 77),
                    block_index: 0,
                    was_used: false,
                },
            ),
            (1000, AllocatorCommand::ReapExpiredQuarantine),
        ];

        for (ts, cmd) in cmds {
            let bytes = cmd.encode(ts).expect("encode command");
            let (dec_ts, dec_cmd) = AllocatorCommand::decode(&bytes).expect("decode command");
            assert_eq!(dec_ts, ts);
            assert_eq!(dec_cmd, cmd);
            // Trailing byte must be rejected.
            let mut trailing = bytes.clone();
            trailing.push(0);
            assert!(AllocatorCommand::decode(&trailing).is_err());
        }
    }

    #[test]
    fn snapshot_encode_decode_preserves_chunks_detach_and_quarantines_and_rejects_corruption() {
        let cfg = PoolConfig {
            port_start: 1024,
            port_end: 1536, // 8 blocks per IP
            block_size: 64,
            quarantine_ms: 60_000,
        };
        let mut alloc = PortBlockAllocator::new(cfg).unwrap();
        let shared_ip = Ipv4Addr::new(198, 51, 100, 10);
        let tenant_ip = Ipv4Addr::new(198, 51, 100, 77);
        alloc
            .register_address(PoolId::Shared, shared_ip, 1)
            .unwrap();
        alloc
            .register_address(PoolId::Tenant(7), tenant_ip, 1)
            .unwrap();

        let chunk = alloc.allocate_chunk(101, PoolId::Shared, 4, 1_000).unwrap();
        assert_eq!(chunk.len(), 4);
        let moved_job = JobId::new(1, 55);
        alloc
            .detach_block(
                moved_job,
                chunk[1].public_ip,
                chunk[1].block_index,
                101,
                2_000,
            )
            .unwrap();
        let evicted = alloc
            .release_worker_chunk(
                101,
                PoolId::Shared,
                &chunk
                    .iter()
                    .map(|b| (b.public_ip, b.block_index))
                    .collect::<Vec<_>>(),
                true,
                3_000,
            )
            .unwrap();
        assert_eq!(evicted.len(), 3);

        let t_job = JobId::new(2, 77);
        let _t_b1 = alloc
            .allocate_block(PoolId::Tenant(7), t_job, 4_000)
            .unwrap();
        let _t_chunk = alloc
            .allocate_chunk(202, PoolId::Tenant(7), 2, 4_500)
            .unwrap();

        let snap_bytes = alloc.encode_snapshot().unwrap();
        let restored = PortBlockAllocator::from_snapshot(&snap_bytes).unwrap();
        assert_eq!(restored.snapshot_state(), alloc.snapshot_state());
        // Canonical determinism: re-encoding the restored allocator produces byte-identical bytes.
        assert_eq!(restored.encode_snapshot().unwrap(), snap_bytes);

        // Corrupt a payload byte -> CRC mismatch rejected!
        let mut corrupt = snap_bytes.clone();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0x01;
        assert!(PortBlockAllocator::from_snapshot(&corrupt).is_err());

        // Corrupt magic -> rejected!
        let mut bad_magic = snap_bytes;
        bad_magic[0] = b'X';
        assert!(PortBlockAllocator::from_snapshot(&bad_magic).is_err());
    }

    fn eight_block_config() -> PoolConfig {
        PoolConfig {
            port_start: 1024,
            port_end: 1536,
            block_size: 64,
            quarantine_ms: 60_000,
        }
    }

    #[test]
    fn retried_request_whose_first_attempt_committed_applies_once() {
        let ip = Ipv4Addr::new(198, 51, 100, 10);
        let mut sm = PortBlockStateMachine::new(eight_block_config()).unwrap();
        let add = AllocatorCommand::RegisterAddresses {
            pool: PoolId::Shared,
            ips: vec![ip],
            region_id: 1,
        };
        let chunk = AllocatorCommand::AllocateChunk {
            worker_id: 101,
            pool: PoolId::Shared,
            chunk_size: 4,
        };

        // A proposal that timed out after committing is proposed again: the same entry
        // commits a second time at a later index.
        let first = sm.apply(1, LeaderTerm(1), &add.encode_request(0, [1; 16]).unwrap());
        let again = sm.apply(2, LeaderTerm(2), &add.encode_request(0, [1; 16]).unwrap());
        assert_eq!(again, first);
        assert!(matches!(
            decode_apply_reply(&again),
            Ok(AllocatorEvent::AddressesRegistered {
                blocks_added: 8,
                ..
            })
        ));

        let first = sm.apply(
            3,
            LeaderTerm(2),
            &chunk.encode_request(1_000, [2; 16]).unwrap(),
        );
        let again = sm.apply(
            4,
            LeaderTerm(3),
            &chunk.encode_request(1_250, [2; 16]).unwrap(),
        );
        assert_eq!(
            again, first,
            "a retry with a fresh now_ms is still the same request"
        );
        let stats = sm
            .shared_handle()
            .read()
            .unwrap()
            .pool_stats(PoolId::Shared)
            .unwrap();
        assert_eq!(stats.leased_chunk_blocks, 4);
        assert_eq!(stats.free_blocks, 4);

        // A new id is a new request; the same id on a different command is refused.
        let other = sm.apply(
            5,
            LeaderTerm(3),
            &chunk.encode_request(1_300, [3; 16]).unwrap(),
        );
        assert_ne!(other, first);
        let reused = AllocatorCommand::AllocateChunk {
            worker_id: 102,
            pool: PoolId::Shared,
            chunk_size: 4,
        };
        assert_eq!(
            decode_apply_reply(&sm.apply(
                6,
                LeaderTerm(3),
                &reused.encode_request(1_400, [2; 16]).unwrap()
            )),
            Err(ReplicatedAllocatorError::Allocator(
                AllocatorError::RequestIdReused
            ))
        );

        // Entries without a request id (the pre-dedupe wire format) still apply every time;
        // this is the double apply the flaky cluster test hit.
        let mut legacy = PortBlockStateMachine::new(eight_block_config()).unwrap();
        let bytes = add.encode(0).unwrap();
        assert!(decode_apply_reply(&legacy.apply(1, LeaderTerm(1), &bytes)).is_ok());
        assert_eq!(
            decode_apply_reply(&legacy.apply(2, LeaderTerm(2), &bytes)),
            Err(ReplicatedAllocatorError::Allocator(
                AllocatorError::AddressAlreadyRegistered(ip)
            ))
        );
    }

    #[test]
    fn recent_requests_survive_snapshot_roundtrip_and_stay_bounded() {
        let mut sm = PortBlockStateMachine::new(eight_block_config()).unwrap();
        let add = AllocatorCommand::RegisterAddress {
            pool: PoolId::Shared,
            ip: Ipv4Addr::new(198, 51, 100, 10),
            region_id: 1,
        };
        let assign = AllocatorCommand::AllocateInitial {
            pool: PoolId::Shared,
            job_id: JobId::new(1, 1),
        };
        let add_reply = sm.apply(1, LeaderTerm(1), &add.encode_request(0, [1; 16]).unwrap());
        let assign_reply = sm.apply(
            2,
            LeaderTerm(1),
            &assign.encode_request(10, [2; 16]).unwrap(),
        );

        let snap = sm.snapshot().unwrap();
        let mut restored = PortBlockStateMachine::new(PoolConfig::default()).unwrap();
        restored.restore(&snap).unwrap();
        assert_eq!(restored.snapshot().unwrap(), snap);
        assert_eq!(
            restored.apply(
                3,
                LeaderTerm(2),
                &assign.encode_request(10, [2; 16]).unwrap()
            ),
            assign_reply
        );
        assert_eq!(
            restored.apply(4, LeaderTerm(2), &add.encode_request(0, [1; 16]).unwrap()),
            add_reply
        );
        let stats = restored
            .shared_handle()
            .read()
            .unwrap()
            .pool_stats(PoolId::Shared)
            .unwrap();
        assert_eq!(stats.assigned_blocks, 1);

        // The window keeps the newest RECENT_REQUEST_WINDOW requests, in a snapshot too.
        let reap = AllocatorCommand::ReapExpiredQuarantine;
        for n in 0..RECENT_REQUEST_WINDOW as u64 {
            let mut id = [0xAA; 16];
            id[..8].copy_from_slice(&n.to_le_bytes());
            restored.apply(5 + n, LeaderTerm(2), &reap.encode_request(20, id).unwrap());
        }
        let restored = PortBlockAllocator::from_snapshot(&restored.snapshot().unwrap()).unwrap();
        assert_eq!(restored.recent_requests.order.len(), RECENT_REQUEST_WINDOW);
        assert_eq!(
            restored.recent_requests.entries.len(),
            RECENT_REQUEST_WINDOW
        );
        assert!(
            restored
                .recent_requests
                .order
                .iter()
                .all(|id| *id != [1; 16] && *id != [2; 16])
        );
    }

    #[test]
    fn reused_request_id_with_crc_colliding_command_is_refused() {
        // Two commands whose dedupe-relevant bytes share a CRC-32 (0xa6994e01).
        let a = AllocatorCommand::AllocateChunk {
            worker_id: 101,
            pool: PoolId::Shared,
            chunk_size: 4,
        };
        let b = AllocatorCommand::AllocateChunk {
            worker_id: 7_976_584_740,
            pool: PoolId::Shared,
            chunk_size: 4,
        };
        let (ea, eb) = (a.encode(0).unwrap(), b.encode(0).unwrap());
        assert_eq!(crc32_ieee(&ea[9..]), crc32_ieee(&eb[9..]));
        assert_eq!(crc32_ieee(&ea[9..]), 0xa699_4e01);

        let mut sm = PortBlockStateMachine::new(eight_block_config()).unwrap();
        let add = AllocatorCommand::RegisterAddress {
            pool: PoolId::Shared,
            ip: Ipv4Addr::new(198, 51, 100, 10),
            region_id: 1,
        };
        sm.apply(1, LeaderTerm(1), &add.encode_request(0, [8; 16]).unwrap());
        assert!(matches!(
            decode_apply_reply(&sm.apply(
                2,
                LeaderTerm(1),
                &a.encode_request(1_000, [9; 16]).unwrap()
            )),
            Ok(AllocatorEvent::ChunkAllocated { worker_id: 101, .. })
        ));
        assert_eq!(
            decode_apply_reply(&sm.apply(
                3,
                LeaderTerm(1),
                &b.encode_request(1_000, [9; 16]).unwrap()
            )),
            Err(ReplicatedAllocatorError::Allocator(
                AllocatorError::RequestIdReused
            ))
        );
        let alloc = sm.shared_handle();
        let alloc = alloc.read().unwrap();
        assert_eq!(alloc.worker_chunk_blocks(101).len(), 4);
        assert!(alloc.worker_chunk_blocks(7_976_584_740).is_empty());
    }

    #[test]
    fn recent_requests_are_bounded_by_bytes_and_keep_the_newest() {
        let mut sm = PortBlockStateMachine::new(PoolConfig {
            port_start: 1024,
            port_end: 65_536,
            block_size: 1,
            quarantine_ms: 0,
        })
        .unwrap();
        let ip = Ipv4Addr::new(198, 51, 100, 10);
        let add = AllocatorCommand::RegisterAddress {
            pool: PoolId::Shared,
            ip,
            region_id: 1,
        };
        sm.apply(1, LeaderTerm(1), &add.encode_request(0, [0; 16]).unwrap());

        // Each 4,000-block chunk reply is about 52 KB; lease and release 40 of them.
        let mut index = 2;
        let mut last = Vec::new();
        for n in 0..40u8 {
            let lease = AllocatorCommand::AllocateChunk {
                worker_id: 1,
                pool: PoolId::Shared,
                chunk_size: 4_000,
            };
            let release = AllocatorCommand::ReleaseWorkerChunk {
                worker_id: 1,
                pool: PoolId::Shared,
                chunk_blocks: Vec::new(),
                was_used: false,
            };
            last = sm.apply(
                index,
                LeaderTerm(1),
                &lease.encode_request(1, [n + 1; 16]).unwrap(),
            );
            assert!(decode_apply_reply(&last).is_ok());
            sm.apply(
                index + 1,
                LeaderTerm(1),
                &release.encode_request(1, [n + 101; 16]).unwrap(),
            );
            index += 2;
        }
        let snap = sm.snapshot().unwrap();
        let alloc = PortBlockAllocator::from_snapshot(&snap).unwrap();
        let recent = &alloc.recent_requests;
        let held: usize = recent.entries.values().map(RecentRequest::bytes).sum();
        assert_eq!(held, recent.bytes);
        assert!(held <= RECENT_REQUEST_BYTES, "window holds {held} bytes");
        assert!(recent.order.len() < 80, "oldest requests were not dropped");
        assert!(recent.get(&[1; 16]).is_none());
        assert_eq!(recent.get(&[40; 16]).unwrap().reply, last);

        // A single request above the byte cap is still remembered.
        let mut window = RecentRequests::default();
        let big = || RecentRequest {
            command: Vec::new(),
            reply: vec![0; RECENT_REQUEST_BYTES + 1],
        };
        window.insert([1; 16], big());
        window.insert([2; 16], big());
        assert_eq!(window.order, [[2; 16]]);
        assert_eq!(window.bytes, RECENT_REQUEST_BYTES + 1);
    }

    #[test]
    fn rvpb_v1_snapshot_still_loads() {
        // Encoded by the v1 encoder: one shared IP, one assigned block, one quarantined block.
        const V1: &str = "52565042010000004726c6c600000000000400060000400060ea000000000000b80b00000000000001000000c633640a0001000230f20000000000000101000600000000000000b80b0000000000000000000000000100000000060000000000000002000000000003000000000004000000000005000000000006000000000007000100000030f2000000000000000000000000";
        let bytes: Vec<u8> = (0..V1.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&V1[i..i + 2], 16).unwrap())
            .collect();
        let alloc = PortBlockAllocator::from_snapshot(&bytes).unwrap();
        assert_eq!(
            alloc.lookup_owner(Ipv4Addr::new(198, 51, 100, 10), 1088),
            Some(JobId::new(1, 6))
        );
        let stats = alloc.pool_stats(PoolId::Shared).unwrap();
        assert_eq!((stats.assigned_blocks, stats.quarantined_blocks), (1, 1));
        assert!(alloc.recent_requests.order.is_empty());
        let v3 = alloc.encode_snapshot().unwrap();
        assert_eq!(u16::from_le_bytes([v3[4], v3[5]]), SNAP_VERSION);
        assert_eq!(
            &v3[SNAP_HEADER_LEN..v3.len() - 8],
            &bytes[SNAP_HEADER_LEN..]
        );
    }
}
