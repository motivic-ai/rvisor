use std::time::Instant;

use super::{
    REGION_FLAG_DRAINING, REGION_FLAG_HOST_ELIGIBLE, REGION_FLAG_RECLAIMABLE, SoaColumnOffsets,
    WORKER_SOA_STRIDE_BYTES, WorkerTable,
};

impl WorkerTable {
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
