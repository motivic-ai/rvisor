use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::net::Ipv4Addr;

use rvisor_protocol::{JobId, ProjectId, RequestId, WorkerId};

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
    Tenant(ProjectId),
}

impl PoolId {
    /// Alias constructor for the regional shared public IPv4 egress pool.
    pub const fn shared_region() -> Self {
        Self::Shared
    }

    /// Alias constructor for a tenant-reserved static public IPv4 egress pool.
    pub const fn tenant_reserved(tenant_id: ProjectId) -> Self {
        Self::Tenant(tenant_id)
    }
}

/// Configuration for port slicing and quarantine within [`super::PortBlockAllocator`].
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

/// Deterministic commands applied to [`super::PortBlockAllocator`] (suitable for replicated log replay).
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

/// Errors produced by [`super::PortBlockAllocator`].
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

/// Current ownership state of a `(public_ipv4, port)` slot inside [`super::PortBlockAllocator`].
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

/// Canonical point-in-time read-only state summary of [`super::PortBlockAllocator`].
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
pub(super) enum SlotState {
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

pub(super) struct RegisteredAddress {
    pub(super) ip: Ipv4Addr,
    pub(super) pool: PoolId,
    pub(super) region_id: u16,
    pub(super) slots: Vec<SlotState>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) struct SlotRef {
    pub(super) addr_idx: usize,
    pub(super) block_idx: u16,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) struct QuarantineEntry {
    pub(super) expires_at_ms: u64,
    pub(super) slot: SlotRef,
}

#[derive(Default)]
pub(super) struct PoolState {
    pub(super) ip_count: usize,
    pub(super) total_blocks: usize,
    pub(super) assigned_blocks: usize,
    pub(super) leased_chunk_blocks: usize,
    pub(super) free_queue: VecDeque<SlotRef>,
    pub(super) quarantine_queue: VecDeque<QuarantineEntry>,
    pub(super) draining_ips: HashSet<Ipv4Addr>,
}

/// How many recent replicated requests [`super::PortBlockStateMachine`] remembers for retry dedupe.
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
pub(super) struct RecentRequest {
    pub(super) command: Vec<u8>,
    pub(super) reply: Vec<u8>,
}

impl RecentRequest {
    pub(super) fn bytes(&self) -> usize {
        self.command.len() + self.reply.len()
    }
}

/// FIFO window of the most recent replicated requests, bounded by count and bytes.
#[derive(Default)]
pub(super) struct RecentRequests {
    pub(super) order: VecDeque<RequestId>,
    pub(super) entries: HashMap<RequestId, RecentRequest>,
    pub(super) bytes: usize,
}

impl RecentRequests {
    pub(super) fn get(&self, id: &RequestId) -> Option<&RecentRequest> {
        self.entries.get(id)
    }

    pub(super) fn insert(&mut self, id: RequestId, entry: RecentRequest) {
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
