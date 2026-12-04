//! `JobTier::Batch` deferral: the backlog of batch jobs waiting for room, their start deadlines
//! converted to monotonic instants, and the room a shard may give them.
//!
//! A waiting batch job is offered only after the ordinary pass, in a pass that dispatched nothing
//! else, and only within this shard's `1/effective_shards` share of the fleet's room above
//! [`BATCH_FLEET_HEADROOM_PERCENT`]. `effective_shards` is the maximum of:
//! - `--batch-room-shards` (an explicit operator floor, default `1`),
//! - the number of registered request-log shard groups discovered from C0 membership (when
//!   `--membership-addr` is configured, active from tick 0 before any shard places), and
//! - the number of distinct shards observed in eligible workers' `shard_watermarks` telemetry
//!   (union this shard).
//!
//! At its start deadline a batch job joins the ordinary queue and is placed as spot.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::ops::Bound;
use std::time::{Duration, Instant};

use rvisor_infra_membership::{
    DEFAULT_MEMBERSHIP_TLS_SERVER_NAME, GroupId, MembershipClient, MembershipMtlsConnector,
};
use rvisor_protocol::JobId;

use crate::reservations::ReservationTracker;
use crate::table::{REGION_FLAG_HOST_ELIGIBLE, WorkerTable};

/// Share of the fleet's CPU and memory that waiting batch jobs leave free for other work.
/// Each scheduler shard takes at most `1/effective_shards` of the available room above this
/// floor per telemetry interval, where `effective_shards` combines `--batch-room-shards`,
/// C0 membership shard-group discovery, and telemetry-observed placing shards.
pub const BATCH_FLEET_HEADROOM_PERCENT: u64 = 50;

/// Longest deferral the scheduler honours: the API's bound plus an hour of clock skew.
pub const MAX_BATCH_DEFER_MS: u64 = rvisor_infra_log::MAX_BATCH_WITHIN_MS + 60 * 60 * 1000;

/// Default upper bound on shard IDs probed against C0 membership (`0..32`, matching
/// `rvisor-infra-api`).
pub const DEFAULT_MEMBERSHIP_SHARD_PROBE_LIMIT: u16 = 32;

/// Default per-RPC timeout for C0 membership shard-count discovery.
pub const DEFAULT_MEMBERSHIP_SHARD_RPC_TIMEOUT: Duration = Duration::from_millis(500);

/// Default background refresh cadence for C0 membership shard-count discovery.
pub const DEFAULT_MEMBERSHIP_SHARD_REFRESH_INTERVAL: Duration = Duration::from_secs(2);

/// Compute the effective shard divisor for batch fleet headroom:
/// `max(configured, membership, telemetry, 1)`.
#[inline]
pub fn effective_batch_room_shards(configured: u16, membership: u16, telemetry: u16) -> u16 {
    configured.max(membership).max(telemetry).max(1)
}

/// Probe a C0 `rvisor-infra-membership` cluster over `"RVMB"` TCP for the number of registered
/// `GroupKind::LogShard` groups (`0..max_shard_probe`), trying `addrs` starting at
/// `*preferred_leader` and updating `*preferred_leader` on success.
///
/// Returns `Some(count)` when a leader answered the full probe cleanly, or `None` if no replica
/// was reachable as leader within `rpc_timeout` (callers should retain their last known count).
pub fn discover_membership_shard_count(
    addrs: &[SocketAddr],
    preferred_leader: &mut usize,
    rpc_timeout: Duration,
    max_shard_probe: u16,
) -> Option<u16> {
    discover_membership_shard_count_with_mtls(
        addrs,
        preferred_leader,
        rpc_timeout,
        max_shard_probe,
        None,
    )
}

/// Like [`discover_membership_shard_count`], optionally authenticating each probe over mTLS 1.3
/// using `mtls`.
pub fn discover_membership_shard_count_with_mtls(
    addrs: &[SocketAddr],
    preferred_leader: &mut usize,
    rpc_timeout: Duration,
    max_shard_probe: u16,
    mtls: Option<&MembershipMtlsConnector>,
) -> Option<u16> {
    if addrs.is_empty() || rpc_timeout.is_zero() || max_shard_probe == 0 {
        return None;
    }
    let n = addrs.len();
    let start_idx = *preferred_leader % n;
    for offset in 0..n {
        let idx = (start_idx + offset) % n;
        let client_res = match mtls {
            Some(connector) => MembershipClient::connect_with_mtls(
                addrs[idx],
                rpc_timeout,
                connector,
                DEFAULT_MEMBERSHIP_TLS_SERVER_NAME,
            ),
            None => MembershipClient::connect_timeout(addrs[idx], rpc_timeout),
        };
        let Ok(mut client) = client_res else {
            continue;
        };
        let mut count = 0u16;
        let mut ok = true;
        for raw_id in 0..max_shard_probe {
            match client.get_group_replicas(GroupId::log_shard(raw_id)) {
                Ok(Some(replicas)) if !replicas.is_empty() => {
                    count = count.saturating_add(1);
                }
                Ok(_) => {}
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            *preferred_leader = idx;
            return Some(count);
        }
    }
    None
}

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
    /// This shard's `1/effective_shards` share of the room over eligible workers, net of its own
    /// unreflected reservations, in `O(W + R)`.
    ///
    /// `shards` is the caller-supplied floor (e.g. `configured.max(membership_shards)`). Distinct
    /// shards observed in eligible workers' `shard_watermarks` telemetry raise the divisor
    /// automatically via [`effective_batch_room_shards`].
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
        let telemetry_shards = reservations.telemetry_shard_count(table);
        let shards = u64::from(effective_batch_room_shards(shards, 0, telemetry_shards));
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
#[path = "batch_test.rs"]
mod tests;
