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

use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use rvisor_protocol::{
    GpuKind, GpuSlotClass, HostArch, HostProbe, LeaseTerm, ShapeClassId, WorkerId,
};

use crate::gpu_class::{GpuClassInterner, GpuClassRequirement, WorkerGpuSlot};
use crate::stages::{REQUIRED_PAGE_SIZE_BYTES, min_va_bits_for_arch};

/// Default shape class assigned to G1 `JoinRequest` workers whose wire probe
/// does not yet carry an explicit shape class identifier.
pub const DEFAULT_JOIN_SHAPE_CLASS: ShapeClassId = 1;

/// Maximum offline/historical worker localities retained for sticky restore fallback
/// so ephemeral worker churn cannot grow memory unboundedly.
pub const MAX_REMEMBERED_LOCALITIES: usize = 16_384;

/// Fixed per-worker byte stride in the columnar SoA buffer (`64` bytes/worker).
pub const WORKER_SOA_STRIDE_BYTES: usize = 64;

/// Contiguous mutable prefix byte stride (`free_cpu_millis`, `free_memory_mib`, `active_jobs`).
pub const WORKER_SOA_MUTABLE_STRIDE_BYTES: usize = 12;

/// Bit 16 of packed `region_flags`: worker is cloud-reclaimable (spot).
pub const REGION_FLAG_RECLAIMABLE: u32 = 1 << 16;

/// Bit 17 of packed `region_flags`: worker is cordoned / draining.
pub const REGION_FLAG_DRAINING: u32 = 1 << 17;

/// Bit 18 of packed `region_flags`: worker passed host-side static/liveness guardrails
/// (`page_size == 4096`, VA width compatible, connected, not draining, lease unexpired).
pub const REGION_FLAG_HOST_ELIGIBLE: u32 = 1 << 18;

/// Locality coordinates of a worker used for sticky restore fallback (`worker -> VPC -> AZ -> region`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct WorkerLocality {
    pub region_id: u16,
    pub az_id: u32,
    pub vpc_id: u32,
}

/// Fixed-layout 64-byte (one cache line) worker row matching the columnar scheduler table.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct WorkerRow {
    pub worker_id: WorkerId,
    pub lease_term: u64,
    pub last_telemetry_ms: u64,
    pub shape_class: ShapeClassId,
    pub az_id: u32,
    pub vpc_id: u32,
    pub reclaim_notice_ms: u32,
    pub free_cpu_millis: u32,
    pub free_memory_mib: u32,
    pub total_cpu_millis: u32,
    pub total_memory_mib: u32,
    pub active_jobs: u32,
    pub region_id: u16,
    pub reclaimable: u8,
    pub draining: u8,
}

const _: () = assert!(core::mem::size_of::<WorkerRow>() == 64);
const _: () = assert!(core::mem::align_of::<WorkerRow>() == 8);

impl WorkerRow {
    /// Fixed binary size of one [`WorkerRow`].
    pub const WIRE_LEN: usize = 64;

    /// Build a [`WorkerRow`] from a G1/M5 [`HostProbe`].
    pub fn from_probe(
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        shape_class: ShapeClassId,
        locality: WorkerLocality,
        probe: &HostProbe,
    ) -> Self {
        Self {
            worker_id,
            lease_term: lease_term.0,
            last_telemetry_ms: 0,
            shape_class,
            az_id: locality.az_id,
            vpc_id: locality.vpc_id,
            reclaim_notice_ms: probe.reclaim_notice_ms,
            free_cpu_millis: probe.total_cpu_millis,
            free_memory_mib: probe.total_memory_mib,
            total_cpu_millis: probe.total_cpu_millis,
            total_memory_mib: probe.total_memory_mib,
            active_jobs: 0,
            region_id: locality.region_id,
            reclaimable: u8::from(probe.reclaimable),
            draining: 0,
        }
    }

    #[inline]
    pub const fn is_reclaimable(&self) -> bool {
        self.reclaimable != 0
    }

    #[inline]
    pub const fn is_draining(&self) -> bool {
        self.draining != 0
    }

    #[inline]
    pub const fn locality(&self) -> WorkerLocality {
        WorkerLocality {
            region_id: self.region_id,
            az_id: self.az_id,
            vpc_id: self.vpc_id,
        }
    }

