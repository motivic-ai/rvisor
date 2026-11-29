//! Live bridge subscribing `rvisor-infra-scheduler` to a replicated
//! `rvisor-infra-membership` cluster (over `"RVMB"` TCP or in-process).
//!
//! Responsibilities:
//! - Discovers the current membership Raft leader across configured TCP endpoints,
//!   automatically reconnects on leader failover / disconnect / lag, and performs a
//!   race-free subscribe + linearizable snapshot reconciliation on every (re)connect.
//! - Translates [`WorkerRecord`] snapshots, [`MembershipEvent::WorkerJoined`],
//!   lease renewals, [`MembershipEvent::WorkerDraining`], and
//!   [`MembershipEvent::WorkerDeparted`] into O(1) columnar [`WorkerTable`] and
//!   [`ReservationTracker`] updates.
//! - Enforces strict monotonic `(LeaseTerm, WorkerPhase)` fencing so stale or
//!   out-of-order events can never regress a worker's lease term or un-cordon a
//!   draining/departed session.
//! - Provides RAII shutdown ([`MembershipBridgeHandle`]) that wakes blocked I/O
//!   and joins its background thread cleanly without leaking threads.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_membership::{
    Locality as MembershipLocality, MembershipClient, MembershipError, MembershipEvent,
    MembershipNode, RecvTimeoutError, RenewLeaseOutcome, WorkerRecord, WorkerStatus,
};
use rvisor_protocol::{LeaseTerm, ShapeClassId, WorkerId};

use crate::reservations::ReservationTracker;
use crate::scheduler::MAX_LEASE_DURATION_MS;
use crate::table::{
    DEFAULT_JOIN_SHAPE_CLASS, WorkerHostMeta, WorkerLocality, WorkerRow, WorkerTable,
};

const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_EVENT_POLL_TIMEOUT: Duration = Duration::from_millis(50);
const DEFAULT_INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_millis(20);
const DEFAULT_MAX_RECONNECT_BACKOFF: Duration = Duration::from_millis(250);
const DEFAULT_LEADER_PROBE_INTERVAL: Duration = Duration::from_millis(250);

/// Source cluster backing a [`MembershipWorkerBridge`].
#[derive(Clone)]
pub enum MembershipSource {
    /// Connect over `"RVMB"` TCP to one or more `rvisor-infra-membership` replicas.
    /// Automatically discovers the Raft leader, handles redirects/failover, and
    /// performs full snapshot resync on disconnect or subscriber lag.
    Tcp(Vec<SocketAddr>),
    /// Subscribe directly to an in-process [`MembershipNode`] replica.
    InProcess(Arc<MembershipNode>),
}

impl fmt::Debug for MembershipSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tcp(addrs) => f.debug_tuple("Tcp").field(addrs).finish(),
            Self::InProcess(node) => f
                .debug_struct("InProcess")
                .field("node_id", &node.node_id())
                .finish(),
        }
    }
}

/// Configuration for spawning or attaching a [`MembershipWorkerBridge`].
#[derive(Clone, Debug)]
pub struct MembershipBridgeConfig {
    /// Remote TCP endpoints or in-process membership replica.
    pub source: MembershipSource,
    /// Per-RPC connect and read/write timeout for TCP membership calls.
    pub rpc_timeout: Duration,
    /// Poll slice on event streams so shutdown and leadership probes react promptly.
    pub event_poll_timeout: Duration,
    /// Initial backoff before attempting reconnection after disconnect or failover.
    pub initial_reconnect_backoff: Duration,
    /// Maximum backoff cap between reconnect attempts.
    pub max_reconnect_backoff: Duration,
    /// Interval between idle leadership health probes on quiet TCP streams.
    pub leader_probe_interval: Duration,
    /// Default shape class assigned to workers joined via membership.
    pub default_shape_class: ShapeClassId,
}

impl MembershipBridgeConfig {
    /// Configure a TCP bridge targeting one or more C0 membership replica addresses.
    pub fn tcp(addrs: Vec<SocketAddr>) -> Self {
        Self {
            source: MembershipSource::Tcp(addrs),
            rpc_timeout: DEFAULT_RPC_TIMEOUT,
            event_poll_timeout: DEFAULT_EVENT_POLL_TIMEOUT,
            initial_reconnect_backoff: DEFAULT_INITIAL_RECONNECT_BACKOFF,
            max_reconnect_backoff: DEFAULT_MAX_RECONNECT_BACKOFF,
            leader_probe_interval: DEFAULT_LEADER_PROBE_INTERVAL,
            default_shape_class: DEFAULT_JOIN_SHAPE_CLASS,
        }
    }

    /// Configure an in-process bridge attached directly to a [`MembershipNode`].
    pub fn in_process(node: Arc<MembershipNode>) -> Self {
        Self {
            source: MembershipSource::InProcess(node),
            rpc_timeout: DEFAULT_RPC_TIMEOUT,
            event_poll_timeout: DEFAULT_EVENT_POLL_TIMEOUT,
            initial_reconnect_backoff: DEFAULT_INITIAL_RECONNECT_BACKOFF,
            max_reconnect_backoff: DEFAULT_MAX_RECONNECT_BACKOFF,
            leader_probe_interval: DEFAULT_LEADER_PROBE_INTERVAL,
            default_shape_class: DEFAULT_JOIN_SHAPE_CLASS,
        }
    }

    pub fn with_rpc_timeout(mut self, timeout: Duration) -> Self {
        self.rpc_timeout = timeout;
        self
    }

    pub fn with_event_poll_timeout(mut self, timeout: Duration) -> Self {
        self.event_poll_timeout = timeout;
        self
    }

