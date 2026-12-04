use std::time::Instant;

use rvisor_protocol::{HostArch, HostProbe, LeaseTerm, ShapeClassId, WorkerId};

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

/// Host-only guardrail and monotonic lease metadata kept alongside [`super::WorkerTable`].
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
