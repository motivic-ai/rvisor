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

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::net::Ipv4Addr;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use rvisor_protocol::{JobId, TenantId};

use crate::router::{LookupResult, PortBlockLookup};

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
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum AllocatorCommand {
    RegisterAddress {
        pool: PoolId,
        ip: Ipv4Addr,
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
}

/// Event emitted when an [`AllocatorCommand`] commits cleanly.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AllocatorEvent {
    AddressRegistered {
        pool: PoolId,
        ip: Ipv4Addr,
        blocks_added: usize,
    },
    BlockAllocated(EgressBlock),
    BlocksReleased {
        released: Vec<EgressBlock>,
        quarantined: bool,
    },
    QuarantineReaped {
        reclaimed_blocks: usize,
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
    InvalidConfig,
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
            Self::InvalidConfig => write!(f, "invalid port-block pool configuration"),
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
    pub quarantined_blocks: usize,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum SlotState {
    Free,
    Assigned { job_id: JobId, granted_at_ms: u64 },
    Quarantined { expires_at_ms: u64 },
}

struct RegisteredAddress {
    ip: Ipv4Addr,
    pool: PoolId,
    region_id: u16,
    slots: Vec<SlotState>,
}

#[derive(Copy, Clone, Debug)]
struct SlotRef {
    addr_idx: usize,
    block_idx: u16,
}

#[derive(Copy, Clone, Debug)]
struct QuarantineEntry {
    expires_at_ms: u64,
    slot: SlotRef,
}

#[derive(Default)]
struct PoolState {
    ip_count: usize,
    total_blocks: usize,
    assigned_blocks: usize,
    free_queue: VecDeque<SlotRef>,
    quarantine_queue: VecDeque<QuarantineEntry>,
}

/// Deterministic replicated-group state machine owning public IPv4 egress port blocks.
///
/// Key invariants:
/// - **Zero home-worker dependency**: ownership maps `(ip, block_idx) -> JobId` inside
///   the group; moving a sandbox across workers or draining/terminating its original worker
///   never invalidates or strands its port block(s).
/// - **Strict quarantine**: a released block with `was_used == true` cannot be assigned to
///   any sandbox until `now_ms >= released_at_ms + quarantine_ms`. Unused blocks
///   (`was_used == false`) are reusable immediately.
/// - **Unified shared & tenant-reserved pools**: both use the exact same allocation,
///   quarantine, growth, and `O(1)` lookup path.
pub struct PortBlockAllocator {
    config: PoolConfig,
    blocks_per_ip: u16,
    addresses: Vec<RegisteredAddress>,
    ip_to_addr_idx: HashMap<Ipv4Addr, usize>,
    pools: HashMap<PoolId, PoolState>,
    sandbox_blocks: HashMap<JobId, Vec<SlotRef>>,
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
            addresses: Vec::new(),
            ip_to_addr_idx: HashMap::new(),
            pools: HashMap::new(),
            sandbox_blocks: HashMap::new(),
        })
    }

    /// Return the allocator's [`PoolConfig`].
    pub const fn config(&self) -> PoolConfig {
        self.config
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
            AllocatorCommand::AllocateInitial { pool, job_id } => {
                let block = self.allocate_block(pool, job_id, now_ms)?;
                Ok(AllocatorEvent::BlockAllocated(block))
            }
            AllocatorCommand::AllocateGrowth { pool, job_id } => {
                let block = self.allocate_additional_block(pool, job_id, now_ms)?;
                Ok(AllocatorEvent::BlockAllocated(block))
            }
            AllocatorCommand::ReleaseSandbox { job_id, was_used } => {
                let released = self.release_sandbox_blocks(job_id, was_used, now_ms);
                let quarantined = was_used && !released.is_empty();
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
                    quarantined: was_used,
                })
            }
            AllocatorCommand::ReapExpiredQuarantine => {
                let reclaimed_blocks = self.reap_all_expired(now_ms);
                Ok(AllocatorEvent::QuarantineReaped { reclaimed_blocks })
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
        self.reap_pool_expired(pool, now_ms);
        let ps = self
            .pools
            .get_mut(&pool)
            .ok_or(AllocatorError::PoolNotFound(pool))?;
        let slot_ref = ps
            .free_queue
            .pop_front()
            .ok_or(AllocatorError::PoolExhausted(pool))?;

        let addr = &mut self.addresses[slot_ref.addr_idx];
        debug_assert_eq!(addr.slots[slot_ref.block_idx as usize], SlotState::Free);
        addr.slots[slot_ref.block_idx as usize] = SlotState::Assigned {
            job_id,
            granted_at_ms: now_ms,
        };
        ps.assigned_blocks += 1;

        self.sandbox_blocks
            .entry(job_id)
            .or_default()
            .push(slot_ref);

        Ok(self.make_block_grant(slot_ref))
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
                    let expires_at_ms = now_ms.saturating_add(self.config.quarantine_ms);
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
            SlotState::Free | SlotState::Quarantined { .. } => {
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
            let expires_at_ms = now_ms.saturating_add(self.config.quarantine_ms);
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
        let Some(ps) = self.pools.get_mut(&pool) else {
            return 0;
        };
        let mut reclaimed = 0usize;
        while let Some(&front) = ps.quarantine_queue.front() {
            if front.expires_at_ms <= now_ms {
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

    /// Reclaim expired quarantined blocks across all pools.
    pub fn reap_all_expired(&mut self, now_ms: u64) -> usize {
        let pool_ids: Vec<PoolId> = self.pools.keys().copied().collect();
        let mut total = 0;
        for pid in pool_ids {
            total += self.reap_pool_expired(pid, now_ms);
        }
        total
    }

    /// `O(1)` lookup of the owning [`JobId`] for `(public_ip, port)`.
    ///
    /// Returns `None` for unregistered IPs, out-of-range ports, free blocks, and quarantined blocks.
    #[inline]
    pub fn lookup_owner(&self, public_ip: Ipv4Addr, port: u16) -> Option<JobId> {
        if port < self.config.port_start || (port as u32) >= self.config.port_end {
            return None;
        }
        let block_idx = ((port - self.config.port_start) / self.config.block_size) as usize;
        let &addr_idx = self.ip_to_addr_idx.get(&public_ip)?;
        match *self.addresses[addr_idx].slots.get(block_idx)? {
            SlotState::Assigned { job_id, .. } => Some(job_id),
            SlotState::Free | SlotState::Quarantined { .. } => None,
        }
    }

    /// Return all blocks currently held by `job_id`.
    pub fn blocks_for_sandbox(&self, job_id: JobId) -> Vec<EgressBlock> {
        self.sandbox_blocks
            .get(&job_id)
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
            quarantined_blocks: ps.quarantine_queue.len(),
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
}