    /// Pack `(region_id, reclaimable, draining, host_eligible)` into the SoA `region_flags` u32.
    #[inline]
    pub const fn pack_region_flags(&self, host_eligible: bool) -> u32 {
        pack_region_flags(
            self.region_id,
            self.reclaimable != 0,
            self.draining != 0,
            host_eligible,
        )
    }

    /// Serialize into a fixed 64-byte little-endian array (zero `unsafe`).
    pub fn to_le_bytes(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..8].copy_from_slice(&self.worker_id.to_le_bytes());
        out[8..16].copy_from_slice(&self.lease_term.to_le_bytes());
        out[16..24].copy_from_slice(&self.last_telemetry_ms.to_le_bytes());
        out[24..28].copy_from_slice(&self.shape_class.to_le_bytes());
        out[28..32].copy_from_slice(&self.az_id.to_le_bytes());
        out[32..36].copy_from_slice(&self.vpc_id.to_le_bytes());
        out[36..40].copy_from_slice(&self.reclaim_notice_ms.to_le_bytes());
        out[40..44].copy_from_slice(&self.free_cpu_millis.to_le_bytes());
        out[44..48].copy_from_slice(&self.free_memory_mib.to_le_bytes());
        out[48..52].copy_from_slice(&self.total_cpu_millis.to_le_bytes());
        out[52..56].copy_from_slice(&self.total_memory_mib.to_le_bytes());
        out[56..60].copy_from_slice(&self.active_jobs.to_le_bytes());
        out[60..62].copy_from_slice(&self.region_id.to_le_bytes());
        out[62] = self.reclaimable;
        out[63] = self.draining;
        out
    }

    /// Deserialize from a fixed 64-byte little-endian array (zero `unsafe`).
    pub fn from_le_bytes(b: [u8; Self::WIRE_LEN]) -> Self {
        Self {
            worker_id: u64::from_le_bytes(b[0..8].try_into().unwrap()),
            lease_term: u64::from_le_bytes(b[8..16].try_into().unwrap()),
            last_telemetry_ms: u64::from_le_bytes(b[16..24].try_into().unwrap()),
            shape_class: u32::from_le_bytes(b[24..28].try_into().unwrap()),
            az_id: u32::from_le_bytes(b[28..32].try_into().unwrap()),
            vpc_id: u32::from_le_bytes(b[32..36].try_into().unwrap()),
            reclaim_notice_ms: u32::from_le_bytes(b[36..40].try_into().unwrap()),
            free_cpu_millis: u32::from_le_bytes(b[40..44].try_into().unwrap()),
            free_memory_mib: u32::from_le_bytes(b[44..48].try_into().unwrap()),
            total_cpu_millis: u32::from_le_bytes(b[48..52].try_into().unwrap()),
            total_memory_mib: u32::from_le_bytes(b[52..56].try_into().unwrap()),
            active_jobs: u32::from_le_bytes(b[56..60].try_into().unwrap()),
            region_id: u16::from_le_bytes(b[60..62].try_into().unwrap()),
            reclaimable: b[62],
            draining: b[63],
        }
    }
}

/// Host-only guardrail and monotonic lease metadata kept alongside [`WorkerTable`].
#[derive(Copy, Clone, Debug)]
pub struct WorkerHostMeta {
    pub arch: HostArch,
    pub page_size_bytes: u32,
    pub user_va_bits: u8,
    pub vivid: bool,
    pub vivid_partial_restore: bool,
    pub connected: bool,
    pub lease_expires_at: Instant,
}

impl WorkerHostMeta {
    /// Construct compliant x86-64/arm64 host metadata with the given lease expiration.
    pub fn from_probe(probe: &HostProbe, lease_expires_at: Instant) -> Self {
        Self {
            arch: probe.arch,
            page_size_bytes: probe.page_size_bytes,
            user_va_bits: probe.user_va_bits,
            vivid: probe.vivid,
            vivid_partial_restore: probe.vivid_partial_restore,
            connected: true,
            lease_expires_at,
        }
    }

