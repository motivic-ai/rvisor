use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::Ipv4Addr;

use rvisor_protocol::{JobId, RequestId, WorkerId};

use super::allocator::PortBlockAllocator;
use super::codec::{
    BinReader, SLOT_TAG_ASSIGNED, SLOT_TAG_FREE, SLOT_TAG_LEASED_CHUNK, SLOT_TAG_QUARANTINED,
    SNAP_HEADER_LEN, SNAP_MAGIC, SNAP_VERSION, crc32_ieee, encode_pool_id,
};
use super::types::{
    AllocatorError, EgressBlock, IpDrainStatus, PoolConfig, PoolId, PoolState, PoolStats,
    PortBlockSnapshot, QuarantineEntry, RecentRequest, RecentRequests, RegisteredAddress,
    SlotOwner, SlotRef, SlotState,
};

impl PortBlockAllocator {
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
        if version != SNAP_VERSION {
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
        let count = r.read_u32()? as usize;
        if count > r.remaining() / 24 {
            return Err("port-block snapshot recent request count exceeds remaining bytes".into());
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

        let drain_count = r.read_u32()? as usize;
        if drain_count > r.remaining() / 5 {
            return Err("port-block snapshot draining IP count exceeds remaining bytes".into());
        }
        for _ in 0..drain_count {
            let pid = r.read_pool_id()?;
            let ip = r.read_ipv4()?;
            let &addr_idx = ip_to_addr_idx
                .get(&ip)
                .ok_or_else(|| format!("port-block snapshot draining IP {ip} is not registered"))?;
            if addresses[addr_idx].pool != pid {
                return Err(format!(
                    "port-block snapshot draining IP {ip} pool mismatch"
                ));
            }
            let ps = pools
                .get_mut(&pid)
                .ok_or_else(|| format!("port-block snapshot draining IP pool {pid:?} not found"))?;
            if !ps.draining_ips.insert(ip) {
                return Err(format!("duplicate draining IP {ip} in port-block snapshot"));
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
}
