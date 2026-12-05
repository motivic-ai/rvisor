//! Columnar 64-byte/worker Structure-of-Arrays (SoA) worker table (`M5 C3`).
//!
//! Each worker's placement state fits in a fixed 64-byte [`WorkerRow`] and is stored
//! in 13 parallel typed SoA columns backed by a contiguous `64 * W`-byte SoA buffer
//! so the WebAssembly plugin host copies the entire worker table into linear memory
//! with a single `copy_from_slice` per batch (`~1.28 MiB` for 20,000 workers).
//!
//! Layout of the contiguous SoA buffer (`64 * W` bytes, zero padding, 8-byte aligned):
//! - `0 * W .. 4 * W`:   `free_cpu_millis: [u32; W]` (mutable scratch prefix)
//! - `4 * W .. 8 * W`:   `free_memory_mib: [u32; W]` (mutable scratch prefix)
//! - `8 * W .. 12 * W`:  `active_jobs: [u32; W]` (mutable scratch prefix)
//! - `12 * W .. 16 * W`: `total_cpu_millis: [u32; W]`
//! - `16 * W .. 20 * W`: `total_memory_mib: [u32; W]`
//! - `20 * W .. 24 * W`: `shape_class: [u32; W]`
//! - `24 * W .. 28 * W`: `vpc_id: [u32; W]`
//! - `28 * W .. 32 * W`: `az_id: [u32; W]`
//! - `32 * W .. 36 * W`: `reclaim_notice_ms: [u32; W]`
//! - `36 * W .. 40 * W`: `region_flags: [u32; W]` (`region_id: u16 | flags: u16`)
//! - `40 * W .. 48 * W`: `worker_id: [u64; W]` (always 8-byte aligned: `40 * W % 8 == 0`)
//! - `48 * W .. 56 * W`: `lease_term: [u64; W]`
//! - `56 * W .. 64 * W`: `last_telemetry_ms: [u64; W]`

mod gpu;
mod row;
mod soa;

use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use rvisor_protocol::{GpuKind, GpuTopologySummary, ShapeClassId, WorkerId};

use crate::gpu_class::{GpuClassInterner, WorkerGpuSlot};

pub use row::{
    DEFAULT_JOIN_SHAPE_CLASS, MAX_REMEMBERED_LOCALITIES, REGION_FLAG_DRAINING,
    REGION_FLAG_HOST_ELIGIBLE, REGION_FLAG_RECLAIMABLE, SoaColumnOffsets,
    WORKER_SOA_MUTABLE_STRIDE_BYTES, WORKER_SOA_STRIDE_BYTES, WorkerHostMeta, WorkerLocality,
    WorkerRow, pack_region_flags,
};

/// Columnar 64-byte/worker Structure-of-Arrays worker table owned by a scheduler shard.
#[derive(Clone, Debug, Default)]
pub struct WorkerTable {
    // Mutable hot prefix (12 B/worker)
    pub free_cpu_millis: Vec<u32>,
    pub free_memory_mib: Vec<u32>,
    pub active_jobs: Vec<u32>,
    // Read-mostly u32 columns (28 B/worker)
    pub total_cpu_millis: Vec<u32>,
    pub total_memory_mib: Vec<u32>,
    pub shape_class: Vec<ShapeClassId>,
    pub vpc_id: Vec<u32>,
    pub az_id: Vec<u32>,
    pub reclaim_notice_ms: Vec<u32>,
    pub region_flags: Vec<u32>,
    // Read-mostly u64 columns (24 B/worker)
    pub worker_id: Vec<WorkerId>,
    pub lease_term: Vec<u64>,
    pub last_telemetry_ms: Vec<u64>,
    // Host-only guardrail/liveness metadata
    pub host_meta: Vec<WorkerHostMeta>,
    // Interned GPU slot classes and per-worker GPU inventory (parallel to `host_meta`)
    gpu_classes: GpuClassInterner,
    worker_gpu_slots: Vec<Vec<WorkerGpuSlot>>,
    worker_gpu_count: Vec<u16>,
    worker_gpu_topology: Vec<GpuTopologySummary>,
    worker_vivid_view_digest: Vec<[u8; 32]>,
    worker_vivid_cpu_tags: Vec<Vec<String>>,
    pub(crate) gpu_jobs: HashMap<WorkerId, Vec<(GpuKind, u16)>>,
    // O(1) lookup by worker_id
    id_to_index: HashMap<WorkerId, usize>,
    // Bounded offline/historical locality memory surviving worker drain/eviction (M5 Demo 5)
    remembered_locality: HashMap<WorkerId, WorkerLocality>,
    remembered_order: VecDeque<WorkerId>,
    // Pre-packed contiguous `64 * W` SoA buffer for single-memcpy Wasm refresh
    soa_bytes: Vec<u8>,
    soa_dirty: bool,
    mutable_dirty: bool,
    // Set whenever host eligibility inputs change (`upsert`, `set_draining`, `set_lease_expires_at`,
    // `apply_telemetry_snapshot`) and cleared ONLY by `refresh_host_eligibility`.
    eligibility_dirty: bool,
    // Earliest active lease expiration among host-eligible workers (O(1) fast-path check).
    earliest_eligible_lease_expiry: Option<Instant>,
    // Dense indices of reclaimable workers (for fast O(reclaimable) OnDemand scrubbing).
    reclaimable_indices: Vec<usize>,
}