    /// Compliant x86-64 4 KiB / 47-bit VA connected host with active lease.
    pub fn compliant(arch: HostArch, lease_expires_at: Instant) -> Self {
        Self {
            arch,
            page_size_bytes: REQUIRED_PAGE_SIZE_BYTES,
            user_va_bits: min_va_bits_for_arch(arch),
            vivid: false,
            vivid_partial_restore: false,
            connected: true,
            lease_expires_at,
        }
    }

    /// Returns whether this worker satisfies static host guardrails (`page_size`, `va_width`)
    /// and is currently connected with a non-expired monotonic lease.
    #[inline]
    pub fn passes_host_liveness_and_guardrails(&self, draining: bool, now: Instant) -> bool {
        self.connected
            && !draining
            && now < self.lease_expires_at
            && self.page_size_bytes == REQUIRED_PAGE_SIZE_BYTES
            && self.user_va_bits >= min_va_bits_for_arch(self.arch)
    }
}

#[inline]
pub const fn pack_region_flags(
    region_id: u16,
    reclaimable: bool,
    draining: bool,
    host_eligible: bool,
) -> u32 {
    let mut v = region_id as u32;
    if reclaimable {
        v |= REGION_FLAG_RECLAIMABLE;
    }
    if draining {
        v |= REGION_FLAG_DRAINING;
    }
    if host_eligible {
        v |= REGION_FLAG_HOST_ELIGIBLE;
    }
    v
}

/// Column byte offsets relative to the start of a `64 * W`-byte SoA buffer.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SoaColumnOffsets {
    pub free_cpu_millis: usize,
    pub free_memory_mib: usize,
    pub active_jobs: usize,
    pub total_cpu_millis: usize,
    pub total_memory_mib: usize,
    pub shape_class: usize,
    pub vpc_id: usize,
    pub az_id: usize,
    pub reclaim_notice_ms: usize,
    pub region_flags: usize,
    pub worker_id: usize,
    pub lease_term: usize,
    pub last_telemetry_ms: usize,
    pub total_bytes: usize,
}