    pub fn with_reconnect_backoff(mut self, initial: Duration, max: Duration) -> Self {
        self.initial_reconnect_backoff = initial;
        self.max_reconnect_backoff = max.max(initial);
        self
    }

    pub fn with_leader_probe_interval(mut self, interval: Duration) -> Self {
        self.leader_probe_interval = interval;
        self
    }

    pub fn with_default_shape_class(mut self, shape_class: ShapeClassId) -> Self {
        self.default_shape_class = shape_class;
        self
    }

    /// Validate that endpoints and durations are well-formed.
    pub fn validate(&self) -> io::Result<()> {
        if let MembershipSource::Tcp(ref addrs) = self.source
            && addrs.is_empty()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "membership bridge TCP source requires at least one address",
            ));
        }
        if self.rpc_timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "membership bridge rpc_timeout must be > 0",
            ));
        }
        if self.event_poll_timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "membership bridge event_poll_timeout must be > 0",
            ));
        }
        if self.leader_probe_interval.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "membership bridge leader_probe_interval must be > 0",
            ));
        }
        Ok(())
    }
}

/// Observable operational counters for a running [`MembershipWorkerBridge`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct MembershipBridgeStats {
    pub connected: bool,
    pub snapshots_synced: u64,
    pub events_applied: u64,
    pub workers_joined: u64,
    pub workers_renewed: u64,
    pub workers_draining: u64,
    pub workers_departed: u64,
    pub stale_events_ignored: u64,
    pub reconnects: u64,
}

#[derive(Default)]
struct AtomicBridgeStats {
    connected: AtomicBool,
    snapshots_synced: AtomicU64,
    events_applied: AtomicU64,
    workers_joined: AtomicU64,
    workers_renewed: AtomicU64,
    workers_draining: AtomicU64,
    workers_departed: AtomicU64,
    stale_events_ignored: AtomicU64,
    reconnects: AtomicU64,
}

impl AtomicBridgeStats {
    fn snapshot(&self) -> MembershipBridgeStats {
        MembershipBridgeStats {
            connected: self.connected.load(Ordering::Acquire),
            snapshots_synced: self.snapshots_synced.load(Ordering::Acquire),
            events_applied: self.events_applied.load(Ordering::Acquire),
            workers_joined: self.workers_joined.load(Ordering::Acquire),
            workers_renewed: self.workers_renewed.load(Ordering::Acquire),
            workers_draining: self.workers_draining.load(Ordering::Acquire),
            workers_departed: self.workers_departed.load(Ordering::Acquire),
            stale_events_ignored: self.stale_events_ignored.load(Ordering::Acquire),
            reconnects: self.reconnects.load(Ordering::Acquire),
        }
    }

    fn set_connected(&self, connected: bool) {
        self.connected.store(connected, Ordering::Release);
    }

    fn sync_from(&self, counters: &MembershipBridgeStats) {
        self.snapshots_synced
            .store(counters.snapshots_synced, Ordering::Release);
        self.events_applied
            .store(counters.events_applied, Ordering::Release);
        self.workers_joined
            .store(counters.workers_joined, Ordering::Release);
        self.workers_renewed
            .store(counters.workers_renewed, Ordering::Release);
        self.workers_draining
            .store(counters.workers_draining, Ordering::Release);
        self.workers_departed
            .store(counters.workers_departed, Ordering::Release);
        self.stale_events_ignored
            .store(counters.stale_events_ignored, Ordering::Release);
        self.reconnects
            .store(counters.reconnects, Ordering::Release);
    }
}

/// Deterministically encode a string-based C0 [`MembershipLocality`] into the compact
/// numeric [`WorkerLocality`] stored in the 64-byte/worker columnar [`WorkerTable`].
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

/// Monotonic per-lease lifecycle lattice matching C0 membership state transitions:
/// within a single `LeaseTerm`, transitions only move forward (`Active -> Draining -> Departed`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum WorkerPhase {
    Active = 0,
    Draining = 1,
    Departed = 2,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct WorkerFenceState {
    lease_term: LeaseTerm,
    lease_renewal_seq: u64,
    phase: WorkerPhase,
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

/// Summary of mutations applied during a single snapshot reconciliation pass.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SnapshotReconcileSummary {
    pub upserted: usize,
    pub evicted: usize,
    pub stale_ignored: usize,
}

/// Stateful membership-to-scheduler translator and live bridge launcher.
///
/// Can be driven directly in deterministic unit tests via [`Self::apply_snapshot`],
/// [`Self::apply_event`], and [`Self::apply_renew_outcome`], or spawned on a background
/// thread via [`Self::spawn`] / [`Self::spawn_for_tables`] /
/// [`crate::SchedulerServer::attach_membership_bridge`].
#[derive(Clone, Debug)]
pub struct MembershipWorkerBridge {
    default_shape_class: ShapeClassId,
    observed: HashMap<WorkerId, WorkerFenceState>,
    stats: MembershipBridgeStats,
}

impl Default for MembershipWorkerBridge {
    fn default() -> Self {
        Self::new(DEFAULT_JOIN_SHAPE_CLASS)
    }
}

impl MembershipWorkerBridge {
    /// Construct a fresh bridge translator with the given default [`ShapeClassId`].
    pub fn new(default_shape_class: ShapeClassId) -> Self {
        Self {
            default_shape_class,
            observed: HashMap::new(),
            stats: MembershipBridgeStats::default(),
        }
    }

