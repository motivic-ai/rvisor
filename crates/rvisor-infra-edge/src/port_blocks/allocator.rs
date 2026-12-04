use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::sync::{Arc, RwLock};

use rvisor_protocol::{JobId, WorkerId};

use crate::router::{LookupResult, PortBlockLookup};

use super::types::{
    AllocatorCommand, AllocatorError, AllocatorEvent, EgressBlock, PoolConfig, PoolId, PoolState,
    QuarantineEntry, RecentRequests, RegisteredAddress, SlotRef, SlotState,
};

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
    pub(super) config: PoolConfig,
    pub(super) blocks_per_ip: u16,
    pub(super) last_time_ms: u64,
    pub(super) addresses: Vec<RegisteredAddress>,
    pub(super) ip_to_addr_idx: HashMap<Ipv4Addr, usize>,
    pub(super) pools: HashMap<PoolId, PoolState>,
    pub(super) sandbox_blocks: HashMap<JobId, Vec<SlotRef>>,
    pub(super) worker_chunks: HashMap<WorkerId, Vec<SlotRef>>,
    pub(super) recent_requests: RecentRequests,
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
    pub(super) fn advance_clock(&mut self, now_ms: u64) -> u64 {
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

    pub(super) fn reap_pool_expired_inner(&mut self, pool: PoolId, effective_now: u64) -> usize {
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

    pub(super) fn make_block_grant(&self, slot: SlotRef) -> EgressBlock {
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