impl SoaColumnOffsets {
    /// Compute exact zero-padding column byte offsets for `worker_count` workers.
    pub const fn for_count(worker_count: usize) -> Self {
        Self {
            free_cpu_millis: 0,
            free_memory_mib: 4 * worker_count,
            active_jobs: 8 * worker_count,
            total_cpu_millis: 12 * worker_count,
            total_memory_mib: 16 * worker_count,
            shape_class: 20 * worker_count,
            vpc_id: 24 * worker_count,
            az_id: 28 * worker_count,
            reclaim_notice_ms: 32 * worker_count,
            region_flags: 36 * worker_count,
            worker_id: 40 * worker_count,
            lease_term: 48 * worker_count,
            last_telemetry_ms: 56 * worker_count,
            total_bytes: WORKER_SOA_STRIDE_BYTES * worker_count,
        }
    }
}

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
        self.id_to_index.insert(row.worker_id, idx);
        self.soa_dirty = true;
        self.eligibility_dirty = true;
        idx
    }

    /// Intern `classes` and record per-worker GPU inventory (`gpu_count` and `gpu_classes`)
    /// for an existing worker row. Returns `false` if `worker_id` is not present in the table.
    pub fn set_worker_gpu_classes(
        &mut self,
        worker_id: WorkerId,
        gpu_count: u16,
        classes: &[GpuSlotClass],
    ) -> bool {
        let Some(idx) = self.index_of(worker_id) else {
            return false;
        };
        let slots: Vec<WorkerGpuSlot> = classes
            .iter()
            .map(|slot| WorkerGpuSlot {
                class_id: self.gpu_classes.intern(&slot.class),
                model: slot.model.clone(),
                count: slot.count,
            })
            .collect();
        self.worker_gpu_slots[idx] = slots;
        self.worker_gpu_count[idx] = gpu_count;
        true
    }

    /// Borrow the shard-wide [`GpuClassInterner`].
    #[inline]
    pub fn gpu_class_interner(&self) -> &GpuClassInterner {
        &self.gpu_classes
    }

    /// Return the interned GPU slot entries advertised by `worker_id`, if present.
    #[inline]
    pub fn worker_gpu_slots(&self, worker_id: WorkerId) -> Option<&[WorkerGpuSlot]> {
        let idx = self.index_of(worker_id)?;
        Some(self.worker_gpu_slots[idx].as_slice())
    }

    /// Return the physical `gpu_count` advertised by `worker_id`, if present.
    #[inline]
    pub fn worker_gpu_count(&self, worker_id: WorkerId) -> Option<u16> {
        let idx = self.index_of(worker_id)?;
        Some(self.worker_gpu_count[idx])
    }

    pub(crate) fn free_gpus(&self, idx: usize, kind: GpuKind, batch: &[(GpuKind, u16)]) -> u16 {
        let slots = &self.worker_gpu_slots[idx];
        let total = if slots.is_empty() && kind == GpuKind::ANY {
            self.worker_gpu_count[idx]
        } else {
            slots
                .iter()
                .filter(|slot| kind.matches(&slot.model))
                .fold(0u16, |n, slot| n.saturating_add(slot.count))
        };
        self.gpu_jobs
            .get(&self.worker_id[idx])
            .into_iter()
            .flatten()
            .chain(batch)
            .fold(total, |free, &(held, count)| {
                if held == GpuKind::ANY
                    || kind == held
                    || slots
                        .iter()
                        .any(|s| kind.matches(&s.model) && held.matches(&s.model))
                {
                    free.saturating_sub(count)
                } else {
                    free
                }
            })
    }

    /// Reconstruct the [`GpuSlotClass`] inventory advertised by `worker_id`.
    pub fn worker_gpu_classes(&self, worker_id: WorkerId) -> Vec<GpuSlotClass> {
        let Some(idx) = self.index_of(worker_id) else {
            return Vec::new();
        };
        self.worker_gpu_slots[idx]
            .iter()
            .filter_map(|slot| {
                let class = self.gpu_classes.get(slot.class_id)?.clone();
                Some(GpuSlotClass {
                    class,
                    model: slot.model.clone(),
                    count: slot.count,
                })
            })
            .collect()
    }

    /// Evaluate whether `worker_id` satisfies `req` using its interned [`GpuClass`] inventory
    /// (falling back to legacy `gpu_count` only for count-only requirements when `gpu_classes`
    /// is empty).
    pub fn worker_matches_gpu_requirement(
        &self,
        worker_id: WorkerId,
        req: &GpuClassRequirement,
    ) -> bool {
        if req.count == 0 {
            return true;
        }
        let Some(idx) = self.index_of(worker_id) else {
            return false;
        };
        let slots = &self.worker_gpu_slots[idx];
        if !slots.is_empty() {
            return slots.iter().any(|slot| {
                let Some(class) = self.gpu_classes.get(slot.class_id) else {
                    return false;
                };
                req.matches_slot(class, &slot.model, slot.count)
            });
        }
        req.is_count_only() && self.worker_gpu_count[idx] >= req.count
    }

    /// Return all worker IDs in this table that satisfy `req`.
    pub fn filter_workers_by_gpu_requirement(&self, req: &GpuClassRequirement) -> Vec<WorkerId> {
        self.worker_id
            .iter()
            .copied()
            .filter(|&wid| self.worker_matches_gpu_requirement(wid, req))
            .collect()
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

    /// Returns `true` if any currently eligible worker's monotonic lease may have expired
    /// by `now`, if eligibility inputs changed since the last [`Self::refresh_host_eligibility`],
    /// or if the SoA cache has not yet been synchronized.
    #[inline]
    pub fn needs_eligibility_rescan(&self, now: Instant) -> bool {
        self.soa_dirty
            || self.eligibility_dirty
            || self
                .earliest_eligible_lease_expiry
                .is_some_and(|exp| now >= exp)
    }

    /// Dense column indices of workers with `reclaimable != 0` (synchronized by [`Self::sync_soa_bytes`]).
    #[inline]
    pub fn reclaimable_indices(&self) -> &[usize] {
        &self.reclaimable_indices
    }

    /// Recompute `REGION_FLAG_HOST_ELIGIBLE` for every worker at `now` and update
    /// the packed SoA buffer if any bit changed.
    pub fn refresh_host_eligibility(&mut self, now: Instant) {
        let mut changed = false;
        let mut earliest: Option<Instant> = None;
        for idx in 0..self.len() {
            let draining = (self.region_flags[idx] & REGION_FLAG_DRAINING) != 0;
            let eligible = self.host_meta[idx].passes_host_liveness_and_guardrails(draining, now);
            if eligible {
                let exp = self.host_meta[idx].lease_expires_at;
                earliest = Some(earliest.map_or(exp, |cur| cur.min(exp)));
            }
            let old = self.region_flags[idx];
            let new = if eligible {
                old | REGION_FLAG_HOST_ELIGIBLE
            } else {
                old & !REGION_FLAG_HOST_ELIGIBLE
            };
            if new != old {
                self.region_flags[idx] = new;
                changed = true;
            }
        }
        self.earliest_eligible_lease_expiry = earliest;
        self.eligibility_dirty = false;
        if changed {
            self.soa_dirty = true;
        }
    }

    /// Ensure the contiguous `64 * W`-byte SoA buffer is synchronized with all columns,
    /// returning the byte slice ready for a single `copy_from_slice` into Wasm linear memory.
    pub fn sync_soa_bytes(&mut self) -> &[u8] {
        let w = self.len();
        let total = w * WORKER_SOA_STRIDE_BYTES;
        if !self.soa_dirty && !self.mutable_dirty && self.soa_bytes.len() == total {
            return &self.soa_bytes;
        }

        let off = SoaColumnOffsets::for_count(w);
        if self.soa_dirty || self.soa_bytes.len() != total {
            self.soa_bytes.resize(total, 0);
            write_u32_col(
                &mut self.soa_bytes[off.free_cpu_millis..],
                &self.free_cpu_millis,
            );
            write_u32_col(
                &mut self.soa_bytes[off.free_memory_mib..],
                &self.free_memory_mib,
            );
            write_u32_col(&mut self.soa_bytes[off.active_jobs..], &self.active_jobs);
            write_u32_col(
                &mut self.soa_bytes[off.total_cpu_millis..],
                &self.total_cpu_millis,
            );
            write_u32_col(
                &mut self.soa_bytes[off.total_memory_mib..],
                &self.total_memory_mib,
            );
            write_u32_col(&mut self.soa_bytes[off.shape_class..], &self.shape_class);
            write_u32_col(&mut self.soa_bytes[off.vpc_id..], &self.vpc_id);
            write_u32_col(&mut self.soa_bytes[off.az_id..], &self.az_id);
            write_u32_col(
                &mut self.soa_bytes[off.reclaim_notice_ms..],
                &self.reclaim_notice_ms,
            );
            write_u32_col(&mut self.soa_bytes[off.region_flags..], &self.region_flags);
            write_u64_col(&mut self.soa_bytes[off.worker_id..], &self.worker_id);
            write_u64_col(&mut self.soa_bytes[off.lease_term..], &self.lease_term);
            write_u64_col(
                &mut self.soa_bytes[off.last_telemetry_ms..],
                &self.last_telemetry_ms,
            );

            self.reclaimable_indices.clear();
            let mut earliest: Option<Instant> = None;
            for idx in 0..w {
                let rf = self.region_flags[idx];
                if (rf & REGION_FLAG_RECLAIMABLE) != 0 {
                    self.reclaimable_indices.push(idx);
                }
                if (rf & REGION_FLAG_HOST_ELIGIBLE) != 0 {
                    let exp = self.host_meta[idx].lease_expires_at;
                    earliest = Some(earliest.map_or(exp, |cur| cur.min(exp)));
                }
            }
            self.earliest_eligible_lease_expiry = earliest;

            self.soa_dirty = false;
            self.mutable_dirty = false;
        } else if self.mutable_dirty {
            write_u32_col(
                &mut self.soa_bytes[off.free_cpu_millis..],
                &self.free_cpu_millis,
            );
            write_u32_col(
                &mut self.soa_bytes[off.free_memory_mib..],
                &self.free_memory_mib,
            );
            write_u32_col(&mut self.soa_bytes[off.active_jobs..], &self.active_jobs);
            self.mutable_dirty = false;
        }

        &self.soa_bytes
    }

    /// Return the already-synchronized `64 * W`-byte SoA buffer (panics in debug if unsynced).
    /// Prefer [`Self::sync_soa_bytes`] when mutating access is available.
    pub fn soa_bytes_ref(&self) -> &[u8] {
        debug_assert!(!self.soa_dirty && !self.mutable_dirty);
        &self.soa_bytes
    }

    /// Pack all columns directly into `dst` (must be at least `64 * self.len()` bytes).
    /// Uses a single `copy_from_slice` when the internal SoA buffer is already synchronized.
    pub fn copy_soa_into(&self, dst: &mut [u8]) -> SoaColumnOffsets {
        let w = self.len();
        let off = SoaColumnOffsets::for_count(w);
        assert!(
            dst.len() >= off.total_bytes,
            "SoA destination buffer too small: need {}, got {}",
            off.total_bytes,
            dst.len()
        );
        if !self.soa_dirty && !self.mutable_dirty && self.soa_bytes.len() == off.total_bytes {
            dst[..off.total_bytes].copy_from_slice(&self.soa_bytes);
        } else {
            write_u32_col(&mut dst[off.free_cpu_millis..], &self.free_cpu_millis);
            write_u32_col(&mut dst[off.free_memory_mib..], &self.free_memory_mib);
            write_u32_col(&mut dst[off.active_jobs..], &self.active_jobs);
            write_u32_col(&mut dst[off.total_cpu_millis..], &self.total_cpu_millis);
            write_u32_col(&mut dst[off.total_memory_mib..], &self.total_memory_mib);
            write_u32_col(&mut dst[off.shape_class..], &self.shape_class);
            write_u32_col(&mut dst[off.vpc_id..], &self.vpc_id);
            write_u32_col(&mut dst[off.az_id..], &self.az_id);
            write_u32_col(&mut dst[off.reclaim_notice_ms..], &self.reclaim_notice_ms);
            write_u32_col(&mut dst[off.region_flags..], &self.region_flags);
            write_u64_col(&mut dst[off.worker_id..], &self.worker_id);
            write_u64_col(&mut dst[off.lease_term..], &self.lease_term);
            write_u64_col(&mut dst[off.last_telemetry_ms..], &self.last_telemetry_ms);
        }
        off
    }
}

