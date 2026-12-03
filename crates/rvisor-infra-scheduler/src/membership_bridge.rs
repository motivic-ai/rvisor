//! Live bridge subscribing `rvisor-infra-scheduler` to a replicated
//! `rvisor-infra-membership` cluster (over `"RVMB"` TCP or in-process).
//!
//! Responsibilities:
//! - Discovers the current membership Raft leader across configured TCP endpoints,
//!   automatically reconnects on leader failover / disconnect / lag, and performs a
//!   race-free subscribe + linearizable snapshot reconciliation (including departed
//!   tombstones) on every (re)connect.
//! - Periodically reconciles linearizable snapshots while connected (at a cadence
//!   strictly shorter than active workers' lease TTLs) so C0 `RenewLease` bumps
//!   (`lease_renewal_seq`) keep healthy workers continuously schedulable while
//!   unrenewed leases expire on time, keeping the RPC socket alive under continuous
//!   event load and verifying quorum leadership.
//! - Translates [`WorkerRecord`] snapshots, [`MembershipEvent::WorkerJoined`],
//!   lease renewals, [`MembershipEvent::WorkerDraining`], and
//!   [`MembershipEvent::WorkerDeparted`] into O(1) columnar [`WorkerTable`] and
//!   [`ReservationTracker`] updates driven by exact applied transition deltas.
//! - Enforces strict monotonic `(LeaseTerm, WorkerPhase, lease_renewal_seq)` fencing
//!   so stale or out-of-order events can never regress a worker's lease term,
//!   resurrect a departed worker, or un-cordon a draining session.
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
    EventSubscription, Locality as MembershipLocality, MembershipClient, MembershipError,
    MembershipEvent, MembershipNode, RecvTimeoutError, RenewLeaseOutcome, WorkerRecord,
    WorkerStatus,
};
use rvisor_protocol::{LeaseTerm, ShapeClassId, WorkerId};

use crate::reservations::ReservationTracker;
use crate::scheduler::MAX_LEASE_DURATION_MS;
use crate::table::{
    DEFAULT_JOIN_SHAPE_CLASS, WorkerHostMeta, WorkerLocality, WorkerRow, WorkerTable,
};

const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(1);
const DEFAULT_EVENT_POLL_TIMEOUT: Duration = Duration::from_millis(50);
const DEFAULT_INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_millis(20);
const DEFAULT_MAX_RECONNECT_BACKOFF: Duration = Duration::from_millis(250);
const DEFAULT_LEADER_PROBE_INTERVAL: Duration = Duration::from_millis(250);
const DEFAULT_SNAPSHOT_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
const MIN_SNAPSHOT_REFRESH_INTERVAL: Duration = Duration::from_millis(50);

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
    /// Poll slice on event streams so shutdown and timers react promptly.
    pub event_poll_timeout: Duration,
    /// Initial backoff before attempting reconnection after disconnect or failover.
    pub initial_reconnect_backoff: Duration,
    /// Maximum backoff cap between reconnect attempts.
    pub max_reconnect_backoff: Duration,
    /// Interval between leadership health probes on connected TCP streams.
    pub leader_probe_interval: Duration,
    /// Maximum interval between periodic snapshot reconciliations while connected.
    /// Automatically clamped to `<= min_active_lease_duration_ms / 3` (with a 50ms
    /// floor) so C0 lease renewals are always observed before local deadlines expire.
    pub snapshot_refresh_interval: Duration,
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
            snapshot_refresh_interval: DEFAULT_SNAPSHOT_REFRESH_INTERVAL,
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
            snapshot_refresh_interval: DEFAULT_SNAPSHOT_REFRESH_INTERVAL,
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

    pub fn with_snapshot_refresh_interval(mut self, interval: Duration) -> Self {
        self.snapshot_refresh_interval = interval;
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
        if self.snapshot_refresh_interval.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "membership bridge snapshot_refresh_interval must be > 0",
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

/// Per-lease lifecycle state matching C0 membership transitions:
/// within a single `LeaseTerm`, `Active <-> Cordoned` is reversible for ops cordoning,
/// while `Draining` and `Departed` are irreversible forward transitions
/// (`Active | Cordoned -> Draining -> Departed`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum WorkerPhase {
    Active = 0,
    Cordoned = 1,
    Draining = 2,
    Departed = 3,
}

