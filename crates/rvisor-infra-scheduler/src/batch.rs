//! `JobTier::Batch` deferral: the backlog of batch jobs waiting for room, their start deadlines
//! converted to monotonic instants, and the room a shard may give them.
//!
//! A waiting batch job is offered only after the ordinary pass, in a pass that dispatched nothing
//! else, and only within this shard's share of the fleet's room above
//! [`BATCH_FLEET_HEADROOM_PERCENT`]. The fleet keeps that headroom while at most `shards`
//! schedulers place onto it; with more, each extra shard can take another share per telemetry
//! interval. At its start deadline a batch job joins the ordinary queue and is placed as spot.

use std::collections::BTreeSet;
use std::ops::Bound;
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;

use crate::reservations::ReservationTracker;
use crate::table::{REGION_FLAG_HOST_ELIGIBLE, WorkerTable};

/// Share of the fleet's CPU and memory that waiting batch jobs leave free for other work. It holds
/// while at most `--batch-room-shards` schedulers place onto the fleet; `S` schedulers configured
/// with `n < S` can together take `S/n` times the room per telemetry interval (issue #513).
pub const BATCH_FLEET_HEADROOM_PERCENT: u64 = 50;

/// Longest deferral the scheduler honours: the API's bound plus an hour of clock skew.
pub const MAX_BATCH_DEFER_MS: u64 = rvisor_infra_log::MAX_BATCH_WITHIN_MS + 60 * 60 * 1000;

/// Convert a wall-clock start deadline to the monotonic instant it is promoted at.
///
/// The conversion happens once, at ingest: a scheduler clock that is behind (or ahead) of the
/// API's by `E` starts the job `E` later (or earlier), until the record is ingested again.
pub fn batch_promote_at(deadline_unix_ms: u64, now_unix_ms: u64, now: Instant) -> Instant {
    let wait_ms = deadline_unix_ms
        .saturating_sub(now_unix_ms)
        .min(MAX_BATCH_DEFER_MS);
    now + Duration::from_millis(wait_ms)
}

/// CPU and memory the fleet can give waiting batch jobs before it falls under the headroom.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct FleetRoom {
    pub cpu_millis: u64,
    pub memory_mib: u64,
}

impl FleetRoom {
    /// This shard's `1/shards` share of the room over eligible workers, net of its own unreflected
    /// reservations, in `O(W + R)`.
    pub fn measure(table: &WorkerTable, reservations: &ReservationTracker, shards: u16) -> Self {
        let eligible = |idx: usize| table.region_flags[idx] & REGION_FLAG_HOST_ELIGIBLE != 0;
        let (mut free_cpu, mut free_mem, mut total_cpu, mut total_mem) = (0u64, 0u64, 0u64, 0u64);
        for idx in (0..table.len()).filter(|&i| eligible(i)) {
            free_cpu += u64::from(table.free_cpu_millis[idx]);
            free_mem += u64::from(table.free_memory_mib[idx]);
            total_cpu += u64::from(table.total_cpu_millis[idx]);
            total_mem += u64::from(table.total_memory_mib[idx]);
        }
        for (wid, totals) in reservations.iter_nonzero_totals() {
            if table.index_of(wid).is_some_and(eligible) {
                free_cpu = free_cpu.saturating_sub(u64::from(totals.cpu_millis));
                free_mem = free_mem.saturating_sub(u64::from(totals.memory_mib));
            }
        }
        let shards = u64::from(shards.max(1));
        Self {
            cpu_millis: free_cpu.saturating_sub(total_cpu * BATCH_FLEET_HEADROOM_PERCENT / 100)
                / shards,
            memory_mib: free_mem.saturating_sub(total_mem * BATCH_FLEET_HEADROOM_PERCENT / 100)
                / shards,
        }
    }

    /// Take room for one job if it fits.
    pub fn take(&mut self, cpu_millis: u32, memory_mib: u32) -> bool {
        let (cpu, mem) = (u64::from(cpu_millis), u64::from(memory_mib));
        if cpu > self.cpu_millis || mem > self.memory_mib {
            return false;
        }
        self.cpu_millis -= cpu;
        self.memory_mib -= mem;
        true
    }
}

/// Waiting batch jobs ordered by promotion instant. Fill windows start at the earliest deadline
/// and move past it only after a window that placed nothing.
#[derive(Debug, Default)]
pub struct BatchBacklog {
    waiting: BTreeSet<(Instant, JobId)>,
    cursor: Option<(Instant, JobId)>,
}