    /// Spawn a background membership bridge updating `sink` with RAII shutdown.
    pub fn spawn<S: MembershipWorkerSink>(
        config: MembershipBridgeConfig,
        sink: S,
    ) -> io::Result<MembershipBridgeHandle> {
        config.validate()?;
        let stop = Arc::new(AtomicBool::new(false));
        let wake = Arc::new((Mutex::new(false), Condvar::new()));
        let stats = Arc::new(AtomicBridgeStats::default());

        let stop_bg = Arc::clone(&stop);
        let wake_bg = Arc::clone(&wake);
        let stats_bg = Arc::clone(&stats);

        let handle = thread::Builder::new()
            .name("rvisor-sched-mb-bridge".into())
            .spawn(move || {
                run_bridge_loop(config, sink, stop_bg, wake_bg, stats_bg);
            })?;

        Ok(MembershipBridgeHandle {
            stop,
            wake,
            stats,
            thread: Mutex::new(Some(handle)),
        })
    }

    /// Spawn a background membership bridge directly updating standalone
    /// `(WorkerTable, ReservationTracker)` locks with RAII shutdown.
    pub fn spawn_for_tables(
        config: MembershipBridgeConfig,
        table: Arc<Mutex<WorkerTable>>,
        reservations: Arc<Mutex<ReservationTracker>>,
    ) -> io::Result<MembershipBridgeHandle> {
        Self::spawn(config, (table, reservations))
    }

    /// Snapshot cumulative bridge statistics.
    pub fn stats(&self) -> MembershipBridgeStats {
        self.stats
    }

    /// Return the highest monotonic [`LeaseTerm`] observed for `worker_id`, if any.
    pub fn observed_lease_term(&self, worker_id: WorkerId) -> Option<LeaseTerm> {
        self.observed.get(&worker_id).map(|s| s.lease_term)
    }

    /// Reconcile a full live worker snapshot from C0 membership into `table` and `reservations`.
    ///
    /// - Upserts every live (`Active` / `Draining`) worker respecting monotonic `LeaseTerm` fencing.
    /// - Evicts any previously bridged non-departed worker absent from `workers` and clears
    ///   its pending reservations (handling departures that occurred while disconnected).
    pub fn apply_snapshot(
        &mut self,
        workers: &[WorkerRecord],
        table: &mut WorkerTable,
        reservations: &mut ReservationTracker,
        now: Instant,
    ) -> SnapshotReconcileSummary {
        let mut summary = SnapshotReconcileSummary::default();
        let mut live_ids: HashSet<WorkerId> = HashSet::with_capacity(workers.len());

        for rec in workers {
            if !rec.status.is_departed() {
                live_ids.insert(rec.worker_id);
            }
            match self.apply_worker_record_inner(rec, table, reservations, now) {
                RecordApplyResult::Applied => summary.upserted += 1,
                RecordApplyResult::Evicted => summary.evicted += 1,
                RecordApplyResult::StaleIgnored => summary.stale_ignored += 1,
            }
        }

        // Evict any previously active/draining bridged workers missing from the authoritative snapshot.
        let missing_ids: Vec<(WorkerId, LeaseTerm)> = self
            .observed
            .iter()
            .filter_map(|(&wid, st)| {
                (st.phase != WorkerPhase::Departed && !live_ids.contains(&wid))
                    .then_some((wid, st.lease_term))
            })
            .collect();

        for (wid, lt) in missing_ids {
            if let Some(st) = self.observed.get_mut(&wid) {
                st.phase = WorkerPhase::Departed;
            }
            table.remove(wid);
            reservations.clear_worker(wid);
            self.stats.workers_departed = self.stats.workers_departed.saturating_add(1);
            summary.evicted += 1;
            let _ = lt;
        }

        self.stats.snapshots_synced = self.stats.snapshots_synced.saturating_add(1);
        summary
    }

    /// Apply a single live [`MembershipEvent`] into `table` and `reservations`.
    ///
    /// Returns `true` if the event mutated state, or `false` if it was ignored (e.g. stale
    /// `LeaseTerm`, already departed, or non-worker group event).
    pub fn apply_event(
        &mut self,
        event: &MembershipEvent,
        table: &mut WorkerTable,
        reservations: &mut ReservationTracker,
        now: Instant,
    ) -> bool {
        match event {
            MembershipEvent::WorkerJoined(rec) => {
                match self.apply_worker_record_inner(rec, table, reservations, now) {
                    RecordApplyResult::Applied | RecordApplyResult::Evicted => {
                        self.stats.events_applied = self.stats.events_applied.saturating_add(1);
                        true
                    }
                    RecordApplyResult::StaleIgnored => false,
                }
            }
            MembershipEvent::WorkerDraining {
                worker_id,
                lease_term,
                ..
            } => {
                if self.apply_draining_inner(*worker_id, *lease_term, table) {
                    self.stats.events_applied = self.stats.events_applied.saturating_add(1);
                    true
                } else {
                    false
                }
            }
            MembershipEvent::WorkerDeparted {
                worker_id,
                lease_term,
                ..
            } => {
                if self.apply_departed_inner(*worker_id, *lease_term, table, reservations) {
                    self.stats.events_applied = self.stats.events_applied.saturating_add(1);
                    true
                } else {
                    false
                }
            }
            MembershipEvent::GroupReplicasUpdated { .. } => false,
        }
    }