#[inline]
fn write_u32_col(dst: &mut [u8], col: &[u32]) {
    for (i, &v) in col.iter().enumerate() {
        let start = i * 4;
        dst[start..start + 4].copy_from_slice(&v.to_le_bytes());
    }
}

#[inline]
fn write_u64_col(dst: &mut [u8], col: &[u64]) {
    for (i, &v) in col.iter().enumerate() {
        let start = i * 8;
        dst[start..start + 8].copy_from_slice(&v.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn worker_row_is_exact_64_bytes_and_roundtrips() {
        assert_eq!(core::mem::size_of::<WorkerRow>(), 64);
        assert_eq!(core::mem::align_of::<WorkerRow>(), 8);
        let row = WorkerRow {
            worker_id: 42,
            lease_term: 7,
            last_telemetry_ms: 1_700_000_000_123,
            shape_class: 3,
            az_id: 101,
            vpc_id: 202,
            reclaim_notice_ms: 120_000,
            free_cpu_millis: 3500,
            free_memory_mib: 6144,
            total_cpu_millis: 4000,
            total_memory_mib: 8192,
            active_jobs: 5,
            region_id: 9,
            reclaimable: 1,
            draining: 0,
        };
        let bytes = row.to_le_bytes();
        assert_eq!(WorkerRow::from_le_bytes(bytes), row);
    }

    #[test]
    fn worker_table_soa_layout_and_swap_remove_preserve_locality() {
        let mut table = WorkerTable::with_capacity(4);
        let exp = Instant::now() + Duration::from_secs(30);
        let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

        let r1 = WorkerRow {
            worker_id: 10,
            lease_term: 1,
            shape_class: 2,
            region_id: 1,
            az_id: 100,
            vpc_id: 1000,
            free_cpu_millis: 4000,
            free_memory_mib: 8192,
            total_cpu_millis: 4000,
            total_memory_mib: 8192,
            ..Default::default()
        };
        let r2 = WorkerRow {
            worker_id: 20,
            lease_term: 2,
            shape_class: 2,
            region_id: 1,
            az_id: 100,
            vpc_id: 2000,
            free_cpu_millis: 2000,
            free_memory_mib: 4096,
            total_cpu_millis: 4000,
            total_memory_mib: 8192,
            active_jobs: 3,
            reclaimable: 1,
            ..Default::default()
        };

        table.upsert(r1, meta);
        table.upsert(r2, meta);
        assert_eq!(table.len(), 2);
        assert_eq!(table.soa_byte_len(), 128);
        let soa = table.sync_soa_bytes();
        assert_eq!(soa.len(), 128);

        // Verify 20k-worker SoA size is exact (20,000 * 64 = 1,280,000 bytes).
        assert_eq!(SoaColumnOffsets::for_count(20_000).total_bytes, 1_280_000);
        assert_eq!(SoaColumnOffsets::for_count(1).worker_id % 8, 0);
        assert_eq!(SoaColumnOffsets::for_count(3).worker_id % 8, 0);

        // Remove worker 10 -> worker 20 swaps to index 0, worker 10 locality remembered!
        assert_eq!(table.remove(10), Some(r1));
        assert_eq!(table.len(), 1);
        assert_eq!(table.index_of(20), Some(0));
        assert_eq!(table.row(0), r2);
        assert_eq!(
            table.locality_of(10),
            Some(WorkerLocality {
                region_id: 1,
                az_id: 100,
                vpc_id: 1000,
            })
        );
    }

    #[test]
    fn eligibility_dirty_survives_sync_soa_bytes_and_remembered_locality_is_bounded() {
        let now = Instant::now();
        let exp = now + Duration::from_secs(30);
        let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);
        let mut table = WorkerTable::with_capacity(4);
        table.upsert(
            WorkerRow {
                worker_id: 1,
                lease_term: 1,
                shape_class: 1,
                region_id: 1,
                az_id: 10,
                vpc_id: 100,
                free_cpu_millis: 4000,
                free_memory_mib: 8192,
                total_cpu_millis: 4000,
                total_memory_mib: 8192,
                ..Default::default()
            },
            meta,
        );
        assert!(table.needs_eligibility_rescan(now));
        table.refresh_host_eligibility(now);
        table.sync_soa_bytes();
        assert!(!table.needs_eligibility_rescan(now));

        // Draining -> uncordon -> sync_soa_bytes WITHOUT refresh_host_eligibility must stay dirty!
        assert!(table.set_draining(1, true));
        table.refresh_host_eligibility(now);
        table.sync_soa_bytes();
        assert!(!table.needs_eligibility_rescan(now));

        assert!(table.set_draining(1, false));
        table.sync_soa_bytes();
        assert!(table.needs_eligibility_rescan(now));
        table.refresh_host_eligibility(now);
        table.sync_soa_bytes();
        assert!(!table.needs_eligibility_rescan(now));

        // Lease renewal -> sync_soa_bytes WITHOUT refresh_host_eligibility must stay dirty!
        assert!(table.set_lease_expires_at(1, now + Duration::from_secs(120)));
        table.sync_soa_bytes();
        assert!(table.needs_eligibility_rescan(now));
        table.refresh_host_eligibility(now);
        table.sync_soa_bytes();
        assert!(!table.needs_eligibility_rescan(now));

        // Telemetry snapshot -> sync_soa_bytes WITHOUT refresh_host_eligibility must stay dirty!
        assert!(table.apply_telemetry_snapshot(1, 500, 3500, 7168, 1, false, 0));
        table.sync_soa_bytes();
        assert!(table.needs_eligibility_rescan(now));
        table.refresh_host_eligibility(now);
        table.sync_soa_bytes();
        assert!(!table.needs_eligibility_rescan(now));

        // Bounded remembered_locality under ephemeral worker churn.
        let total_churn = MAX_REMEMBERED_LOCALITIES + 500;
        for i in 0..total_churn {
            let wid = 10_000 + i as u64;
            table.remember_locality(
                wid,
                WorkerLocality {
                    region_id: 2,
                    az_id: i as u32,
                    vpc_id: i as u32,
                },
            );
        }
        assert_eq!(table.remembered_locality_len(), MAX_REMEMBERED_LOCALITIES);
        // Oldest evicted, newest retained, and live worker 1 still resolves via active columns.
        assert_eq!(table.locality_of(10_000), None);
        assert!(
            table
                .locality_of(10_000 + (total_churn as u64 - 1))
                .is_some()
        );
        assert_eq!(
            table.locality_of(1),
            Some(WorkerLocality {
                region_id: 1,
                az_id: 10,
                vpc_id: 100,
            })
        );
    }
}