impl WorkerTable {
    /// Create an empty [`WorkerTable`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Create an empty [`WorkerTable`] with pre-allocated column capacity for `cap` workers.
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            free_cpu_millis: Vec::with_capacity(cap),
            free_memory_mib: Vec::with_capacity(cap),
            active_jobs: Vec::with_capacity(cap),
            total_cpu_millis: Vec::with_capacity(cap),
            total_memory_mib: Vec::with_capacity(cap),
            shape_class: Vec::with_capacity(cap),
            vpc_id: Vec::with_capacity(cap),
            az_id: Vec::with_capacity(cap),
            reclaim_notice_ms: Vec::with_capacity(cap),
            region_flags: Vec::with_capacity(cap),
            worker_id: Vec::with_capacity(cap),
            lease_term: Vec::with_capacity(cap),
            last_telemetry_ms: Vec::with_capacity(cap),
            host_meta: Vec::with_capacity(cap),
            gpu_classes: GpuClassInterner::new(),
            worker_gpu_slots: Vec::with_capacity(cap),
            worker_gpu_count: Vec::with_capacity(cap),
            worker_gpu_topology: Vec::with_capacity(cap),
            worker_vivid_view_digest: Vec::with_capacity(cap),
            worker_vivid_cpu_tags: Vec::with_capacity(cap),
            gpu_jobs: HashMap::new(),
            id_to_index: HashMap::with_capacity(cap),
            remembered_locality: HashMap::new(),
            remembered_order: VecDeque::new(),
            soa_bytes: Vec::with_capacity(cap * WORKER_SOA_STRIDE_BYTES),
            soa_dirty: false,
            mutable_dirty: false,
            eligibility_dirty: false,
            earliest_eligible_lease_expiry: None,
            reclaimable_indices: Vec::new(),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.worker_id.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.worker_id.is_empty()
    }

    /// Total byte size of the contiguous 64-byte/worker SoA table.
    #[inline]
    pub fn soa_byte_len(&self) -> usize {
        self.len() * WORKER_SOA_STRIDE_BYTES
    }

    /// Look up the dense column index for `worker_id` in O(1).
    #[inline]
    pub fn index_of(&self, worker_id: WorkerId) -> Option<usize> {
        self.id_to_index.get(&worker_id).copied()
    }

    /// Look up a worker's locality coordinates, even if the worker has since disconnected
    /// (supporting sticky restore `worker -> VPC -> AZ -> region` fallback).
    #[inline]
    pub fn locality_of(&self, worker_id: WorkerId) -> Option<WorkerLocality> {
        if let Some(idx) = self.id_to_index.get(&worker_id).copied() {
            return Some(WorkerLocality {
                region_id: (self.region_flags[idx] & 0xFFFF) as u16,
                az_id: self.az_id[idx],
                vpc_id: self.vpc_id[idx],
            });
        }
        self.remembered_locality.get(&worker_id).copied()
    }

    /// Number of offline/historical worker localities currently retained in the bounded cache.
    #[inline]
    pub fn remembered_locality_len(&self) -> usize {
        self.remembered_locality.len()
    }

    /// Remember locality coordinates for an offline/historical worker ID (bounded to
    /// [`MAX_REMEMBERED_LOCALITIES`] with FIFO eviction).
    pub fn remember_locality(&mut self, worker_id: WorkerId, locality: WorkerLocality) {
        if worker_id == 0 {
            return;
        }
        if let Some(existing) = self.remembered_locality.get_mut(&worker_id) {
            *existing = locality;
            return;
        }
        while self.remembered_locality.len() >= MAX_REMEMBERED_LOCALITIES {
            let Some(evicted) = self.remembered_order.pop_front() else {
                break;
            };
            self.remembered_locality.remove(&evicted);
        }
        self.remembered_locality.insert(worker_id, locality);
        self.remembered_order.push_back(worker_id);
    }

    /// Insert or update a worker row and its host metadata in O(1).
    pub fn upsert(&mut self, row: WorkerRow, meta: WorkerHostMeta) -> usize {
        let now = Instant::now();
        let eligible = meta.passes_host_liveness_and_guardrails(row.is_draining(), now);
        let packed_flags = row.pack_region_flags(eligible);

        if let Some(&idx) = self.id_to_index.get(&row.worker_id) {
            self.free_cpu_millis[idx] = row.free_cpu_millis;
            self.free_memory_mib[idx] = row.free_memory_mib;
            self.active_jobs[idx] = row.active_jobs;
            self.total_cpu_millis[idx] = row.total_cpu_millis;
            self.total_memory_mib[idx] = row.total_memory_mib;
            self.shape_class[idx] = row.shape_class;
            self.vpc_id[idx] = row.vpc_id;
            self.az_id[idx] = row.az_id;
            self.reclaim_notice_ms[idx] = row.reclaim_notice_ms;
            self.region_flags[idx] = packed_flags;
            self.worker_id[idx] = row.worker_id;
            self.lease_term[idx] = row.lease_term;
            self.last_telemetry_ms[idx] = row.last_telemetry_ms;
            self.host_meta[idx] = meta;
            self.soa_dirty = true;
            self.eligibility_dirty = true;
            return idx;
        }

        let idx = self.worker_id.len();
        self.free_cpu_millis.push(row.free_cpu_millis);
        self.free_memory_mib.push(row.free_memory_mib);
        self.active_jobs.push(row.active_jobs);
        self.total_cpu_millis.push(row.total_cpu_millis);
        self.total_memory_mib.push(row.total_memory_mib);
        self.shape_class.push(row.shape_class);
        self.vpc_id.push(row.vpc_id);
        self.az_id.push(row.az_id);
        self.reclaim_notice_ms.push(row.reclaim_notice_ms);
        self.region_flags.push(packed_flags);
        self.worker_id.push(row.worker_id);
        self.lease_term.push(row.lease_term);
        self.last_telemetry_ms.push(row.last_telemetry_ms);
        self.host_meta.push(meta);
        self.worker_gpu_slots.push(Vec::new());
        self.worker_gpu_count.push(0);
        self.worker_gpu_topology.push(GpuTopologySummary::default());
        self.worker_vivid_view_digest.push([0; 32]);
        self.worker_vivid_cpu_tags.push(Vec::new());
        self.id_to_index.insert(row.worker_id, idx);
        self.soa_dirty = true;
        self.eligibility_dirty = true;
        idx
    }

    /// Remove a worker in O(1) via swap-remove while preserving its remembered locality.
    pub fn remove(&mut self, worker_id: WorkerId) -> Option<WorkerRow> {
        let idx = self.id_to_index.remove(&worker_id)?;
        let removed = self.row(idx);
        self.remember_locality(worker_id, removed.locality());
        let last = self.worker_id.len() - 1;

        self.free_cpu_millis.swap_remove(idx);
        self.free_memory_mib.swap_remove(idx);
        self.active_jobs.swap_remove(idx);
        self.total_cpu_millis.swap_remove(idx);
        self.total_memory_mib.swap_remove(idx);
        self.shape_class.swap_remove(idx);
        self.vpc_id.swap_remove(idx);
        self.az_id.swap_remove(idx);
        self.reclaim_notice_ms.swap_remove(idx);
        self.region_flags.swap_remove(idx);
        self.worker_id.swap_remove(idx);
        self.lease_term.swap_remove(idx);
        self.last_telemetry_ms.swap_remove(idx);
        self.host_meta.swap_remove(idx);
        self.worker_gpu_slots.swap_remove(idx);
        self.worker_gpu_count.swap_remove(idx);
        self.worker_gpu_topology.swap_remove(idx);
        self.worker_vivid_view_digest.swap_remove(idx);
        self.worker_vivid_cpu_tags.swap_remove(idx);

        if idx != last {
            let moved_id = self.worker_id[idx];
            self.id_to_index.insert(moved_id, idx);
        }
        self.soa_dirty = true;
        Some(removed)
    }

    /// Reconstruct the 64-byte [`WorkerRow`] at dense index `idx`.
    pub fn row(&self, idx: usize) -> WorkerRow {
        let rf = self.region_flags[idx];
        WorkerRow {
            worker_id: self.worker_id[idx],
            lease_term: self.lease_term[idx],
            last_telemetry_ms: self.last_telemetry_ms[idx],
            shape_class: self.shape_class[idx],
            az_id: self.az_id[idx],
            vpc_id: self.vpc_id[idx],
            reclaim_notice_ms: self.reclaim_notice_ms[idx],
            free_cpu_millis: self.free_cpu_millis[idx],
            free_memory_mib: self.free_memory_mib[idx],
            total_cpu_millis: self.total_cpu_millis[idx],
            total_memory_mib: self.total_memory_mib[idx],
            active_jobs: self.active_jobs[idx],
            region_id: (rf & 0xFFFF) as u16,
            reclaimable: u8::from((rf & REGION_FLAG_RECLAIMABLE) != 0),
            draining: u8::from((rf & REGION_FLAG_DRAINING) != 0),
        }
    }

    /// Reconstruct the 64-byte [`WorkerRow`] for `worker_id`, if present.
    pub fn row_by_id(&self, worker_id: WorkerId) -> Option<WorkerRow> {
        self.index_of(worker_id).map(|idx| self.row(idx))
    }

    /// Snapshot all rows sorted by `worker_id`.
    pub fn rows_sorted(&self) -> Vec<WorkerRow> {
        let mut rows: Vec<WorkerRow> = (0..self.len()).map(|i| self.row(i)).collect();
        rows.sort_unstable_by_key(|r| r.worker_id);
        rows
    }

    /// Update a worker's draining flag in O(1).
    pub fn set_draining(&mut self, worker_id: WorkerId, draining: bool) -> bool {
        let Some(idx) = self.index_of(worker_id) else {
            return false;
        };
        if draining {
            self.region_flags[idx] |= REGION_FLAG_DRAINING;
            self.region_flags[idx] &= !REGION_FLAG_HOST_ELIGIBLE;
        } else {
            self.region_flags[idx] &= !REGION_FLAG_DRAINING;
        }
        self.soa_dirty = true;
        self.eligibility_dirty = true;
        true
    }

    /// Update a worker's lease expiration timestamp in O(1).
    pub fn set_lease_expires_at(&mut self, worker_id: WorkerId, lease_expires_at: Instant) -> bool {
        let Some(idx) = self.index_of(worker_id) else {
            return false;
        };
        self.host_meta[idx].lease_expires_at = lease_expires_at;
        self.soa_dirty = true;
        self.eligibility_dirty = true;
        true
    }

    /// Update a worker's shape class and locality coordinates in O(1).
    pub fn set_metadata(
        &mut self,
        worker_id: WorkerId,
        shape_class: ShapeClassId,
        locality: WorkerLocality,
    ) -> bool {
        let Some(idx) = self.index_of(worker_id) else {
            return false;
        };
        self.shape_class[idx] = shape_class;
        self.vpc_id[idx] = locality.vpc_id;
        self.az_id[idx] = locality.az_id;
        self.region_flags[idx] = (self.region_flags[idx] & !0xFFFF) | (locality.region_id as u32);
        if let Some(existing) = self.remembered_locality.get_mut(&worker_id) {
            *existing = locality;
        }
        self.soa_dirty = true;
        true
    }

    /// Apply fresh telemetry-reported capacity/liveness numbers for `worker_id`.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_telemetry_snapshot(
        &mut self,
        worker_id: WorkerId,
        observed_at_ms: u64,
        free_cpu_millis: u32,
        free_memory_mib: u32,
        active_jobs: u32,
        draining: bool,
        reclaim_notice_ms: u32,
    ) -> bool {
        let Some(idx) = self.index_of(worker_id) else {
            return false;
        };
        self.free_cpu_millis[idx] = free_cpu_millis;
        self.free_memory_mib[idx] = free_memory_mib;
        self.active_jobs[idx] = active_jobs;
        self.last_telemetry_ms[idx] = observed_at_ms;
        self.reclaim_notice_ms[idx] = reclaim_notice_ms;
        let was_draining = (self.region_flags[idx] & REGION_FLAG_DRAINING) != 0;
        if draining != was_draining {
            if draining {
                self.region_flags[idx] |= REGION_FLAG_DRAINING;
                self.region_flags[idx] &= !REGION_FLAG_HOST_ELIGIBLE;
            } else {
                self.region_flags[idx] &= !REGION_FLAG_DRAINING;
            }
            self.soa_dirty = true;
        } else {
            // Even if only mutable capacity + telemetry metadata changed, mark full dirty
            // so `last_telemetry_ms` and `reclaim_notice_ms` stay exact.
            self.soa_dirty = true;
        }
        self.eligibility_dirty = true;
        self.mutable_dirty = true;
        true
    }
}

#[cfg(test)]
mod tests;