    /// Apply a committed [`RenewLeaseOutcome`] directly, extending the worker's monotonic
    /// lease deadline and propagating draining state while enforcing monotonic `LeaseTerm` fencing.
    pub fn apply_renew_outcome(
        &mut self,
        outcome: &RenewLeaseOutcome,
        table: &mut WorkerTable,
        reservations: &mut ReservationTracker,
        now: Instant,
    ) -> bool {
        if let Some(prev) = self.observed.get(&outcome.worker_id) {
            if outcome.lease_term < prev.lease_term {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return false;
            }
            if outcome.lease_term == prev.lease_term && prev.phase == WorkerPhase::Departed {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return false;
            }
            if outcome.lease_term == prev.lease_term
                && outcome.lease_renewal_seq < prev.lease_renewal_seq
            {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return false;
            }
        }

        if outcome.status.is_departed() {
            return self.apply_departed_inner(
                outcome.worker_id,
                outcome.lease_term,
                table,
                reservations,
            );
        }

        let Some(expires_at) = compute_lease_deadline(now, outcome.lease_duration_ms) else {
            return false;
        };

        let incoming_phase = if outcome.status.is_draining() {
            WorkerPhase::Draining
        } else {
            WorkerPhase::Active
        };

        let effective_phase = match self.observed.get(&outcome.worker_id) {
            Some(prev) if prev.lease_term == outcome.lease_term => prev.phase.max(incoming_phase),
            _ => incoming_phase,
        };

        self.observed.insert(
            outcome.worker_id,
            WorkerFenceState {
                lease_term: outcome.lease_term,
                lease_renewal_seq: outcome.lease_renewal_seq,
                phase: effective_phase,
            },
        );

        reservations.advance_lease_term(outcome.worker_id, outcome.lease_term);
        let updated_deadline = table.set_lease_expires_at(outcome.worker_id, expires_at);
        if effective_phase == WorkerPhase::Draining {
            table.set_draining(outcome.worker_id, true);
        }
        if updated_deadline {
            self.stats.workers_renewed = self.stats.workers_renewed.saturating_add(1);
            self.stats.events_applied = self.stats.events_applied.saturating_add(1);
        }
        updated_deadline
    }

    fn apply_worker_record_inner(
        &mut self,
        rec: &WorkerRecord,
        table: &mut WorkerTable,
        reservations: &mut ReservationTracker,
        now: Instant,
    ) -> RecordApplyResult {
        let incoming_phase = match rec.status {
            WorkerStatus::Active => WorkerPhase::Active,
            WorkerStatus::Draining { .. } => WorkerPhase::Draining,
            WorkerStatus::Departed { .. } => WorkerPhase::Departed,
        };

        if let Some(prev) = self.observed.get(&rec.worker_id).copied() {
            if rec.lease_term < prev.lease_term {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return RecordApplyResult::StaleIgnored;
            }
            if rec.lease_term == prev.lease_term && prev.phase == WorkerPhase::Departed {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return RecordApplyResult::StaleIgnored;
            }
        }

        if incoming_phase == WorkerPhase::Departed {
            self.apply_departed_inner(rec.worker_id, rec.lease_term, table, reservations);
            return RecordApplyResult::Evicted;
        }

        let locality = membership_locality_to_worker_locality(&rec.locality);
        let prev_fence = self.observed.get(&rec.worker_id).copied();
        let is_same_term = prev_fence.is_some_and(|p| p.lease_term == rec.lease_term);
        let effective_phase = if is_same_term {
            prev_fence.unwrap().phase.max(incoming_phase)
        } else {
            incoming_phase
        };
        let is_renewal =
            is_same_term && rec.lease_renewal_seq > prev_fence.unwrap().lease_renewal_seq;

        let Some(fresh_deadline) = compute_lease_deadline(now, rec.lease_duration_ms) else {
            return RecordApplyResult::StaleIgnored;
        };

        // Preserve live capacity/telemetry and existing lease deadline when re-syncing the
        // exact same `(lease_term, lease_renewal_seq)` so snapshot refreshes never artificially
        // extend an unrenewed lease or wipe live telemetry capacity figures.
        let existing_idx = table.index_of(rec.worker_id);
        let (row, lease_expires_at) = if is_same_term
            && let Some(idx) = existing_idx
            && table.lease_term[idx] == rec.lease_term.0
        {
            let mut existing = table.row(idx);
            existing.region_id = locality.region_id;
            existing.az_id = locality.az_id;
            existing.vpc_id = locality.vpc_id;
            existing.reclaimable = u8::from(rec.probe.reclaimable);
            existing.reclaim_notice_ms = rec.probe.reclaim_notice_ms;
            existing.total_cpu_millis = rec.probe.total_cpu_millis;
            existing.total_memory_mib = rec.probe.total_memory_mib;
            existing.draining = u8::from(effective_phase == WorkerPhase::Draining);

            let deadline = if is_renewal {
                fresh_deadline
            } else {
                table.host_meta[idx].lease_expires_at
            };
            (existing, deadline)
        } else {
            let shape_class = existing_idx
                .map(|idx| table.shape_class[idx])
                .unwrap_or(self.default_shape_class);
            let mut row = WorkerRow::from_probe(
                rec.worker_id,
                rec.lease_term,
                shape_class,
                locality,
                &rec.probe,
            );
            row.draining = u8::from(effective_phase == WorkerPhase::Draining);
            (row, fresh_deadline)
        };

        let host_meta = WorkerHostMeta::from_probe(&rec.probe, lease_expires_at);
        table.upsert(row, host_meta);
        reservations.advance_lease_term(rec.worker_id, rec.lease_term);

        let became_draining = effective_phase == WorkerPhase::Draining
            && prev_fence
                .is_none_or(|p| p.lease_term != rec.lease_term || p.phase < effective_phase);

        self.observed.insert(
            rec.worker_id,
            WorkerFenceState {
                lease_term: rec.lease_term,
                lease_renewal_seq: if is_same_term {
                    prev_fence
                        .unwrap()
                        .lease_renewal_seq
                        .max(rec.lease_renewal_seq)
                } else {
                    rec.lease_renewal_seq
                },
                phase: effective_phase,
            },
        );

        if !is_same_term {
            self.stats.workers_joined = self.stats.workers_joined.saturating_add(1);
        } else if is_renewal {
            self.stats.workers_renewed = self.stats.workers_renewed.saturating_add(1);
        }
        if became_draining {
            self.stats.workers_draining = self.stats.workers_draining.saturating_add(1);
        }

        RecordApplyResult::Applied
    }

