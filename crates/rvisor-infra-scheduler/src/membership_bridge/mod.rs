//! Live membership-to-scheduler bridge connecting `rvisor-infra-membership` to
//! [`WorkerTable`], [`ReservationTracker`], and regional blackout tracking.
//!
//! Translates authoritative [`rvisor_infra_membership::WorkerRecord`] snapshots, live
//! [`rvisor_infra_membership::MembershipEvent`] streams (including
//! [`rvisor_infra_membership::RegionStatusEvent`] updates), and monotonic lease expirations into
//! 64-byte/worker columnar [`WorkerTable`] mutations and [`ReservationTracker`] fencing without
//! touching `rvisor-infra-membership` internals.

mod config;
mod loops;
mod state;

use std::sync::{Arc, Mutex};
use std::time::Instant;

use rvisor_infra_membership::{Locality as MembershipLocality, RegionStatusEvent, WorkerRecord};
use rvisor_protocol::{LeaseTerm, WorkerId};

use crate::reservations::ReservationTracker;
use crate::table::{WorkerLocality, WorkerTable};

pub use config::{MembershipBridgeConfig, MembershipBridgeStats, MembershipSource};
pub use loops::MembershipBridgeHandle;
pub use state::{MembershipWorkerBridge, SnapshotReconcileSummary};

///
/// Empty strings map to `0` (unset/wildcard). Pure decimal strings parse directly into
/// their numeric identifier; all other non-empty strings hash via 64-bit FNV-1a folded
/// to a non-zero `u16`/`u32` so distinct regions, AZs, and VPCs remain distinguishable.
pub fn membership_locality_to_worker_locality(loc: &MembershipLocality) -> WorkerLocality {
    WorkerLocality {
        region_id: encode_locality_u16(&loc.region_id),
        az_id: encode_locality_u32(&loc.az_id),
        vpc_id: encode_locality_u32(&loc.vpc_id),
    }
}

fn encode_locality_u16(raw: &str) -> u16 {
    let s = raw.trim();
    if s.is_empty() {
        return 0;
    }
    if let Ok(v) = s.parse::<u16>() {
        return v;
    }
    let h = fnv1a_64(s.as_bytes());
    let folded = ((h ^ (h >> 16) ^ (h >> 32) ^ (h >> 48)) & 0xFFFF) as u16;
    folded.max(1)
}

fn encode_locality_u32(raw: &str) -> u32 {
    let s = raw.trim();
    if s.is_empty() {
        return 0;
    }
    if let Ok(v) = s.parse::<u32>() {
        return v;
    }
    let h = fnv1a_64(s.as_bytes());
    let folded = ((h ^ (h >> 32)) & 0xFFFF_FFFF) as u32;
    folded.max(1)
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    h
}

/// Target sink updated by a live [`MembershipWorkerBridge`] background worker.
pub trait MembershipWorkerSink: Send + Sync + 'static {
    /// Execute `f` with mutable access to the shard's [`WorkerTable`] and [`ReservationTracker`].
    fn with_tables(&self, f: &mut dyn FnMut(&mut WorkerTable, &mut ReservationTracker));

    /// Optional hook invoked after a worker joins or refreshes under `lease_expires_at`.
    fn on_worker_synced(
        &self,
        _record: &WorkerRecord,
        _locality: WorkerLocality,
        _lease_expires_at: Instant,
    ) {
    }

    /// Optional hook invoked after a worker transitions to draining.
    fn on_worker_draining(&self, _worker_id: WorkerId, _lease_term: LeaseTerm) {}

    /// Optional hook invoked after a worker departs and is evicted from the table.
    fn on_worker_departed(&self, _worker_id: WorkerId, _lease_term: LeaseTerm) {}

    /// Optional hook invoked when membership emits a replicated [`RegionStatusEvent`].
    fn on_region_status_changed(&self, _event: &RegionStatusEvent) {}

    /// Optional wakeup notification invoked after any batch or event modifies worker state.
    fn notify_change(&self) {}
}

impl MembershipWorkerSink for Arc<Mutex<(WorkerTable, ReservationTracker)>> {
    fn with_tables(&self, f: &mut dyn FnMut(&mut WorkerTable, &mut ReservationTracker)) {
        let mut guard = self.lock().unwrap_or_else(|e| e.into_inner());
        let (ref mut table, ref mut reservations) = *guard;
        f(table, reservations);
    }
}

impl MembershipWorkerSink for (Arc<Mutex<WorkerTable>>, Arc<Mutex<ReservationTracker>>) {
    fn with_tables(&self, f: &mut dyn FnMut(&mut WorkerTable, &mut ReservationTracker)) {
        let mut table = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut reservations = self.1.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut table, &mut reservations);
    }
}

#[cfg(test)]
use loops::{apply_event_to_sink, apply_snapshot_to_sink};
#[cfg(test)]
use rvisor_infra_membership::{MembershipEvent, MembershipNode, RenewLeaseOutcome, WorkerStatus};
#[cfg(test)]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(test)]
use std::thread;
#[cfg(test)]
use std::time::Duration;
#[cfg(test)]
mod tests;
