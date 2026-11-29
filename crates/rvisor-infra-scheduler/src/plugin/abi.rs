//! Versioned linear-memory batch ABI for `rvisor-infra-scheduler` WebAssembly plugins (`M5 C4`).
//!
//! Exported plugin signature:
//! ```wat
//! (func (export "place")
//!   (param $requests i32)
//!   (param $workers  i32)
//!   (param $reserved i32)
//!   (param $excluded i32)
//!   (param $seed     i64)
//!   (param $out      i32)
//!   (param $trace    i32)
//!   (result i32))
//! ```
//!
//! A fixed 128-byte [`PlaceHeader`] at linear memory offset [`PLACE_HEADER_OFFSET`] (`0x1000`)
//! describes batch dimensions and exact byte offsets for all 13 columnar worker arrays and I/O
//! slices, allowing additive schema evolution while fitting 20,000 workers (`1.28 MiB`) +
//! 1,024 requests comfortably inside the hard **4 MiB** (`64` Wasm page) `StoreLimits` ceiling.

use crate::table::{SoaColumnOffsets, WORKER_SOA_STRIDE_BYTES};

/// Current plugin linear-memory ABI version.
pub const PLUGIN_ABI_VERSION: u32 = 1;

/// Fixed linear-memory offset of the 128-byte [`PlaceHeader`].
pub const PLACE_HEADER_OFFSET: usize = 0x1000;

/// Fixed size of [`PlaceHeader`] in bytes.
pub const PLACE_HEADER_LEN: usize = 128;

/// Fixed byte size of one projected request (`AbiPlaceRequest`).
pub const ABI_REQUEST_LEN: usize = 40;

/// Fixed byte size of one unreflected reservation (`AbiReservation`).
pub const ABI_RESERVATION_LEN: usize = 16;

/// Fixed byte size of one exclusion pair (`AbiExclusion`).
pub const ABI_EXCLUSION_LEN: usize = 8;

/// Fixed byte size of one placement output (`AbiPlaceOut`).
pub const ABI_OUT_LEN: usize = 16;

/// Fixed byte size of one per-request plugin trace (`AbiPlaceTrace`).
pub const ABI_TRACE_LEN: usize = 32;

/// Sentinel `worker_idx` indicating "none / unplaced".
pub const NO_WORKER_IDX: u32 = u32::MAX;

/// Initial Wasm linear memory pages for built-in plugins (`2 * 64 KiB = 128 KiB`).
/// The host grows linear memory dynamically up to [`MAX_PLUGIN_MEMORY_BYTES`] (`4 MiB`)
/// and pre-grows/pre-touches standby swap instances to the shard's high-water size off
/// the hot path so tail zeroing stays bounded to at most one 64 KiB page.
pub const PLUGIN_INITIAL_MEMORY_PAGES: u32 = 2;

/// Maximum Wasm linear memory pages for built-in plugins (`64 * 64 KiB = 4.0 MiB`).
pub const PLUGIN_MAX_MEMORY_PAGES: u32 = 64;

/// Hard linear memory ceiling enforced via `wasmtime::StoreLimits` (**4 MiB**).
pub const MAX_PLUGIN_MEMORY_BYTES: usize = 4 * 1024 * 1024;

/// Request flag bit 16: `JobTier::Spot` (0 = `JobTier::OnDemand`).
pub const REQ_FLAG_IS_SPOT: u32 = 1 << 16;

/// Request flag bit 17: region pinned to `preferred_region_id`.
pub const REQ_FLAG_REGION_PINNED: u32 = 1 << 17;

/// Request flag bit 18: `CreateMode::Resume`.
pub const REQ_FLAG_IS_RESUME: u32 = 1 << 18;

/// Projected 40-byte request written into Wasm linear memory.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct AbiPlaceRequest {
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub shape_class: u32,
    pub preferred_worker_idx: u32,
    pub preferred_vpc_id: u32,
    pub preferred_az_id: u32,
    pub pref_region_flags: u32,
    pub excluded_start: u32,
    pub excluded_len: u32,
    pub reserved_pad: u32,
}

impl AbiPlaceRequest {
    pub fn write_le(&self, dst: &mut [u8]) {
        debug_assert!(dst.len() >= ABI_REQUEST_LEN);
        dst[0..4].copy_from_slice(&self.cpu_millis.to_le_bytes());
        dst[4..8].copy_from_slice(&self.memory_mib.to_le_bytes());
        dst[8..12].copy_from_slice(&self.shape_class.to_le_bytes());
        dst[12..16].copy_from_slice(&self.preferred_worker_idx.to_le_bytes());
        dst[16..20].copy_from_slice(&self.preferred_vpc_id.to_le_bytes());
        dst[20..24].copy_from_slice(&self.preferred_az_id.to_le_bytes());
        dst[24..28].copy_from_slice(&self.pref_region_flags.to_le_bytes());
        dst[28..32].copy_from_slice(&self.excluded_start.to_le_bytes());
        dst[32..36].copy_from_slice(&self.excluded_len.to_le_bytes());
        dst[36..40].copy_from_slice(&self.reserved_pad.to_le_bytes());
    }
}