    fn apply_draining_inner(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        table: &mut WorkerTable,
    ) -> bool {
        if let Some(prev) = self.observed.get(&worker_id).copied() {
            if lease_term < prev.lease_term {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return false;
            }
            if lease_term == prev.lease_term && prev.phase == WorkerPhase::Departed {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return false;
            }
        }

        let renewal_seq = self
            .observed
            .get(&worker_id)
            .filter(|p| p.lease_term == lease_term)
            .map_or(0, |p| p.lease_renewal_seq);
        self.observed.insert(
            worker_id,
            WorkerFenceState {
                lease_term,
                lease_renewal_seq: renewal_seq,
                phase: WorkerPhase::Draining,
            },
        );

        // Immediately cordon the worker in `WorkerTable` without evicting running jobs.
        let updated = table.set_draining(worker_id, true);
        self.stats.workers_draining = self.stats.workers_draining.saturating_add(1);
        updated
    }

    fn apply_departed_inner(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        table: &mut WorkerTable,
        reservations: &mut ReservationTracker,
    ) -> bool {
        if let Some(prev) = self.observed.get(&worker_id).copied() {
            if lease_term < prev.lease_term {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return false;
            }
            if lease_term == prev.lease_term && prev.phase == WorkerPhase::Departed {
                // Idempotent duplicate departure for the same lease term.
                return false;
            }
        }

        self.observed.insert(
            worker_id,
            WorkerFenceState {
                lease_term,
                lease_renewal_seq: 0,
                phase: WorkerPhase::Departed,
            },
        );
        table.remove(worker_id);
        reservations.clear_worker(worker_id);
        self.stats.workers_departed = self.stats.workers_departed.saturating_add(1);
        true
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum RecordApplyResult {
    Applied,
    Evicted,
    StaleIgnored,
}

fn compute_lease_deadline(now: Instant, lease_duration_ms: u64) -> Option<Instant> {
    let clamped = lease_duration_ms.clamp(1, MAX_LEASE_DURATION_MS);
    now.checked_add(Duration::from_millis(clamped))
}

/// RAII handle to a running background [`MembershipWorkerBridge`] thread.
///
/// Dropping the handle automatically signals shutdown and joins the background
/// thread cleanly so no threads leak across tests or restarts.
pub struct MembershipBridgeHandle {
    stop: Arc<AtomicBool>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    stats: Arc<AtomicBridgeStats>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl MembershipBridgeHandle {
    /// Snapshot the bridge's current connection state and counters.
    pub fn stats(&self) -> MembershipBridgeStats {
        self.stats.snapshot()
    }

    /// Returns `true` when the bridge currently holds an active synchronized membership stream.
    pub fn is_connected(&self) -> bool {
        self.stats.connected.load(Ordering::Acquire)
    }

    /// Signal the background bridge loop to stop and join its thread cleanly (idempotent).
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        {
            let (lock, cv) = &*self.wake;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            *guard = true;
            cv.notify_all();
        }
        if let Some(handle) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
        self.stats.set_connected(false);
    }
}

impl Drop for MembershipBridgeHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_bridge_loop<S: MembershipWorkerSink>(
    config: MembershipBridgeConfig,
    sink: S,
    stop: Arc<AtomicBool>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    shared_stats: Arc<AtomicBridgeStats>,
) {
    let mut bridge = MembershipWorkerBridge::new(config.default_shape_class);
    match config.source.clone() {
        MembershipSource::Tcp(addrs) => {
            run_tcp_bridge_loop(
                &config,
                &addrs,
                &sink,
                &mut bridge,
                &stop,
                &wake,
                &shared_stats,
            );
        }
        MembershipSource::InProcess(node) => {
            run_in_process_bridge_loop(
                &config,
                &node,
                &sink,
                &mut bridge,
                &stop,
                &wake,
                &shared_stats,
            );
        }
    }
    shared_stats.set_connected(false);
    shared_stats.sync_from(&bridge.stats);
}

fn sleep_interruptible(wake: &(Mutex<bool>, Condvar), stop: &AtomicBool, dur: Duration) {
    if dur.is_zero() || stop.load(Ordering::Acquire) {
        return;
    }
    let deadline = Instant::now() + dur;
    let (lock, cv) = wake;
    let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
    while !*stopped && !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let (next, res) = cv
            .wait_timeout(stopped, deadline.saturating_duration_since(now))
            .unwrap_or_else(|e| e.into_inner());
        stopped = next;
        if res.timed_out() {
            break;
        }
    }
}

fn find_leader_client(
    addrs: &[SocketAddr],
    preferred_idx: &mut usize,
    rpc_timeout: Duration,
    stop: &AtomicBool,
) -> Option<(SocketAddr, MembershipClient)> {
    let n = addrs.len();
    for offset in 0..n {
        if stop.load(Ordering::Acquire) {
            return None;
        }
        let idx = (*preferred_idx + offset) % n;
        let addr = addrs[idx];
        let Ok(mut client) = MembershipClient::connect_timeout(addr, rpc_timeout) else {
            continue;
        };
        if let Ok(pong) = client.ping()
            && pong.is_leader
        {
            *preferred_idx = idx;
            return Some((addr, client));
        }
    }
    None
}

fn run_tcp_bridge_loop<S: MembershipWorkerSink>(
    config: &MembershipBridgeConfig,
    addrs: &[SocketAddr],
    sink: &S,
    bridge: &mut MembershipWorkerBridge,
    stop: &AtomicBool,
    wake: &(Mutex<bool>, Condvar),
    shared_stats: &AtomicBridgeStats,
) {
    let mut preferred_idx = 0usize;
    let mut backoff = config.initial_reconnect_backoff;
    let mut ever_connected = false;

    while !stop.load(Ordering::Acquire) {
        let Some((leader_addr, mut rpc_client)) =
            find_leader_client(addrs, &mut preferred_idx, config.rpc_timeout, stop)
        else {
            shared_stats.set_connected(false);
            if ever_connected {
                bridge.stats.reconnects = bridge.stats.reconnects.saturating_add(1);
                shared_stats.sync_from(&bridge.stats);
            }
            sleep_interruptible(wake, stop, backoff);
            backoff = (backoff.saturating_mul(2)).min(config.max_reconnect_backoff);
            continue;
        };

        // 1. Open dedicated event subscription FIRST (registers on the leader's EventHub
        //    before the linearizable snapshot so zero commits can slip through the gap).
        let sub_client = match MembershipClient::connect_timeout(leader_addr, config.rpc_timeout) {
            Ok(c) => c,
            Err(_) => {
                preferred_idx = (preferred_idx + 1) % addrs.len();
                sleep_interruptible(wake, stop, backoff);
                backoff = (backoff.saturating_mul(2)).min(config.max_reconnect_backoff);
                continue;
            }
        };
        let mut event_stream = match sub_client.subscribe_events(false) {
            Ok(s) => s,
            Err(_) => {
                preferred_idx = (preferred_idx + 1) % addrs.len();
                sleep_interruptible(wake, stop, backoff);
                backoff = (backoff.saturating_mul(2)).min(config.max_reconnect_backoff);
                continue;
            }
        };

        // 2. Take an authoritative linearizable snapshot of live workers from the leader.
        let snapshot = match rpc_client.list_workers(false) {
            Ok(workers) => workers,
            Err(_) => {
                event_stream.close();
                preferred_idx = (preferred_idx + 1) % addrs.len();
                if ever_connected {
                    bridge.stats.reconnects = bridge.stats.reconnects.saturating_add(1);
                    shared_stats.sync_from(&bridge.stats);
                }
                sleep_interruptible(wake, stop, backoff);
                backoff = (backoff.saturating_mul(2)).min(config.max_reconnect_backoff);
                continue;
            }
        };

        // 3. Reconcile snapshot into target tables and mark connected.
        let now = Instant::now();
        apply_snapshot_to_sink(bridge, &snapshot, sink, now);
        ever_connected = true;
        backoff = config.initial_reconnect_backoff;
        shared_stats.set_connected(true);
        shared_stats.sync_from(&bridge.stats);

        // 4. Consume real-time pushed events until disconnect, leader step-down, or shutdown.
        let mut last_probe = Instant::now();
        while !stop.load(Ordering::Acquire) {
            match event_stream.recv_timeout(config.event_poll_timeout) {
                Ok(ev) => {
                    let ev_now = Instant::now();
                    apply_event_to_sink(bridge, &ev, sink, ev_now);
                    shared_stats.sync_from(&bridge.stats);
                }
                Err(MembershipError::Timeout) => {
                    if last_probe.elapsed() >= config.leader_probe_interval {
                        last_probe = Instant::now();
                        match rpc_client.ping() {
                            Ok(pong) if pong.is_leader => {}
                            _ => {
                                // Leader stepped down, partitioned, or died: reconnect and resync.
                                break;
                            }
                        }
                    }
                }
                Err(_) => {
                    break;
                }
            }
        }

        event_stream.close();
        shared_stats.set_connected(false);
        if !stop.load(Ordering::Acquire) {
            bridge.stats.reconnects = bridge.stats.reconnects.saturating_add(1);
            shared_stats.sync_from(&bridge.stats);
            preferred_idx = (preferred_idx + 1) % addrs.len();
            sleep_interruptible(wake, stop, backoff);
            backoff = (backoff.saturating_mul(2)).min(config.max_reconnect_backoff);
        }
    }
}

fn run_in_process_bridge_loop<S: MembershipWorkerSink>(
    config: &MembershipBridgeConfig,
    node: &Arc<MembershipNode>,
    sink: &S,
    bridge: &mut MembershipWorkerBridge,
    stop: &AtomicBool,
    wake: &(Mutex<bool>, Condvar),
    shared_stats: &AtomicBridgeStats,
) {
    let mut backoff = config.initial_reconnect_backoff;

    while !stop.load(Ordering::Acquire) && !node.is_stopped() {
        let sub = node.subscribe();
        let Ok((snapshot, _seq)) = node.snapshot_workers_with_event_seq(false) else {
            shared_stats.set_connected(false);
            sleep_interruptible(wake, stop, backoff);
            backoff = (backoff.saturating_mul(2)).min(config.max_reconnect_backoff);
            continue;
        };

        let now = Instant::now();
        apply_snapshot_to_sink(bridge, &snapshot, sink, now);
        backoff = config.initial_reconnect_backoff;
        shared_stats.set_connected(true);
        shared_stats.sync_from(&bridge.stats);

        while !stop.load(Ordering::Acquire) && !node.is_stopped() {
            if sub.dropped_count() > 0 {
                // Subscriber lagged behind queue cap -> close and trigger full snapshot resync.
                break;
            }
            match sub.recv_timeout(config.event_poll_timeout) {
                Ok(ev) => {
                    let ev_now = Instant::now();
                    apply_event_to_sink(bridge, &ev, sink, ev_now);
                    shared_stats.sync_from(&bridge.stats);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Closed) => break,
            }
        }

        sub.close();
        shared_stats.set_connected(false);
        if !stop.load(Ordering::Acquire) && !node.is_stopped() {
            bridge.stats.reconnects = bridge.stats.reconnects.saturating_add(1);
            shared_stats.sync_from(&bridge.stats);
            sleep_interruptible(wake, stop, backoff);
            backoff = (backoff.saturating_mul(2)).min(config.max_reconnect_backoff);
        }
    }
}

fn apply_snapshot_to_sink<S: MembershipWorkerSink>(
    bridge: &mut MembershipWorkerBridge,
    snapshot: &[WorkerRecord],
    sink: &S,
    now: Instant,
) {
    let prev_active: HashMap<WorkerId, LeaseTerm> = bridge
        .observed
        .iter()
        .filter_map(|(&wid, st)| {
            (st.phase != WorkerPhase::Departed).then_some((wid, st.lease_term))
        })
        .collect();

    let mut summary = SnapshotReconcileSummary::default();
    sink.with_tables(&mut |table, reservations| {
        summary = bridge.apply_snapshot(snapshot, table, reservations, now);
    });

    for rec in snapshot {
        if !rec.status.is_departed()
            && let Some(deadline) = compute_lease_deadline(now, rec.lease_duration_ms)
        {
            let loc = membership_locality_to_worker_locality(&rec.locality);
            sink.on_worker_synced(rec, loc, deadline);
            if rec.status.is_draining() {
                sink.on_worker_draining(rec.worker_id, rec.lease_term);
            }
        } else if rec.status.is_departed() {
            sink.on_worker_departed(rec.worker_id, rec.lease_term);
        }
    }
    for (wid, lt) in prev_active {
        if bridge
            .observed
            .get(&wid)
            .is_some_and(|st| st.phase == WorkerPhase::Departed)
        {
            sink.on_worker_departed(wid, lt);
        }
    }
    if summary.upserted > 0 || summary.evicted > 0 {
        sink.notify_change();
    }
}

fn apply_event_to_sink<S: MembershipWorkerSink>(
    bridge: &mut MembershipWorkerBridge,
    ev: &MembershipEvent,
    sink: &S,
    now: Instant,
) {
    let mut changed = false;
    sink.with_tables(&mut |table, reservations| {
        changed = bridge.apply_event(ev, table, reservations, now);
    });
    if !changed {
        return;
    }
    match ev {
        MembershipEvent::WorkerJoined(rec) => {
            if let Some(deadline) = compute_lease_deadline(now, rec.lease_duration_ms) {
                let loc = membership_locality_to_worker_locality(&rec.locality);
                sink.on_worker_synced(rec, loc, deadline);
                if rec.status.is_draining() {
                    sink.on_worker_draining(rec.worker_id, rec.lease_term);
                }
            }
        }
        MembershipEvent::WorkerDraining {
            worker_id,
            lease_term,
            ..
        } => {
            sink.on_worker_draining(*worker_id, *lease_term);
        }
        MembershipEvent::WorkerDeparted {
            worker_id,
            lease_term,
            ..
        } => {
            sink.on_worker_departed(*worker_id, *lease_term);
        }
        MembershipEvent::GroupReplicasUpdated { .. } => {}
    }
    sink.notify_change();
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_infra_membership::DepartureReason;
    use rvisor_protocol::{HostArch, HostProbe, JobId, LeaderTerm};

    fn sample_record(
        worker_id: WorkerId,
        lease_term: u64,
        reclaimable: bool,
        status: WorkerStatus,
        locality: MembershipLocality,
    ) -> WorkerRecord {
        WorkerRecord {
            worker_id,
            identity: format!("worker-{worker_id}"),
            listen_addr: format!("127.0.0.1:{}", 20_000 + worker_id),
            probe: HostProbe {
                arch: HostArch::X86_64,
                cpu_feature_fingerprint: [0x11; 32],
                total_memory_mib: 16_384,
                total_cpu_millis: 8_000,
                has_kvm: true,
                reclaimable,
                reclaim_notice_ms: if reclaimable { 120_000 } else { 0 },
                gpu_count: 0,
                kernel_major: 6,
                kernel_minor: 18,
                page_size_bytes: 4096,
                user_va_bits: 47,
                warden_build_digest: [0x22; 32],
            },
            locality,
            lease_term: LeaseTerm(lease_term),
            lease_renewal_seq: 0,
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x33; 32],
            telemetry_interval_ms: 5_000,
            status,
        }
    }