impl WorkerPhase {
    const fn blocks_placement(self) -> bool {
        !matches!(self, Self::Active)
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct WorkerFenceState {
    lease_term: LeaseTerm,
    lease_renewal_seq: u64,
    lease_duration_ms: u64,
    phase: WorkerPhase,
}

/// Exact state transition committed into [`WorkerTable`] / [`ReservationTracker`],
/// used to drive [`MembershipWorkerSink`] callbacks without split-brain deadlines
/// or spurious/stale notifications.
#[derive(Clone, Debug)]
enum AppliedTransition {
    Synced {
        record: Box<WorkerRecord>,
        locality: WorkerLocality,
        lease_expires_at: Instant,
        became_draining: bool,
    },
    Cordoned,
    Uncordoned,
    Draining {
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    },
    Departed {
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    },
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
        let active_sub: Arc<Mutex<Option<Arc<EventSubscription>>>> = Arc::new(Mutex::new(None));

        let stop_bg = Arc::clone(&stop);
        let wake_bg = Arc::clone(&wake);
        let stats_bg = Arc::clone(&stats);
        let active_sub_bg = Arc::clone(&active_sub);

        let handle = thread::Builder::new()
            .name("rvisor-sched-mb-bridge".into())
            .spawn(move || {
                run_bridge_loop(config, sink, stop_bg, wake_bg, stats_bg, active_sub_bg);
            })?;

        Ok(MembershipBridgeHandle {
            stop,
            wake,
            stats,
            active_sub,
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

    /// Compute the effective periodic snapshot refresh interval clamped to
    /// `<= min_active_lease_duration_ms / 3` (with a 50ms floor unless `configured`
    /// is explicitly smaller) so C0 lease renewals are always observed before local
    /// deadlines expire.
    pub fn effective_snapshot_refresh_interval(&self, configured: Duration) -> Duration {
        let mut interval = configured;
        let min_live_ms = self
            .observed
            .values()
            .filter(|st| st.phase != WorkerPhase::Departed && st.lease_duration_ms > 0)
            .map(|st| st.lease_duration_ms)
            .min();
        if let Some(min_ms) = min_live_ms {
            let ttl_cap = Duration::from_millis((min_ms / 3).max(1));
            interval = interval.min(ttl_cap).max(MIN_SNAPSHOT_REFRESH_INTERVAL);
        }
        interval.min(configured)
    }

    /// Reconcile a full worker snapshot from C0 membership into `table` and `reservations`.
    ///
    /// - Upserts every live (`Active` / `Draining`) worker respecting monotonic `LeaseTerm` fencing.
    /// - Records `Departed` tombstones in the fence map so queued pre-snapshot `WorkerJoined`
    ///   events can never resurrect a departed worker, without spuriously counting historical
    ///   departures that were never live in this bridge.
    /// - Evicts any previously bridged non-departed worker absent from `workers` and clears
    ///   its pending reservations (handling departures that occurred while disconnected).
    pub fn apply_snapshot(
        &mut self,
        workers: &[WorkerRecord],
        table: &mut WorkerTable,
        reservations: &mut ReservationTracker,
        now: Instant,
    ) -> SnapshotReconcileSummary {
        let (summary, _) = self.apply_snapshot_with_deltas(workers, table, reservations, now);
        summary
    }

    fn apply_snapshot_with_deltas(
        &mut self,
        workers: &[WorkerRecord],
        table: &mut WorkerTable,
        reservations: &mut ReservationTracker,
        now: Instant,
    ) -> (SnapshotReconcileSummary, Vec<AppliedTransition>) {
        let mut summary = SnapshotReconcileSummary::default();
        let mut deltas = Vec::new();
        let mut live_ids: HashSet<WorkerId> = HashSet::with_capacity(workers.len());

        for rec in workers {
            if !rec.status.is_departed() {
                live_ids.insert(rec.worker_id);
            }
            match self.apply_worker_record_inner(rec, table, reservations, now, true) {
                RecordApplyOutcome::Applied(delta) => {
                    summary.upserted += 1;
                    deltas.push(delta);
                }
                RecordApplyOutcome::Evicted(delta) => {
                    summary.evicted += 1;
                    deltas.push(delta);
                }
                RecordApplyOutcome::Unchanged | RecordApplyOutcome::HistoricalDeparted => {}
                RecordApplyOutcome::StaleIgnored => summary.stale_ignored += 1,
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
            deltas.push(AppliedTransition::Departed {
                worker_id: wid,
                lease_term: lt,
            });
        }

        self.stats.snapshots_synced = self.stats.snapshots_synced.saturating_add(1);
        (summary, deltas)
    }

    /// Apply a single live [`MembershipEvent`] into `table` and `reservations`.
    ///
    /// Returns `true` if the event mutated state, or `false` if it was ignored (e.g. stale
    /// `LeaseTerm`, unchanged replay, already departed, or non-worker group event).
    pub fn apply_event(
        &mut self,
        event: &MembershipEvent,
        table: &mut WorkerTable,
        reservations: &mut ReservationTracker,
        now: Instant,
    ) -> bool {
        self.apply_event_with_delta(event, table, reservations, now)
            .is_some()
    }

    fn apply_event_with_delta(
        &mut self,
        event: &MembershipEvent,
        table: &mut WorkerTable,
        reservations: &mut ReservationTracker,
        now: Instant,
    ) -> Option<AppliedTransition> {
        match event {
            MembershipEvent::WorkerJoined(rec) => {
                match self.apply_worker_record_inner(rec, table, reservations, now, false) {
                    RecordApplyOutcome::Applied(delta) | RecordApplyOutcome::Evicted(delta) => {
                        self.stats.events_applied = self.stats.events_applied.saturating_add(1);
                        Some(delta)
                    }
                    RecordApplyOutcome::Unchanged
                    | RecordApplyOutcome::HistoricalDeparted
                    | RecordApplyOutcome::StaleIgnored => None,
                }
            }
            MembershipEvent::WorkerCordoned {
                worker_id,
                lease_term,
            } => {
                let delta = self.apply_cordoned_inner(*worker_id, *lease_term, table)?;
                self.stats.events_applied = self.stats.events_applied.saturating_add(1);
                Some(delta)
            }
            MembershipEvent::WorkerUncordoned {
                worker_id,
                lease_term,
            } => {
                let delta = self.apply_uncordoned_inner(*worker_id, *lease_term, table)?;
                self.stats.events_applied = self.stats.events_applied.saturating_add(1);
                Some(delta)
            }
            MembershipEvent::WorkerDraining {
                worker_id,
                lease_term,
                ..
            } => {
                let delta = self.apply_draining_inner(*worker_id, *lease_term, table)?;
                self.stats.events_applied = self.stats.events_applied.saturating_add(1);
                Some(delta)
            }
            MembershipEvent::WorkerDeparted {
                worker_id,
                lease_term,
                ..
            } => {
                let delta =
                    self.apply_departed_inner(*worker_id, *lease_term, table, reservations)?;
                self.stats.events_applied = self.stats.events_applied.saturating_add(1);
                Some(delta)
            }
            MembershipEvent::GroupReplicasUpdated { .. }
            | MembershipEvent::RegionStatusChanged(_) => None,
        }
    }

    /// Apply a committed [`RenewLeaseOutcome`] directly, extending the worker's monotonic
    /// lease deadline and propagating draining state while enforcing monotonic
    /// `(LeaseTerm, lease_renewal_seq)` fencing.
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
                && outcome.lease_renewal_seq <= prev.lease_renewal_seq
            {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return false;
            }
        }

        if outcome.status.is_departed() {
            return self
                .apply_departed_inner(outcome.worker_id, outcome.lease_term, table, reservations)
                .is_some();
        }

        let Some(expires_at) = compute_lease_deadline(now, outcome.lease_duration_ms) else {
            return false;
        };

        let incoming_phase = match outcome.status {
            WorkerStatus::Active => WorkerPhase::Active,
            WorkerStatus::Cordoned => WorkerPhase::Cordoned,
            WorkerStatus::Draining { .. } => WorkerPhase::Draining,
            WorkerStatus::Departed { .. } => WorkerPhase::Departed,
        };

        let prev = self.observed.get(&outcome.worker_id).copied();
        let effective_phase = match prev {
            Some(p) if p.lease_term == outcome.lease_term && p.phase >= WorkerPhase::Draining => {
                p.phase.max(incoming_phase)
            }
            _ => incoming_phase,
        };
        let became_draining = effective_phase == WorkerPhase::Draining
            && prev.is_none_or(|p| {
                p.lease_term != outcome.lease_term || p.phase < WorkerPhase::Draining
            });

        self.observed.insert(
            outcome.worker_id,
            WorkerFenceState {
                lease_term: outcome.lease_term,
                lease_renewal_seq: outcome.lease_renewal_seq,
                lease_duration_ms: outcome.lease_duration_ms,
                phase: effective_phase,
            },
        );

        reservations.advance_lease_term(outcome.worker_id, outcome.lease_term);
        let updated_deadline = table.set_lease_expires_at(outcome.worker_id, expires_at);
        if effective_phase.blocks_placement() {
            table.set_draining(outcome.worker_id, true);
        } else if prev.is_some_and(|p| p.phase == WorkerPhase::Cordoned) {
            table.set_draining(outcome.worker_id, false);
        }
        if updated_deadline {
            self.stats.workers_renewed = self.stats.workers_renewed.saturating_add(1);
            if became_draining {
                self.stats.workers_draining = self.stats.workers_draining.saturating_add(1);
            }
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
        from_snapshot: bool,
    ) -> RecordApplyOutcome {
        let incoming_phase = match rec.status {
            WorkerStatus::Active => WorkerPhase::Active,
            WorkerStatus::Cordoned => WorkerPhase::Cordoned,
            WorkerStatus::Draining { .. } => WorkerPhase::Draining,
            WorkerStatus::Departed { .. } => WorkerPhase::Departed,
        };

        let prev_fence = self.observed.get(&rec.worker_id).copied();
        if let Some(prev) = prev_fence {
            if rec.lease_term < prev.lease_term {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return RecordApplyOutcome::StaleIgnored;
            }
            if rec.lease_term == prev.lease_term && prev.phase == WorkerPhase::Departed {
                if incoming_phase == WorkerPhase::Departed {
                    // Idempotent repeat of an already-recorded departed tombstone in snapshots.
                    return RecordApplyOutcome::HistoricalDeparted;
                }
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return RecordApplyOutcome::StaleIgnored;
            }
        }

        if incoming_phase == WorkerPhase::Departed {
            self.observed.insert(
                rec.worker_id,
                WorkerFenceState {
                    lease_term: rec.lease_term,
                    lease_renewal_seq: 0,
                    lease_duration_ms: rec.lease_duration_ms,
                    phase: WorkerPhase::Departed,
                },
            );
            let was_in_table = table.remove(rec.worker_id).is_some();
            reservations.clear_worker(rec.worker_id);
            let was_live_observed = prev_fence.is_some_and(|p| p.phase != WorkerPhase::Departed);
            if was_in_table || was_live_observed {
                self.stats.workers_departed = self.stats.workers_departed.saturating_add(1);
                return RecordApplyOutcome::Evicted(AppliedTransition::Departed {
                    worker_id: rec.worker_id,
                    lease_term: rec.lease_term,
                });
            }
            return RecordApplyOutcome::HistoricalDeparted;
        }

        let locality = membership_locality_to_worker_locality(&rec.locality);
        let is_same_term = prev_fence.is_some_and(|p| p.lease_term == rec.lease_term);
        let effective_phase = if is_same_term {
            let prev_phase = prev_fence.unwrap().phase;
            if prev_phase >= WorkerPhase::Draining {
                prev_phase.max(incoming_phase)
            } else if from_snapshot {
                incoming_phase
            } else {
                prev_phase.max(incoming_phase)
            }
        } else {
            incoming_phase
        };

        let existing_idx = table.index_of(rec.worker_id);
        let existing_same_term_idx =
            existing_idx.filter(|&idx| table.lease_term[idx] == rec.lease_term.0);

        let is_renewal = if is_same_term {
            rec.lease_renewal_seq > prev_fence.unwrap().lease_renewal_seq
        } else {
            existing_same_term_idx.is_some() && rec.lease_renewal_seq > 0
        };

        let Some(fresh_deadline) = compute_lease_deadline(now, rec.lease_duration_ms) else {
            return RecordApplyOutcome::StaleIgnored;
        };

        let became_draining = effective_phase == WorkerPhase::Draining
            && prev_fence
                .is_none_or(|p| p.lease_term != rec.lease_term || p.phase < WorkerPhase::Draining);

        // Preserve live capacity/telemetry and existing lease deadline when re-syncing the
        // exact same `(lease_term, lease_renewal_seq)` so snapshot refreshes never artificially
        // extend an unrenewed lease, wipe live capacity figures, or dirty the columnar table.
        let (row, lease_expires_at, row_changed) = if let Some(idx) = existing_same_term_idx {
            let orig = table.row(idx);
            let mut existing = orig;
            existing.region_id = locality.region_id;
            existing.az_id = locality.az_id;
            existing.vpc_id = locality.vpc_id;
            existing.reclaimable = u8::from(rec.probe.reclaimable);
            existing.reclaim_notice_ms = rec.probe.reclaim_notice_ms;
            existing.total_cpu_millis = rec.probe.total_cpu_millis;
            existing.total_memory_mib = rec.probe.total_memory_mib;
            existing.draining = u8::from(effective_phase.blocks_placement());

            let deadline = if is_renewal {
                fresh_deadline
            } else {
                table.host_meta[idx].lease_expires_at
            };
            (existing, deadline, existing != orig)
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
            row.draining = u8::from(effective_phase.blocks_placement());
            (row, fresh_deadline, true)
        };

        let next_renewal_seq = if is_same_term {
            prev_fence
                .unwrap()
                .lease_renewal_seq
                .max(rec.lease_renewal_seq)
        } else {
            rec.lease_renewal_seq
        };

        self.observed.insert(
            rec.worker_id,
            WorkerFenceState {
                lease_term: rec.lease_term,
                lease_renewal_seq: next_renewal_seq,
                lease_duration_ms: rec.lease_duration_ms,
                phase: effective_phase,
            },
        );

        let gpu_classes_changed = table.worker_gpu_count(rec.worker_id)
            != Some(rec.probe.gpu_count)
            || table.worker_gpu_classes(rec.worker_id) != rec.probe.gpu_classes;

        let vivid_unchanged = existing_same_term_idx.is_some_and(|idx| {
            let meta = table.host_meta[idx];
            meta.vivid == rec.probe.vivid
                && meta.vivid_partial_restore == rec.probe.vivid_partial_restore
        });
        if is_same_term
            && vivid_unchanged
            && !is_renewal
            && !became_draining
            && !row_changed
            && !gpu_classes_changed
        {
            return RecordApplyOutcome::Unchanged;
        }

        let host_meta = WorkerHostMeta::from_probe(&rec.probe, lease_expires_at);
        table.upsert(row, host_meta);
        table.set_worker_gpu_classes(rec.worker_id, rec.probe.gpu_count, &rec.probe.gpu_classes);
        reservations.advance_lease_term(rec.worker_id, rec.lease_term);

        if !is_same_term {
            self.stats.workers_joined = self.stats.workers_joined.saturating_add(1);
        } else if is_renewal {
            self.stats.workers_renewed = self.stats.workers_renewed.saturating_add(1);
        }
        if became_draining {
            self.stats.workers_draining = self.stats.workers_draining.saturating_add(1);
        }

        let mut effective_record = rec.clone();
        if effective_phase == WorkerPhase::Draining && !effective_record.status.is_draining() {
            effective_record.status = WorkerStatus::Draining { drain_until_ms: 0 };
        } else if effective_phase == WorkerPhase::Cordoned && !effective_record.status.is_cordoned()
        {
            effective_record.status = WorkerStatus::Cordoned;
        }

        RecordApplyOutcome::Applied(AppliedTransition::Synced {
            record: Box::new(effective_record),
            locality,
            lease_expires_at,
            became_draining,
        })
    }

    fn apply_cordoned_inner(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        table: &mut WorkerTable,
    ) -> Option<AppliedTransition> {
        let prev = self.observed.get(&worker_id).copied();
        if let Some(prev) = prev {
            if lease_term < prev.lease_term {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return None;
            }
            if lease_term == prev.lease_term && prev.phase >= WorkerPhase::Draining {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return None;
            }
        }

        let already_cordoned =
            prev.is_some_and(|p| p.lease_term == lease_term && p.phase == WorkerPhase::Cordoned);
        let renewal_seq = prev
            .filter(|p| p.lease_term == lease_term)
            .map_or(0, |p| p.lease_renewal_seq);
        let lease_duration_ms = prev
            .filter(|p| p.lease_term == lease_term)
            .map_or(0, |p| p.lease_duration_ms);
        self.observed.insert(
            worker_id,
            WorkerFenceState {
                lease_term,
                lease_renewal_seq: renewal_seq,
                lease_duration_ms,
                phase: WorkerPhase::Cordoned,
            },
        );

        let was_blocked_in_table = table
            .index_of(worker_id)
            .is_some_and(|idx| table.row(idx).is_draining());
        // Stop new placements on the worker without evicting running jobs or triggering drain hooks.
        let updated = table.set_draining(worker_id, true);
        if updated && (!already_cordoned || !was_blocked_in_table) {
            Some(AppliedTransition::Cordoned)
        } else {
            None
        }
    }

    fn apply_uncordoned_inner(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        table: &mut WorkerTable,
    ) -> Option<AppliedTransition> {
        let prev = self.observed.get(&worker_id).copied();
        if let Some(prev) = prev {
            if lease_term < prev.lease_term {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return None;
            }
            if lease_term == prev.lease_term && prev.phase >= WorkerPhase::Draining {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return None;
            }
        }

        let already_active =
            prev.is_some_and(|p| p.lease_term == lease_term && p.phase == WorkerPhase::Active);
        let renewal_seq = prev
            .filter(|p| p.lease_term == lease_term)
            .map_or(0, |p| p.lease_renewal_seq);
        let lease_duration_ms = prev
            .filter(|p| p.lease_term == lease_term)
            .map_or(0, |p| p.lease_duration_ms);
        self.observed.insert(
            worker_id,
            WorkerFenceState {
                lease_term,
                lease_renewal_seq: renewal_seq,
                lease_duration_ms,
                phase: WorkerPhase::Active,
            },
        );

        let was_blocked_in_table = table
            .index_of(worker_id)
            .is_some_and(|idx| table.row(idx).is_draining());
        // Re-admit the uncordoned worker for new placements immediately.
        let updated = table.set_draining(worker_id, false);
        if updated && (!already_active || was_blocked_in_table) {
            Some(AppliedTransition::Uncordoned)
        } else {
            None
        }
    }

    fn apply_draining_inner(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        table: &mut WorkerTable,
    ) -> Option<AppliedTransition> {
        let prev = self.observed.get(&worker_id).copied();
        if let Some(prev) = prev {
            if lease_term < prev.lease_term {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return None;
            }
            if lease_term == prev.lease_term && prev.phase == WorkerPhase::Departed {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return None;
            }
        }

        let already_draining =
            prev.is_some_and(|p| p.lease_term == lease_term && p.phase >= WorkerPhase::Draining);
        let renewal_seq = prev
            .filter(|p| p.lease_term == lease_term)
            .map_or(0, |p| p.lease_renewal_seq);
        let lease_duration_ms = prev
            .filter(|p| p.lease_term == lease_term)
            .map_or(0, |p| p.lease_duration_ms);
        self.observed.insert(
            worker_id,
            WorkerFenceState {
                lease_term,
                lease_renewal_seq: renewal_seq,
                lease_duration_ms,
                phase: WorkerPhase::Draining,
            },
        );

        let was_draining_in_table = table
            .index_of(worker_id)
            .is_some_and(|idx| table.row(idx).is_draining());
        // Immediately cordon the worker in `WorkerTable` without evicting running jobs.
        let updated = table.set_draining(worker_id, true);
        if updated && (!already_draining || !was_draining_in_table) {
            self.stats.workers_draining = self.stats.workers_draining.saturating_add(1);
            Some(AppliedTransition::Draining {
                worker_id,
                lease_term,
            })
        } else {
            None
        }
    }

    fn apply_departed_inner(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        table: &mut WorkerTable,
        reservations: &mut ReservationTracker,
    ) -> Option<AppliedTransition> {
        let prev = self.observed.get(&worker_id).copied();
        if let Some(prev) = prev {
            if lease_term < prev.lease_term {
                self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
                return None;
            }
            if lease_term == prev.lease_term && prev.phase == WorkerPhase::Departed {
                // Idempotent duplicate departure for the same lease term.
                return None;
            }
        }

        self.observed.insert(
            worker_id,
            WorkerFenceState {
                lease_term,
                lease_renewal_seq: 0,
                lease_duration_ms: prev.map_or(0, |p| p.lease_duration_ms),
                phase: WorkerPhase::Departed,
            },
        );
        let was_in_table = table.remove(worker_id).is_some();
        reservations.clear_worker(worker_id);
        let was_live_observed = prev.is_some_and(|p| p.phase != WorkerPhase::Departed);
        if was_in_table || was_live_observed {
            self.stats.workers_departed = self.stats.workers_departed.saturating_add(1);
            Some(AppliedTransition::Departed {
                worker_id,
                lease_term,
            })
        } else {
            None
        }
    }
}

enum RecordApplyOutcome {
    Applied(AppliedTransition),
    Evicted(AppliedTransition),
    Unchanged,
    HistoricalDeparted,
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
    active_sub: Arc<Mutex<Option<Arc<EventSubscription>>>>,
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
        if let Some(sub) = self
            .active_sub
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            sub.close();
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
    active_sub: Arc<Mutex<Option<Arc<EventSubscription>>>>,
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
                &active_sub,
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
        if stop.load(Ordering::Acquire) {
            return None;
        }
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
            if !stop.load(Ordering::Acquire) {
                if ever_connected {
                    bridge.stats.reconnects = bridge.stats.reconnects.saturating_add(1);
                    shared_stats.sync_from(&bridge.stats);
                }
                sleep_interruptible(wake, stop, backoff);
                backoff = (backoff.saturating_mul(2)).min(config.max_reconnect_backoff);
            }
            continue;
        };

        if stop.load(Ordering::Acquire) {
            break;
        }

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
        if stop.load(Ordering::Acquire) {
            break;
        }
        let mut event_stream = match sub_client.subscribe_events(false) {
            Ok(s) => s,
            Err(_) => {
                preferred_idx = (preferred_idx + 1) % addrs.len();
                sleep_interruptible(wake, stop, backoff);
                backoff = (backoff.saturating_mul(2)).min(config.max_reconnect_backoff);
                continue;
            }
        };
        if stop.load(Ordering::Acquire) {
            event_stream.close();
            break;
        }

        // 2. Take an authoritative linearizable snapshot INCLUDING departed tombstones
        //    so `bridge.observed` records `(worker_id, lease_term, Departed)` before
        //    draining any queued events from the subscribe-to-snapshot window.
        let snapshot = match rpc_client.list_workers(true) {
            Ok(workers) => workers,
            Err(_) => {
                event_stream.close();
                preferred_idx = (preferred_idx + 1) % addrs.len();
                if !stop.load(Ordering::Acquire) {
                    if ever_connected {
                        bridge.stats.reconnects = bridge.stats.reconnects.saturating_add(1);
                        shared_stats.sync_from(&bridge.stats);
                    }
                    sleep_interruptible(wake, stop, backoff);
                    backoff = (backoff.saturating_mul(2)).min(config.max_reconnect_backoff);
                }
                continue;
            }
        };
        if stop.load(Ordering::Acquire) {
            event_stream.close();
            break;
        }

        // 3. Reconcile snapshot into target tables and mark connected.
        let now = Instant::now();
        apply_snapshot_to_sink(bridge, &snapshot, sink, now, stop);
        if stop.load(Ordering::Acquire) {
            event_stream.close();
            break;
        }
        ever_connected = true;
        backoff = config.initial_reconnect_backoff;
        shared_stats.set_connected(true);
        shared_stats.sync_from(&bridge.stats);

        // 4. Consume real-time pushed events while periodically reconciling snapshots
        //    (observing C0 lease renewals + verifying quorum leadership via ReadIndex)
        //    on EVERY iteration so sustained event churn never starves `rpc_client`.
        let mut last_snapshot_refresh = Instant::now();
        let mut last_probe = last_snapshot_refresh;
        while !stop.load(Ordering::Acquire) {
            let refresh_interval =
                bridge.effective_snapshot_refresh_interval(config.snapshot_refresh_interval);
            let until_refresh = refresh_interval.saturating_sub(last_snapshot_refresh.elapsed());
            let until_probe = config
                .leader_probe_interval
                .saturating_sub(last_probe.elapsed());
            let poll_wait = config
                .event_poll_timeout
                .min(until_refresh)
                .min(until_probe)
                .max(Duration::from_millis(1));

            match event_stream.recv_timeout(poll_wait) {
                Ok(ev) => {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let ev_now = Instant::now();
                    apply_event_to_sink(bridge, &ev, sink, ev_now, stop);
                    shared_stats.sync_from(&bridge.stats);
                }
                Err(MembershipError::Timeout) => {}
                Err(_) => {
                    break;
                }
            }

            if stop.load(Ordering::Acquire) {
                break;
            }

            let refresh_interval =
                bridge.effective_snapshot_refresh_interval(config.snapshot_refresh_interval);
            if last_snapshot_refresh.elapsed() >= refresh_interval {
                match rpc_client.list_workers(true) {
                    Ok(fresh) => {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        let snap_now = Instant::now();
                        apply_snapshot_to_sink(bridge, &fresh, sink, snap_now, stop);
                        shared_stats.sync_from(&bridge.stats);
                        let done = Instant::now();
                        last_snapshot_refresh = done;
                        last_probe = done;
                    }
                    Err(_) => {
                        // Leader stepped down, partitioned, or died: reconnect and resync.
                        break;
                    }
                }
            } else if last_probe.elapsed() >= config.leader_probe_interval {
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

#[allow(clippy::too_many_arguments)]
fn run_in_process_bridge_loop<S: MembershipWorkerSink>(
    config: &MembershipBridgeConfig,
    node: &Arc<MembershipNode>,
    sink: &S,
    bridge: &mut MembershipWorkerBridge,
    stop: &AtomicBool,
    wake: &(Mutex<bool>, Condvar),
    shared_stats: &AtomicBridgeStats,
    active_sub: &Arc<Mutex<Option<Arc<EventSubscription>>>>,
) {
    let mut backoff = config.initial_reconnect_backoff;

    while !stop.load(Ordering::Acquire) && !node.is_stopped() {
        let sub = Arc::new(node.subscribe());
        {
            let mut slot = active_sub.lock().unwrap_or_else(|e| e.into_inner());
            if stop.load(Ordering::Acquire) {
                sub.close();
                break;
            }
            *slot = Some(Arc::clone(&sub));
        }

        // Snapshot WITH departed tombstones (`include_departed = true`). Because C0 retains
        // departed workers with their highest `LeaseTerm` and `bridge` enforces monotonic
        // `(LeaseTerm, WorkerPhase, lease_renewal_seq)` fencing, any pre-snapshot event
        // already reflected in `snapshot` (including a `WorkerJoined` + `WorkerDeparted`
        // pair committed between `subscribe` and snapshot) is cleanly deduplicated/fenced
        // without transient resurrection.
        let Ok((snapshot, _snapshot_seq)) = node.snapshot_workers_with_event_seq(true) else {
            active_sub.lock().unwrap_or_else(|e| e.into_inner()).take();
            sub.close();
            shared_stats.set_connected(false);
            sleep_interruptible(wake, stop, backoff);
            backoff = (backoff.saturating_mul(2)).min(config.max_reconnect_backoff);
            continue;
        };
        if stop.load(Ordering::Acquire) {
            active_sub.lock().unwrap_or_else(|e| e.into_inner()).take();
            sub.close();
            break;
        }

        let now = Instant::now();
        apply_snapshot_to_sink(bridge, &snapshot, sink, now, stop);
        if stop.load(Ordering::Acquire) {
            active_sub.lock().unwrap_or_else(|e| e.into_inner()).take();
            sub.close();
            break;
        }
        backoff = config.initial_reconnect_backoff;
        shared_stats.set_connected(true);
        shared_stats.sync_from(&bridge.stats);

        let mut last_snapshot_refresh = Instant::now();
        while !stop.load(Ordering::Acquire) && !node.is_stopped() {
            if sub.dropped_count() > 0 {
                // Subscriber lagged behind queue cap -> close and trigger full snapshot resync.
                break;
            }

            let refresh_interval =
                bridge.effective_snapshot_refresh_interval(config.snapshot_refresh_interval);
            let until_refresh = refresh_interval.saturating_sub(last_snapshot_refresh.elapsed());
            let poll_wait = config
                .event_poll_timeout
                .min(until_refresh)
                .max(Duration::from_millis(1));

            match sub.recv_timeout(poll_wait) {
                Ok(ev) => {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let ev_now = Instant::now();
                    apply_event_to_sink(bridge, &ev, sink, ev_now, stop);
                    shared_stats.sync_from(&bridge.stats);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Closed) => break,
            }

            if stop.load(Ordering::Acquire) || node.is_stopped() {
                break;
            }

            let refresh_interval =
                bridge.effective_snapshot_refresh_interval(config.snapshot_refresh_interval);
            if last_snapshot_refresh.elapsed() >= refresh_interval {
                match node.snapshot_workers_with_event_seq(true) {
                    Ok((fresh, _)) => {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        let snap_now = Instant::now();
                        apply_snapshot_to_sink(bridge, &fresh, sink, snap_now, stop);
                        shared_stats.sync_from(&bridge.stats);
                        last_snapshot_refresh = Instant::now();
                    }
                    Err(_) => break,
                }
            }
        }

        active_sub.lock().unwrap_or_else(|e| e.into_inner()).take();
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
    stop: &AtomicBool,
) {
    if stop.load(Ordering::Acquire) {
        return;
    }
    let mut deltas = Vec::new();
    sink.with_tables(&mut |table, reservations| {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let (_, applied) = bridge.apply_snapshot_with_deltas(snapshot, table, reservations, now);
        deltas = applied;
    });
    if deltas.is_empty() || stop.load(Ordering::Acquire) {
        return;
    }
    dispatch_deltas_to_sink(&deltas, sink, stop);
}

fn apply_event_to_sink<S: MembershipWorkerSink>(
    bridge: &mut MembershipWorkerBridge,
    ev: &MembershipEvent,
    sink: &S,
    now: Instant,
    stop: &AtomicBool,
) {
    if stop.load(Ordering::Acquire) {
        return;
    }
    let mut applied = None;
    sink.with_tables(&mut |table, reservations| {
        if stop.load(Ordering::Acquire) {
            return;
        }
        applied = bridge.apply_event_with_delta(ev, table, reservations, now);
    });
    let Some(delta) = applied else {
        return;
    };
    dispatch_deltas_to_sink(&[delta], sink, stop);
}

fn dispatch_deltas_to_sink<S: MembershipWorkerSink>(
    deltas: &[AppliedTransition],
    sink: &S,
    stop: &AtomicBool,
) {
    for delta in deltas {
        if stop.load(Ordering::Acquire) {
            return;
        }
        match delta {
            AppliedTransition::Synced {
                record,
                locality,
                lease_expires_at,
                became_draining,
            } => {
                sink.on_worker_synced(record.as_ref(), *locality, *lease_expires_at);
                if *became_draining && !stop.load(Ordering::Acquire) {
                    sink.on_worker_draining(record.worker_id, record.lease_term);
                }
            }
            AppliedTransition::Cordoned | AppliedTransition::Uncordoned => {}
            AppliedTransition::Draining {
                worker_id,
                lease_term,
            } => {
                sink.on_worker_draining(*worker_id, *lease_term);
            }
            AppliedTransition::Departed {
                worker_id,
                lease_term,
            } => {
                sink.on_worker_departed(*worker_id, *lease_term);
            }
        }
    }
    if !stop.load(Ordering::Acquire) {
        sink.notify_change();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_infra_log::raft::{ClusterConfig, RaftConfig, WalDurability};
    use rvisor_infra_membership::{DepartureReason, MembershipConfig, MembershipServer};
    use rvisor_protocol::{HostArch, HostProbe, JobId, JoinRequest, LeaderTerm, PROTOCOL_VERSION};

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
            tunnel_addr: String::new(),
            probe: HostProbe {
                arch: HostArch::X86_64,
                cpu_feature_fingerprint: [0x11; 32],
                total_memory_mib: 16_384,
                total_cpu_millis: 8_000,
                has_kvm: true,
                vivid: false,
                vivid_partial_restore: false,
                reclaimable,
                reclaim_notice_ms: if reclaimable { 120_000 } else { 0 },
                gpu_count: 0,
                kernel_major: 6,
                kernel_minor: 18,
                page_size_bytes: 4096,
                user_va_bits: 47,
                warden_build_digest: [0x22; 32],
                gpu_classes: Vec::new(),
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

    struct RecordingSink {
        tables: Mutex<(WorkerTable, ReservationTracker)>,
        synced: Mutex<Vec<(WorkerId, LeaseTerm, Instant, bool)>>,
        draining: Mutex<Vec<(WorkerId, LeaseTerm)>>,
        departed: Mutex<Vec<(WorkerId, LeaseTerm)>>,
        notifies: AtomicU64,
    }

    impl RecordingSink {
        fn new() -> Self {
            Self {
                tables: Mutex::new((WorkerTable::new(), ReservationTracker::new(0))),
                synced: Mutex::new(Vec::new()),
                draining: Mutex::new(Vec::new()),
                departed: Mutex::new(Vec::new()),
                notifies: AtomicU64::new(0),
            }
        }
    }

    impl MembershipWorkerSink for Arc<RecordingSink> {
        fn with_tables(&self, f: &mut dyn FnMut(&mut WorkerTable, &mut ReservationTracker)) {
            let mut g = self.tables.lock().unwrap();
            let (ref mut t, ref mut r) = *g;
            f(t, r);
        }

        fn on_worker_synced(
            &self,
            record: &WorkerRecord,
            _locality: WorkerLocality,
            lease_expires_at: Instant,
        ) {
            self.synced.lock().unwrap().push((
                record.worker_id,
                record.lease_term,
                lease_expires_at,
                record.status.is_draining(),
            ));
        }

        fn on_worker_draining(&self, worker_id: WorkerId, lease_term: LeaseTerm) {
            self.draining.lock().unwrap().push((worker_id, lease_term));
        }

        fn on_worker_departed(&self, worker_id: WorkerId, lease_term: LeaseTerm) {
            self.departed.lock().unwrap().push((worker_id, lease_term));
        }

        fn notify_change(&self) {
            self.notifies.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn membership_snapshots_refresh_both_vivid_capabilities_without_a_lease_renewal() {
        let mut bridge = MembershipWorkerBridge::default();
        let mut table = WorkerTable::new();
        let mut reservations = ReservationTracker::new(0);
        let now = Instant::now();
        let mut rec = sample_record(
            1,
            1,
            false,
            WorkerStatus::Active,
            MembershipLocality::new("us-east-1", "us-east-1a", "vpc-alpha"),
        );
        rec.probe.has_kvm = true;
        for (vivid, partial) in [(false, false), (true, false), (true, true), (false, false)] {
            rec.probe.vivid = vivid;
            rec.probe.vivid_partial_restore = partial;
            bridge.apply_snapshot(
                std::slice::from_ref(&rec),
                &mut table,
                &mut reservations,
                now,
            );
            let meta = table.host_meta[table.index_of(1).unwrap()];
            assert_eq!((meta.vivid, meta.vivid_partial_restore), (vivid, partial));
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
        assert_eq!(bridge.stats().workers_draining, 1);

        // Duplicate WorkerDraining at the same lease_term MUST NOT double-count workers_draining.
        assert!(!bridge.apply_event(
            &MembershipEvent::WorkerDraining {
                worker_id: 1,
                lease_term: LeaseTerm(2),
                drain_until_ms: 60_000,
            },
            &mut table,
            &mut reservations,
            now,
        ));
        assert_eq!(bridge.stats().workers_draining, 1);

        // Replay of WorkerJoined(Active) at SAME lease_term=2 MUST NOT un-cordon or mutate state!
        assert!(!bridge.apply_event(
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
        let deadline_after_renew = table.host_meta[table.index_of(1).unwrap()].lease_expires_at;
        assert!(table.row_by_id(1).unwrap().is_draining());
        assert_eq!(bridge.stats().workers_renewed, 1);

        // Replaying the EXACT same `(lease_term, lease_renewal_seq)` MUST NOT extend the
        // deadline or increment `workers_renewed`.
        assert!(!bridge.apply_renew_outcome(
            &renew,
            &mut table,
            &mut reservations,
            now + Duration::from_secs(20),
        ));
        assert_eq!(
            table.host_meta[table.index_of(1).unwrap()].lease_expires_at,
            deadline_after_renew
        );
        assert_eq!(bridge.stats().workers_renewed, 1);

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

    #[test]
    fn subscribe_before_snapshot_departed_worker_never_resurrects() {
        // Reproduces the subscribe-before-snapshot race window:
        // 1. Worker 9 joins at lease_term=5 and immediately departs at lease_term=5
        //    BEFORE the bridge takes its initial `include_departed = true` snapshot.
        // 2. Snapshot contains Worker 9 as Departed(lease_term=5).
        // 3. The queued `WorkerJoined(w=9, lt=5)` and `WorkerDeparted(w=9, lt=5)` arrive
        //    from the event stream.
        // Worker 9 MUST NEVER resurrect into WorkerTable and MUST NOT fire spurious
        // `on_worker_synced` or `on_worker_departed` callbacks.
        let mut bridge = MembershipWorkerBridge::default();
        let sink = Arc::new(RecordingSink::new());
        let stop = AtomicBool::new(false);
        let now = Instant::now();
        let loc = MembershipLocality::new("us-east-1", "us-east-1a", "vpc-1");

        let departed_snap = sample_record(
            9,
            5,
            true,
            WorkerStatus::Departed {
                reason: DepartureReason::CloudTerminated,
            },
            loc.clone(),
        );
        apply_snapshot_to_sink(&mut bridge, &[departed_snap], &sink, now, &stop);
        assert_eq!(bridge.stats().workers_departed, 0);
        assert!(sink.departed.lock().unwrap().is_empty());
        assert!(sink.synced.lock().unwrap().is_empty());
        assert!(sink.tables.lock().unwrap().0.row_by_id(9).is_none());

        // Queued WorkerJoined(lt=5) from before snapshot must be fenced out cleanly.
        let queued_join = sample_record(9, 5, true, WorkerStatus::Active, loc);
        apply_event_to_sink(
            &mut bridge,
            &MembershipEvent::WorkerJoined(queued_join),
            &sink,
            now + Duration::from_millis(5),
            &stop,
        );
        assert!(sink.tables.lock().unwrap().0.row_by_id(9).is_none());
        assert!(sink.synced.lock().unwrap().is_empty());
        assert_eq!(bridge.stats().stale_events_ignored, 1);

        // Queued WorkerDeparted(lt=5) is an idempotent no-op.
        apply_event_to_sink(
            &mut bridge,
            &MembershipEvent::WorkerDeparted {
                worker_id: 9,
                lease_term: LeaseTerm(5),
                reason: DepartureReason::CloudTerminated,
            },
            &sink,
            now + Duration::from_millis(6),
            &stop,
        );
        assert!(sink.tables.lock().unwrap().0.row_by_id(9).is_none());
        assert!(sink.departed.lock().unwrap().is_empty());
        assert_eq!(bridge.stats().workers_departed, 0);
    }

    #[test]
    fn sink_deltas_never_extend_unrenewed_leases_or_emit_stale_callbacks() {
        let mut bridge = MembershipWorkerBridge::default();
        let sink = Arc::new(RecordingSink::new());
        let stop = AtomicBool::new(false);
        let t0 = Instant::now();
        let loc = MembershipLocality::new("us-west-2", "us-west-2a", "vpc-2");

        let mut w1 = sample_record(1, 1, false, WorkerStatus::Active, loc.clone());
        apply_snapshot_to_sink(&mut bridge, &[w1.clone()], &sink, t0, &stop);
        assert_eq!(sink.synced.lock().unwrap().len(), 1);
        let initial_deadline = sink.synced.lock().unwrap()[0].2;

        // Periodic snapshot refresh 10s later with UNCHANGED `(lease_term, lease_renewal_seq)`
        // MUST emit ZERO sink callbacks and NEVER extend `lease_expires_at`!
        apply_snapshot_to_sink(
            &mut bridge,
            &[w1.clone()],
            &sink,
            t0 + Duration::from_secs(10),
            &stop,
        );
        assert_eq!(sink.synced.lock().unwrap().len(), 1);
        {
            let g = sink.tables.lock().unwrap();
            let idx = g.0.index_of(1).unwrap();
            assert_eq!(g.0.host_meta[idx].lease_expires_at, initial_deadline);
        }

        // Metadata-only change without renewal preserves original `lease_expires_at`.
        w1.locality = MembershipLocality::new("us-west-2", "us-west-2b", "vpc-2");
        apply_snapshot_to_sink(
            &mut bridge,
            &[w1.clone()],
            &sink,
            t0 + Duration::from_secs(12),
            &stop,
        );
        assert_eq!(sink.synced.lock().unwrap().len(), 2);
        assert_eq!(sink.synced.lock().unwrap()[1].2, initial_deadline);

        // Actual lease renewal (`lease_renewal_seq` bumped) advances `lease_expires_at`!
        w1.lease_renewal_seq = 1;
        let t_renew = t0 + Duration::from_secs(15);
        apply_snapshot_to_sink(&mut bridge, &[w1.clone()], &sink, t_renew, &stop);
        assert_eq!(sink.synced.lock().unwrap().len(), 3);
        let renewed_deadline = sink.synced.lock().unwrap()[2].2;
        assert!(renewed_deadline > initial_deadline);
        {
            let g = sink.tables.lock().unwrap();
            let idx = g.0.index_of(1).unwrap();
            assert_eq!(g.0.host_meta[idx].lease_expires_at, renewed_deadline);
        }

        // `WorkerJoined` carrying a `Departed` status must route to `on_worker_departed`,
        // NEVER `on_worker_synced`!
        let mut departed_join = w1;
        departed_join.status = WorkerStatus::Departed {
            reason: DepartureReason::LeaseExpired,
        };
        apply_event_to_sink(
            &mut bridge,
            &MembershipEvent::WorkerJoined(departed_join),
            &sink,
            t0 + Duration::from_secs(16),
            &stop,
        );
        assert_eq!(sink.synced.lock().unwrap().len(), 3);
        assert_eq!(sink.departed.lock().unwrap().len(), 1);
        assert_eq!(sink.departed.lock().unwrap()[0], (1, LeaseTerm(1)));
        assert!(sink.tables.lock().unwrap().0.row_by_id(1).is_none());
    }

    #[test]
    fn live_bridge_observes_renewals_and_expires_unrenewed_short_leases() {
        let bound = MembershipNode::bind_ephemeral().expect("bind raft");
        let cluster_cfg = ClusterConfig::voters_only(vec![(1, bound.addr)]);
        let raft_cfg = RaftConfig::new(1, cluster_cfg, WalDurability::InMemory, None);
        let mb_cfg = MembershipConfig {
            lease_duration_ms: 400,
            fence_margin_ms: 50,
            sweep_interval: Duration::from_millis(25),
            ..MembershipConfig::default()
        };
        let node =
            Arc::new(MembershipNode::spawn(mb_cfg, raft_cfg, Some(bound)).expect("spawn C0"));
        let dl = Instant::now() + Duration::from_secs(5);
        while !node.is_leader() && Instant::now() < dl {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(node.is_leader());

        let server = MembershipServer::bind_ephemeral(Arc::clone(&node)).expect("bind server");
        let table = Arc::new(Mutex::new(WorkerTable::new()));
        let reservations = Arc::new(Mutex::new(ReservationTracker::new(0)));

        let handle = MembershipWorkerBridge::spawn_for_tables(
            MembershipBridgeConfig::tcp(vec![server.local_addr()]),
            Arc::clone(&table),
            Arc::clone(&reservations),
        )
        .expect("spawn bridge");

        let wait_dl = Instant::now() + Duration::from_secs(5);
        while !handle.is_connected() && Instant::now() < wait_dl {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(handle.is_connected());

        let mk_join = |id: &str, port: u16| JoinRequest {
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
            identity: id.into(),
            listen_addr: format!("127.0.0.1:{port}"),
            tunnel_addr: String::new(),
            probe: HostProbe {
                arch: HostArch::X86_64,
                cpu_feature_fingerprint: [0x11; 32],
                total_memory_mib: 8_192,
                total_cpu_millis: 4_000,
                has_kvm: true,
                vivid: false,
                vivid_partial_restore: false,
                reclaimable: false,
                reclaim_notice_ms: 0,
                gpu_count: 0,
                kernel_major: 6,
                kernel_minor: 18,
                page_size_bytes: 4096,
                user_va_bits: 47,
                warden_build_digest: [0x22; 32],
                gpu_classes: Vec::new(),
            },
        };
        let loc = MembershipLocality::new("us-east-1", "us-east-1a", "vpc-renew");
        let w_renew = node
            .join_with_locality(mk_join("renewing-w", 49_001), loc.clone())
            .expect("join renewing");
        let w_expire = node
            .join_with_locality(mk_join("expiring-w", 49_002), loc)
            .expect("join expiring");

        let wid_renew = w_renew.record.worker_id;
        let lt_renew = w_renew.record.lease_term;
        let wid_expire = w_expire.record.worker_id;

        let wait_both = Instant::now() + Duration::from_secs(5);
        while Instant::now() < wait_both {
            let t = table.lock().unwrap();
            if t.row_by_id(wid_renew).is_some() && t.row_by_id(wid_expire).is_some() {
                break;
            }
            drop(t);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(table.lock().unwrap().row_by_id(wid_renew).is_some());
        assert!(table.lock().unwrap().row_by_id(wid_expire).is_some());

        // Renew `wid_renew` continuously for > 950ms (> 2.3x its 400ms lease TTL) while
        // letting `wid_expire` lapse unrenewed!
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(950) {
            node.renew_lease(wid_renew, lt_renew, false, 0)
                .expect("renew healthy worker");
            {
                let t = table.lock().unwrap();
                let idx = t
                    .index_of(wid_renew)
                    .expect("renewing worker must remain in WorkerTable throughout");
                assert!(
                    t.host_meta[idx].lease_expires_at > Instant::now(),
                    "renewing worker lease_expires_at must stay live across >2x TTL"
                );
            }
            thread::sleep(Duration::from_millis(100));
        }

        // Wait briefly for `wid_expire` to be evicted by C0 sweep.
        let exp_dl = Instant::now() + Duration::from_secs(3);
        while table.lock().unwrap().row_by_id(wid_expire).is_some() && Instant::now() < exp_dl {
            let _ = node.renew_lease(wid_renew, lt_renew, false, 0);
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            table.lock().unwrap().row_by_id(wid_expire).is_none(),
            "non-renewing worker must expire and be evicted"
        );
        {
            let t = table.lock().unwrap();
            let idx = t
                .index_of(wid_renew)
                .expect("renewing worker must remain present");
            assert!(t.host_meta[idx].lease_expires_at > Instant::now());
        }
        assert!(
            handle.stats().workers_renewed >= 2,
            "bridge must observe periodic C0 renewals: {:?}",
            handle.stats()
        );

        let shutdown_start = Instant::now();
        handle.shutdown();
        assert!(
            shutdown_start.elapsed() < Duration::from_secs(1),
            "bridge shutdown must return promptly"
        );
        server.shutdown();
        node.shutdown();
    }

    #[test]
    fn cordoned_worker_stops_new_placements_and_uncordon_readmits_without_eviction() {
        let mut bridge = MembershipWorkerBridge::default();
        let sink = Arc::new(RecordingSink::new());
        let stop = AtomicBool::new(false);
        let now = Instant::now();
        let loc = MembershipLocality::new("us-east-1", "us-east-1a", "vpc-1");

        // 1. Join worker -> Active and eligible for placement.
        let rec = sample_record(10, 2, false, WorkerStatus::Active, loc.clone());
        apply_event_to_sink(
            &mut bridge,
            &MembershipEvent::WorkerJoined(rec.clone()),
            &sink,
            now,
            &stop,
        );
        {
            let g = sink.tables.lock().unwrap();
            let row = g.0.row_by_id(10).expect("worker present");
            assert!(!row.is_draining());
            assert!(
                g.0.host_meta[g.0.index_of(10).unwrap()]
                    .passes_host_liveness_and_guardrails(row.is_draining(), now)
            );
        }

        // 2. WorkerCordoned -> stops new placements WITHOUT removing worker or firing draining hook.
        apply_event_to_sink(
            &mut bridge,
            &MembershipEvent::WorkerCordoned {
                worker_id: 10,
                lease_term: LeaseTerm(2),
            },
            &sink,
            now + Duration::from_millis(5),
            &stop,
        );
        {
            let g = sink.tables.lock().unwrap();
            let row =
                g.0.row_by_id(10)
                    .expect("cordoned worker must remain in table");
            assert!(
                row.is_draining(),
                "cordoned worker must block new placements"
            );
            assert!(
                !g.0.host_meta[g.0.index_of(10).unwrap()]
                    .passes_host_liveness_and_guardrails(row.is_draining(), now)
            );
        }
        assert_eq!(bridge.stats().workers_draining, 0);
        assert_eq!(bridge.stats().workers_departed, 0);
        assert!(sink.draining.lock().unwrap().is_empty());
        assert!(sink.departed.lock().unwrap().is_empty());

        // Queued pre-cordon WorkerJoined(Active) for the same lease_term must NOT uncordon it.
        apply_event_to_sink(
            &mut bridge,
            &MembershipEvent::WorkerJoined(rec.clone()),
            &sink,
            now + Duration::from_millis(6),
            &stop,
        );
        assert!(
            sink.tables
                .lock()
                .unwrap()
                .0
                .row_by_id(10)
                .unwrap()
                .is_draining()
        );

        // 3. WorkerUncordoned -> restores Active so worker immediately accepts new placements.
        apply_event_to_sink(
            &mut bridge,
            &MembershipEvent::WorkerUncordoned {
                worker_id: 10,
                lease_term: LeaseTerm(2),
            },
            &sink,
            now + Duration::from_millis(10),
            &stop,
        );
        {
            let g = sink.tables.lock().unwrap();
            let row = g.0.row_by_id(10).expect("uncordoned worker present");
            assert!(
                !row.is_draining(),
                "uncordoned worker must accept new placements again"
            );
            assert!(
                g.0.host_meta[g.0.index_of(10).unwrap()]
                    .passes_host_liveness_and_guardrails(row.is_draining(), now)
            );
        }

        // 4. Authoritative snapshot can transition Active -> Cordoned -> Active.
        let mut snap_rec = rec.clone();
        snap_rec.status = WorkerStatus::Cordoned;
        apply_snapshot_to_sink(
            &mut bridge,
            &[snap_rec],
            &sink,
            now + Duration::from_millis(15),
            &stop,
        );
        assert!(
            sink.tables
                .lock()
                .unwrap()
                .0
                .row_by_id(10)
                .unwrap()
                .is_draining()
        );
        assert_eq!(bridge.stats().workers_draining, 0);

        apply_snapshot_to_sink(
            &mut bridge,
            &[rec],
            &sink,
            now + Duration::from_millis(20),
            &stop,
        );
        assert!(
            !sink
                .tables
                .lock()
                .unwrap()
                .0
                .row_by_id(10)
                .unwrap()
                .is_draining()
        );

        // 5. Cordoned -> Draining fires draining hook, and subsequent Uncordoned is rejected as stale.
        apply_event_to_sink(
            &mut bridge,
            &MembershipEvent::WorkerCordoned {
                worker_id: 10,
                lease_term: LeaseTerm(2),
            },
            &sink,
            now + Duration::from_millis(25),
            &stop,
        );
        apply_event_to_sink(
            &mut bridge,
            &MembershipEvent::WorkerDraining {
                worker_id: 10,
                lease_term: LeaseTerm(2),
                drain_until_ms: 60_000,
            },
            &sink,
            now + Duration::from_millis(30),
            &stop,
        );
        assert_eq!(bridge.stats().workers_draining, 1);
        assert_eq!(sink.draining.lock().unwrap().len(), 1);

        let stale_before = bridge.stats().stale_events_ignored;
        apply_event_to_sink(
            &mut bridge,
            &MembershipEvent::WorkerUncordoned {
                worker_id: 10,
                lease_term: LeaseTerm(2),
            },
            &sink,
            now + Duration::from_millis(35),
            &stop,
        );
        assert_eq!(bridge.stats().stale_events_ignored, stale_before + 1);
        assert!(
            sink.tables
                .lock()
                .unwrap()
                .0
                .row_by_id(10)
                .unwrap()
                .is_draining(),
            "draining worker must never be uncordoned back to Active"
        );
    }
}