/// 16-byte aggregated reservation entry written into Wasm linear memory.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct AbiReservation {
    pub worker_idx: u32,
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub active_jobs: u32,
}

impl AbiReservation {
    pub fn write_le(&self, dst: &mut [u8]) {
        debug_assert!(dst.len() >= ABI_RESERVATION_LEN);
        dst[0..4].copy_from_slice(&self.worker_idx.to_le_bytes());
        dst[4..8].copy_from_slice(&self.cpu_millis.to_le_bytes());
        dst[8..12].copy_from_slice(&self.memory_mib.to_le_bytes());
        dst[12..16].copy_from_slice(&self.active_jobs.to_le_bytes());
    }
}

/// 8-byte exclusion pair `(req_idx, worker_idx)` sorted by `req_idx`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct AbiExclusion {
    pub req_idx: u32,
    pub worker_idx: u32,
}

impl AbiExclusion {
    pub fn write_le(&self, dst: &mut [u8]) {
        debug_assert!(dst.len() >= ABI_EXCLUSION_LEN);
        dst[0..4].copy_from_slice(&self.req_idx.to_le_bytes());
        dst[4..8].copy_from_slice(&self.worker_idx.to_le_bytes());
    }
}

/// 16-byte placement result read back from Wasm linear memory and verified by the host.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct AbiPlaceOut {
    pub worker_idx: u32,
    pub status: u32,
    pub worker_id: u64,
}

impl AbiPlaceOut {
    pub fn read_le(src: &[u8]) -> Self {
        debug_assert!(src.len() >= ABI_OUT_LEN);
        Self {
            worker_idx: u32::from_le_bytes(src[0..4].try_into().unwrap()),
            status: u32::from_le_bytes(src[4..8].try_into().unwrap()),
            worker_id: u64::from_le_bytes(src[8..16].try_into().unwrap()),
        }
    }
}

/// 32-byte per-request decision trace written by the plugin into Wasm linear memory.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct AbiPlaceTrace {
    pub candidates_checked: u32,
    pub rejected_filter: u32,
    pub rejected_capacity: u32,
    pub affinity_tier: u32,
    pub best_score: i64,
    pub chosen_worker_idx: u32,
    pub flags: u32,
}

impl AbiPlaceTrace {
    pub fn read_le(src: &[u8]) -> Self {
        debug_assert!(src.len() >= ABI_TRACE_LEN);
        Self {
            candidates_checked: u32::from_le_bytes(src[0..4].try_into().unwrap()),
            rejected_filter: u32::from_le_bytes(src[4..8].try_into().unwrap()),
            rejected_capacity: u32::from_le_bytes(src[8..12].try_into().unwrap()),
            affinity_tier: u32::from_le_bytes(src[12..16].try_into().unwrap()),
            best_score: i64::from_le_bytes(src[16..24].try_into().unwrap()),
            chosen_worker_idx: u32::from_le_bytes(src[24..28].try_into().unwrap()),
            flags: u32::from_le_bytes(src[28..32].try_into().unwrap()),
        }
    }
}

/// Computed linear-memory offsets for one batch call.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct BatchMemoryLayout {
    pub worker_count: usize,
    pub request_count: usize,
    pub reserved_count: usize,
    pub excluded_count: usize,
    pub workers_off: usize,
    pub workers_len: usize,
    pub col_offsets: SoaColumnOffsets,
    pub requests_off: usize,
    pub reserved_off: usize,
    pub excluded_off: usize,
    pub out_off: usize,
    pub trace_off: usize,
    pub end_off: usize,
}

#[inline]
const fn align_up(v: usize, align: usize) -> usize {
    (v + align - 1) & !(align - 1)
}