    #[test]
    fn monotonic_lease_fencing_draining_and_departure_eviction() {
        let mut bridge = MembershipWorkerBridge::default();
        let mut table = WorkerTable::new();
        let mut reservations = ReservationTracker::new(0);
        let now = Instant::now();

        let loc1 = MembershipLocality::new("us-east-1", "us-east-1a", "vpc-alpha");
        let rec1 = sample_record(1, 2, true, WorkerStatus::Active, loc1.clone());
        assert!(bridge.apply_event(
            &MembershipEvent::WorkerJoined(rec1.clone()),
            &mut table,
            &mut reservations,
            now,
        ));
        let row = table.row_by_id(1).expect("worker 1 inserted");
        let expected_loc = membership_locality_to_worker_locality(&loc1);
        assert_eq!(row.locality(), expected_loc);
        assert!(row.is_reclaimable());
        assert!(!row.is_draining());
        assert_eq!(row.lease_term, 2);

        // Stale lower lease_term MUST be ignored completely!
        let stale_rec = sample_record(1, 1, false, WorkerStatus::Active, loc1.clone());
        assert!(!bridge.apply_event(
            &MembershipEvent::WorkerJoined(stale_rec),
            &mut table,
            &mut reservations,
            now,
        ));
        assert!(!bridge.apply_event(
            &MembershipEvent::WorkerDraining {
                worker_id: 1,
                lease_term: LeaseTerm(1),
                drain_until_ms: 5_000,
            },
            &mut table,
            &mut reservations,
            now,
        ));
        assert!(!bridge.apply_event(
            &MembershipEvent::WorkerDeparted {
                worker_id: 1,
                lease_term: LeaseTerm(1),
                reason: DepartureReason::LeaseExpired,
            },
            &mut table,
            &mut reservations,
            now,
        ));
        assert_eq!(bridge.stats().stale_events_ignored, 3);
        assert!(!table.row_by_id(1).unwrap().is_draining());

        // Record a pending reservation on worker 1.
        reservations.record(1, JobId::new(0, 10), 1000, 1024);
        assert_eq!(reservations.total_count(), 1);

        // Current lease_term WorkerDraining immediately cordons without evicting reservations.
        assert!(bridge.apply_event(
            &MembershipEvent::WorkerDraining {
                worker_id: 1,
                lease_term: LeaseTerm(2),
                drain_until_ms: 60_000,
            },
            &mut table,
            &mut reservations,
            now,
        ));
        assert!(table.row_by_id(1).unwrap().is_draining());
        assert_eq!(reservations.total_count(), 1);

        // Replay of WorkerJoined(Active) at SAME lease_term=2 MUST NOT un-cordon!
        assert!(bridge.apply_event(
            &MembershipEvent::WorkerJoined(rec1),
            &mut table,
            &mut reservations,
            now,
        ));
        assert!(table.row_by_id(1).unwrap().is_draining());

        // Lease renewal at same lease_term extends deadline and keeps draining monotonic.
        let renew = RenewLeaseOutcome {
            worker_id: 1,
            lease_term: LeaseTerm(2),
            lease_renewal_seq: 1,
            lease_duration_ms: 60_000,
            fence_margin_ms: 5_000,
            status: WorkerStatus::Draining {
                drain_until_ms: 60_000,
            },
            raft_index: 5,
            leader_term: LeaderTerm(1),
        };
        assert!(bridge.apply_renew_outcome(
            &renew,
            &mut table,
            &mut reservations,
            now + Duration::from_secs(5),
        ));
        assert!(table.row_by_id(1).unwrap().is_draining());

        // WorkerDeparted immediately evicts worker and clears its pending reservations.
        assert!(bridge.apply_event(
            &MembershipEvent::WorkerDeparted {
                worker_id: 1,
                lease_term: LeaseTerm(2),
                reason: DepartureReason::CloudTerminated,
            },
            &mut table,
            &mut reservations,
            now,
        ));
        assert!(table.row_by_id(1).is_none());
        assert_eq!(reservations.total_count(), 0);

        // Rejoin with strictly higher lease_term=3 brings worker back cleanly and advances tracker.
        let rec_rejoin = sample_record(1, 3, true, WorkerStatus::Active, loc1);
        assert!(bridge.apply_event(
            &MembershipEvent::WorkerJoined(rec_rejoin),
            &mut table,
            &mut reservations,
            now,
        ));
        let row3 = table.row_by_id(1).expect("rejoined worker present");
        assert_eq!(row3.lease_term, 3);
        assert!(!row3.is_draining());
    }