impl BatchBacklog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.waiting.len()
    }

    pub fn is_empty(&self) -> bool {
        self.waiting.is_empty()
    }

    pub fn insert(&mut self, promote_at: Instant, job_id: JobId) -> bool {
        self.waiting.insert((promote_at, job_id))
    }

    pub fn remove(&mut self, promote_at: Instant, job_id: JobId) -> bool {
        self.waiting.remove(&(promote_at, job_id))
    }

    pub fn iter(&self) -> impl Iterator<Item = (Instant, JobId)> + '_ {
        self.waiting.iter().copied()
    }

    /// Earliest promotion instant, for the placement loop's wake-up.
    pub fn next_promotion(&self) -> Option<Instant> {
        self.waiting.first().map(|&(at, _)| at)
    }

    /// Remove and return the earliest entry if it is due at `now`.
    pub fn pop_due(&mut self, now: Instant) -> Option<(Instant, JobId)> {
        match self.waiting.first() {
            Some(&(at, _)) if at <= now => self.waiting.pop_first(),
            _ => None,
        }
    }

    /// Start the next window at the earliest deadline again.
    pub fn rewind(&mut self) {
        self.cursor = None;
    }

    /// Up to `n` entries after the previous window, wrapping to the earliest deadline.
    pub fn window(&mut self, n: usize) -> Vec<(Instant, JobId)> {
        let start = self.cursor.map_or(Bound::Unbounded, Bound::Excluded);
        let mut out: Vec<_> = self
            .waiting
            .range((start, Bound::Unbounded))
            .take(n)
            .copied()
            .collect();
        if out.is_empty() {
            out = self.waiting.iter().take(n).copied().collect();
        }
        self.cursor = if out.len() < n {
            None
        } else {
            out.last().copied()
        };
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::{WorkerHostMeta, WorkerRow};
    use rvisor_protocol::HostArch;

    #[test]
    fn promote_at_converts_once_and_clamps() {
        let now = Instant::now();
        assert_eq!(batch_promote_at(1_000, 5_000, now), now);
        assert_eq!(
            batch_promote_at(6_500, 5_000, now),
            now + Duration::from_millis(1_500)
        );
        assert_eq!(
            batch_promote_at(u64::MAX, 5_000, now),
            now + Duration::from_millis(MAX_BATCH_DEFER_MS)
        );
    }

    #[test]
    fn backlog_pops_due_in_deadline_order_and_windows_rotate() {
        let now = Instant::now();
        let mut b = BatchBacklog::new();
        for i in 0..5u64 {
            b.insert(now + Duration::from_secs(10 - i), JobId::new(0, i + 1));
        }
        assert_eq!(b.pop_due(now), None);
        assert_eq!(b.next_promotion(), Some(now + Duration::from_secs(6)));

        let ids =
            |w: Vec<(Instant, JobId)>| w.into_iter().map(|(_, j)| j.sequence).collect::<Vec<_>>();
        assert_eq!(ids(b.window(2)), vec![5, 4]);
        assert_eq!(ids(b.window(2)), vec![3, 2]);
        assert_eq!(ids(b.window(2)), vec![1]);
        assert_eq!(ids(b.window(2)), vec![5, 4]);
        b.rewind();
        assert_eq!(ids(b.window(2)), vec![5, 4]);

        let later = now + Duration::from_secs(7);
        assert_eq!(b.pop_due(later).map(|(_, j)| j.sequence), Some(5));
        assert_eq!(b.pop_due(later).map(|(_, j)| j.sequence), Some(4));
        assert_eq!(b.pop_due(later), None);
        assert_eq!(b.len(), 3);
    }

    #[test]
    fn fleet_room_keeps_headroom_and_subtracts_reservations() {
        let now = Instant::now();
        let meta = WorkerHostMeta::compliant(HostArch::X86_64, now + Duration::from_secs(60));
        let mut table = WorkerTable::new();
        for (wid, free, draining) in [(1u64, 4000u32, 0u8), (2, 3000, 0), (3, 4000, 1)] {
            table.upsert(
                WorkerRow {
                    worker_id: wid,
                    lease_term: 1,
                    shape_class: 1,
                    free_cpu_millis: free,
                    free_memory_mib: free * 2,
                    total_cpu_millis: 4000,
                    total_memory_mib: 8000,
                    draining,
                    ..Default::default()
                },
                meta,
            );
        }
        table.refresh_host_eligibility(now);
        let mut res = ReservationTracker::new(0);
        res.record(1, JobId::new(0, 9), 500, 1000);
        res.record(3, JobId::new(0, 10), 500, 1000);

        let mut room = FleetRoom::measure(&table, &res, 1);
        assert_eq!(
            room,
            FleetRoom {
                cpu_millis: 4000 + 3000 - 500 - 4000,
                memory_mib: 8000 + 6000 - 1000 - 8000,
            }
        );
        assert_eq!(
            FleetRoom::measure(&table, &res, 2),
            FleetRoom {
                cpu_millis: 1250,
                memory_mib: 2500,
            }
        );
        assert!(room.take(2000, 2000));
        assert!(!room.take(600, 100));
        assert!(room.take(500, 3000));
        assert!(!room.take(1, 0));

        table.set_draining(2, true);
        table.refresh_host_eligibility(now);
        assert_eq!(
            FleetRoom::measure(&table, &res, 1),
            FleetRoom {
                cpu_millis: 4000 - 500 - 2000,
                memory_mib: 8000 - 1000 - 4000,
            }
        );
    }
}
