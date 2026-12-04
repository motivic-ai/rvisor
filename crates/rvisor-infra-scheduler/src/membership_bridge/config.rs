//! Configuration, source selection, and atomic statistics for [`super::MembershipWorkerBridge`].

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use rvisor_infra_membership::MembershipNode;
use rvisor_protocol::ShapeClassId;

use crate::table::DEFAULT_JOIN_SHAPE_CLASS;

pub(super) const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(1);
pub(super) const DEFAULT_EVENT_POLL_TIMEOUT: Duration = Duration::from_millis(50);
pub(super) const DEFAULT_INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_millis(20);
pub(super) const DEFAULT_MAX_RECONNECT_BACKOFF: Duration = Duration::from_millis(250);
pub(super) const DEFAULT_LEADER_PROBE_INTERVAL: Duration = Duration::from_millis(250);
pub(super) const DEFAULT_SNAPSHOT_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
pub(super) const MIN_SNAPSHOT_REFRESH_INTERVAL: Duration = Duration::from_millis(50);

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
pub(super) struct AtomicBridgeStats {
    pub(super) connected: AtomicBool,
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
    pub(super) fn snapshot(&self) -> MembershipBridgeStats {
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

    pub(super) fn set_connected(&self, connected: bool) {
        self.connected.store(connected, Ordering::Release);
    }

    pub(super) fn sync_from(&self, counters: &MembershipBridgeStats) {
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