    #[test]
    fn snapshot_reconciliation_evicts_departed_and_updates_draining() {
        let mut bridge = MembershipWorkerBridge::default();
        let mut table = WorkerTable::new();
        let mut reservations = ReservationTracker::new(0);
        let now = Instant::now();

        let loc = MembershipLocality::new("1", "10", "100");
        assert_eq!(
            membership_locality_to_worker_locality(&loc),
            WorkerLocality {
                region_id: 1,
                az_id: 10,
                vpc_id: 100,
            }
        );

        let w1 = sample_record(1, 1, false, WorkerStatus::Active, loc.clone());
        let w2 = sample_record(2, 2, true, WorkerStatus::Active, loc.clone());
        bridge.apply_snapshot(&[w1, w2], &mut table, &mut reservations, now);
        assert_eq!(table.len(), 2);
        reservations.record(2, JobId::new(0, 7), 500, 512);

        // Snapshot after reconnect: w1 is now Draining, w2 departed while disconnected, w3 joined.
        let w1_draining = sample_record(
            1,
            1,
            false,
            WorkerStatus::Draining {
                drain_until_ms: 30_000,
            },
            loc.clone(),
        );
        let w3 = sample_record(3, 3, false, WorkerStatus::Active, loc);
        let summary = bridge.apply_snapshot(&[w1_draining, w3], &mut table, &mut reservations, now);
        assert_eq!(summary.upserted, 2);
        assert_eq!(summary.evicted, 1);

        assert!(table.row_by_id(1).unwrap().is_draining());
        assert!(table.row_by_id(2).is_none());
        assert_eq!(reservations.total_count(), 0);
        assert!(!table.row_by_id(3).unwrap().is_draining());
    }
}