impl BatchMemoryLayout {
    /// Compute an 8-byte-aligned linear memory layout for a batch and ensure it fits
    /// within `max_memory_bytes` (4 MiB).
    pub fn compute(
        worker_count: usize,
        request_count: usize,
        reserved_count: usize,
        excluded_count: usize,
        max_memory_bytes: usize,
    ) -> Option<Self> {
        let workers_off = align_up(PLACE_HEADER_OFFSET + PLACE_HEADER_LEN, 64);
        let workers_len = worker_count.checked_mul(WORKER_SOA_STRIDE_BYTES)?;
        let col_offsets = SoaColumnOffsets::for_count(worker_count);

        let requests_off = align_up(workers_off.checked_add(workers_len)?, 8);
        let requests_len = request_count.checked_mul(ABI_REQUEST_LEN)?;

        let reserved_off = align_up(requests_off.checked_add(requests_len)?, 8);
        let reserved_len = reserved_count.checked_mul(ABI_RESERVATION_LEN)?;

        let excluded_off = align_up(reserved_off.checked_add(reserved_len)?, 8);
        let excluded_len = excluded_count.checked_mul(ABI_EXCLUSION_LEN)?;

        let out_off = align_up(excluded_off.checked_add(excluded_len)?, 8);
        let out_len = request_count.checked_mul(ABI_OUT_LEN)?;

        let trace_off = align_up(out_off.checked_add(out_len)?, 8);
        let trace_len = request_count.checked_mul(ABI_TRACE_LEN)?;

        let end_off = align_up(trace_off.checked_add(trace_len)?, 8);
        if end_off > max_memory_bytes {
            return None;
        }

        Some(Self {
            worker_count,
            request_count,
            reserved_count,
            excluded_count,
            workers_off,
            workers_len,
            col_offsets,
            requests_off,
            reserved_off,
            excluded_off,
            out_off,
            trace_off,
            end_off,
        })
    }

    /// Write the 128-byte [`PlaceHeader`] at `mem[PLACE_HEADER_OFFSET..]`.
    pub fn write_header(&self, mem: &mut [u8], sample_k: u32, trace_enabled: bool, seed: u64) {
        let h = &mut mem[PLACE_HEADER_OFFSET..PLACE_HEADER_OFFSET + PLACE_HEADER_LEN];
        h.fill(0);
        let base = self.workers_off as u32;
        let c = self.col_offsets;

        h[0..4].copy_from_slice(&PLUGIN_ABI_VERSION.to_le_bytes());
        h[4..8].copy_from_slice(&(self.worker_count as u32).to_le_bytes());
        h[8..12].copy_from_slice(&(self.request_count as u32).to_le_bytes());
        h[12..16].copy_from_slice(&(self.reserved_count as u32).to_le_bytes());
        h[16..20].copy_from_slice(&(self.excluded_count as u32).to_le_bytes());
        h[20..24].copy_from_slice(&sample_k.to_le_bytes());
        h[24..28].copy_from_slice(&u32::from(trace_enabled).to_le_bytes());
        // 28..32 flags = 0

        // 13 SoA column absolute pointers inside Wasm linear memory (offsets 32..84):
        h[32..36].copy_from_slice(&(base + c.free_cpu_millis as u32).to_le_bytes());
        h[36..40].copy_from_slice(&(base + c.free_memory_mib as u32).to_le_bytes());
        h[40..44].copy_from_slice(&(base + c.active_jobs as u32).to_le_bytes());
        h[44..48].copy_from_slice(&(base + c.total_cpu_millis as u32).to_le_bytes());
        h[48..52].copy_from_slice(&(base + c.total_memory_mib as u32).to_le_bytes());
        h[52..56].copy_from_slice(&(base + c.shape_class as u32).to_le_bytes());
        h[56..60].copy_from_slice(&(base + c.vpc_id as u32).to_le_bytes());
        h[60..64].copy_from_slice(&(base + c.az_id as u32).to_le_bytes());
        h[64..68].copy_from_slice(&(base + c.reclaim_notice_ms as u32).to_le_bytes());
        h[68..72].copy_from_slice(&(base + c.region_flags as u32).to_le_bytes());
        h[72..76].copy_from_slice(&(base + c.worker_id as u32).to_le_bytes());
        h[76..80].copy_from_slice(&(base + c.lease_term as u32).to_le_bytes());
        h[80..84].copy_from_slice(&(base + c.last_telemetry_ms as u32).to_le_bytes());

        // 5 I/O slice offsets (84..104):
        h[84..88].copy_from_slice(&(self.requests_off as u32).to_le_bytes());
        h[88..92].copy_from_slice(&(self.reserved_off as u32).to_le_bytes());
        h[92..96].copy_from_slice(&(self.excluded_off as u32).to_le_bytes());
        h[96..100].copy_from_slice(&(self.out_off as u32).to_le_bytes());
        h[100..104].copy_from_slice(&(self.trace_off as u32).to_le_bytes());
        h[104..112].copy_from_slice(&seed.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_for_20k_workers_and_1024_requests_fits_inside_4_mib() {
        let layout =
            BatchMemoryLayout::compute(20_000, 1_024, 2_048, 2_048, MAX_PLUGIN_MEMORY_BYTES)
                .expect("20k workers + 1024 requests must fit in 4 MiB");
        assert_eq!(layout.workers_len, 1_280_000);
        assert!(layout.end_off < 2 * 1024 * 1024);
        assert_eq!(layout.workers_off % 64, 0);
        assert_eq!((layout.workers_off + layout.col_offsets.worker_id) % 8, 0);
    }
}
