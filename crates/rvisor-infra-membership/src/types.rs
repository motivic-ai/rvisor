//! Core domain types for replicated worker membership, monotonic leases,
//! immediate membership push events, and the group-to-replica-set directory.

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::NodeId;
use rvisor_protocol::{
    HostProbe, JoinResponse, LeaderTerm, LeaseTerm, ShardId, WireError, WorkerId,
};

use crate::error::MembershipError;

/// Default monotonic worker lease duration (30 seconds).
pub const DEFAULT_LEASE_DURATION_MS: u64 = 30_000;

/// Maximum permitted monotonic worker lease duration (365 days), ensuring
/// `Instant::now().checked_add(...)` never overflows into an unbounded lease.
pub const MAX_LEASE_DURATION_MS: u64 = 365 * 24 * 3600 * 1000;

/// Default monotonic worker fence margin (5 seconds, strictly shorter than lease).
pub const DEFAULT_FENCE_MARGIN_MS: u64 = 5_000;

/// Default worker telemetry cadence advertised in [`JoinResponse`].
pub const DEFAULT_TELEMETRY_INTERVAL_MS: u32 = 5_000;

/// Default interval between leader monotonic lease-expiry sweeps (50 ms).
pub const DEFAULT_SWEEP_INTERVAL_MS: u64 = 50;

/// Maximum replicas allowed in a single group directory entry.
pub const MAX_GROUP_REPLICAS: usize = 128;

/// Maximum permitted length in bytes of a region identifier in [`RegionStatusRecord`].
pub const MAX_REGION_ID_LEN: usize = 64;

/// Maximum permitted length in bytes of the reason string in [`RegionStatusRecord`].
pub const MAX_REGION_REASON_LEN: usize = 256;

/// Locality coordinates for a worker (region, availability zone, VPC).
///
/// Used by the scheduler to rank placement and drain targets nearest-first
/// (VPC -> AZ -> region) and by M11 region evacuation to verify emptiness.
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct Locality {
    pub region_id: String,
    pub az_id: String,
    pub vpc_id: String,
}

impl Locality {
    pub fn new(
        region_id: impl Into<String>,
        az_id: impl Into<String>,
        vpc_id: impl Into<String>,
    ) -> Self {
        Self {
            region_id: region_id.into(),
            az_id: az_id.into(),
            vpc_id: vpc_id.into(),
        }
    }
}

/// Reason why a worker transitioned to [`WorkerStatus::Departed`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum DepartureReason {
    /// Worker failed to renew its lease before its monotonic lease duration elapsed.
    LeaseExpired = 1,
    /// Cloud provider confirmed the underlying instance was terminated (fast path).
    CloudTerminated = 2,
    /// Worker finished draining and departed cleanly.
    DrainCompleted = 3,
}

impl DepartureReason {
    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            1 => Ok(Self::LeaseExpired),
            2 => Ok(Self::CloudTerminated),
            3 => Ok(Self::DrainCompleted),
            other => Err(WireError::InvalidDiscriminant {
                field: "membership.departure_reason",
                value: u64::from(other),
            }),
        }
    }
}

/// Lifecycle state of a registered worker in the replicated membership table.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum WorkerStatus {
    /// Worker is live, holds an active monotonic lease, and accepts new placements.
    Active,
    /// Worker is draining ("draining until T") and refuses new placements while
    /// evacuating existing jobs within `drain_until_ms` monotonic milliseconds.
    Draining { drain_until_ms: u64 },
    /// Worker has departed; switches and schedulers must evict it immediately.
    Departed { reason: DepartureReason },
    /// Worker is ops-cordoned: new placements stop, existing jobs continue running
    /// undisturbed, and the autoscaler does not drain or terminate the host.
    /// Can be uncordoned back to [`Self::Active`] or transitioned forward to [`Self::Draining`].
    Cordoned,
}

impl WorkerStatus {
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Active)
    }

    pub const fn is_cordoned(self) -> bool {
        matches!(self, Self::Cordoned)
    }

    pub const fn is_draining(self) -> bool {
        matches!(self, Self::Draining { .. })
    }

    pub const fn is_departed(self) -> bool {
        matches!(self, Self::Departed { .. })
    }
}

/// Replicated membership record for a single worker.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerRecord {
    pub worker_id: WorkerId,
    pub identity: String,
    pub listen_addr: String,
    /// UDP address (`ip:port`) other workers' switches send tunnelled sandbox traffic to,
    /// or empty if the worker has no tunnel.
    pub tunnel_addr: String,
    pub probe: HostProbe,
    pub locality: Locality,
    pub lease_term: LeaseTerm,
    /// Monotonic counter bumped on each lease renewal within `lease_term`
    /// (reset to `0` on join/rejoin). Used to fence stale lease-expiry sweeps.
    pub lease_renewal_seq: u64,
    pub lease_duration_ms: u64,
    pub fence_margin_ms: u64,
    pub tunnel_key: [u8; 32],
    pub telemetry_interval_ms: u32,
    pub status: WorkerStatus,
}

impl WorkerRecord {
    /// Build the 1-RTT [`JoinResponse`] corresponding to this committed worker record.
    pub fn to_join_response(&self, negotiated_protocol_version: u16) -> JoinResponse {
        JoinResponse {
            negotiated_protocol_version,
            worker_id: self.worker_id,
            lease_term: self.lease_term,
            lease_duration_ms: self.lease_duration_ms,
            fence_margin_ms: self.fence_margin_ms,
            tunnel_key: self.tunnel_key,
            telemetry_interval_ms: self.telemetry_interval_ms,
        }
    }
}

/// Result returned when a worker `join` commits through Raft.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JoinOutcome {
    pub response: JoinResponse,
    pub record: WorkerRecord,
    pub raft_index: u64,
    pub leader_term: LeaderTerm,
}

/// Result returned when a worker lease renewal commits through Raft.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenewLeaseOutcome {
    pub worker_id: WorkerId,
    pub lease_term: LeaseTerm,
    pub lease_renewal_seq: u64,
    pub lease_duration_ms: u64,
    pub fence_margin_ms: u64,
    pub status: WorkerStatus,
    pub raft_index: u64,
    pub leader_term: LeaderTerm,
}

/// Kind of replicated Raft consensus group stored in the membership directory
/// for shard discovery and cross-region evacuation.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(u8)]
pub enum GroupKind {
    /// Request-log shard (`id` = `ShardId` as `u64`).
    LogShard = 1,
    /// Shared volume metadata group (`id` = volume id).
    Volume = 2,
    /// Worker membership group itself (`id` = 0).
    Membership = 3,
    /// Manifest registry group (`id` = registry partition id).
    Registry = 4,
    /// Public egress-address pool owning group (`id` = pool id).
    EgressPool = 5,
}

impl GroupKind {
    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            1 => Ok(Self::LogShard),
            2 => Ok(Self::Volume),
            3 => Ok(Self::Membership),
            4 => Ok(Self::Registry),
            5 => Ok(Self::EgressPool),
            other => Err(WireError::InvalidDiscriminant {
                field: "membership.group_kind",
                value: u64::from(other),
            }),
        }
    }
}

/// Globally unique identifier of a replicated consensus group in the group directory.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct GroupId {
    pub kind: GroupKind,
    pub id: u64,
}

impl GroupId {
    pub const fn new(kind: GroupKind, id: u64) -> Self {
        Self { kind, id }
    }

    pub const fn log_shard(shard_id: ShardId) -> Self {
        Self {
            kind: GroupKind::LogShard,
            id: shard_id as u64,
        }
    }

    pub const fn volume(volume_id: u64) -> Self {
        Self {
            kind: GroupKind::Volume,
            id: volume_id,
        }
    }

    pub const fn membership() -> Self {
        Self {
            kind: GroupKind::Membership,
            id: 0,
        }
    }

    pub const fn registry(partition_id: u64) -> Self {
        Self {
            kind: GroupKind::Registry,
            id: partition_id,
        }
    }

    pub const fn egress_pool(pool_id: u64) -> Self {
        Self {
            kind: GroupKind::EgressPool,
            id: pool_id,
        }
    }
}

/// Voting role of a replica listed in the group-to-replica-set directory.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum ReplicaRole {
    Voter = 1,
    Learner = 2,
}

impl ReplicaRole {
    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            1 => Ok(Self::Voter),
            2 => Ok(Self::Learner),
            other => Err(WireError::InvalidDiscriminant {
                field: "membership.replica_role",
                value: u64::from(other),
            }),
        }
    }
}

/// Endpoint descriptor for one replica of a consensus group.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct ReplicaEndpoint {
    pub node_id: NodeId,
    pub raft_addr: String,
    pub client_addr: String,
    pub region_id: String,
    pub az_id: String,
    pub role: ReplicaRole,
}

/// Replicated operational health / blackout lifecycle state of a region.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(u8)]
pub enum RegionState {
    /// Region is healthy and accepting normal traffic and placements.
    Healthy = 1,
    /// Region is degraded (partial impairment or elevated error rate) but not in blackout.
    Degraded = 2,
    /// Region is in blackout; edges and control plane fail over traffic away from it.
    Blackout = 3,
    /// Region is recovering from blackout and undergoing gated validation before returning
    /// to [`RegionState::Healthy`].
    Recovering = 4,
}

impl RegionState {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            1 => Ok(Self::Healthy),
            2 => Ok(Self::Degraded),
            3 => Ok(Self::Blackout),
            4 => Ok(Self::Recovering),
            other => Err(WireError::InvalidDiscriminant {
                field: "membership.region_state",
                value: u64::from(other),
            }),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::Blackout => "blackout",
            Self::Recovering => "recovering",
        }
    }

    /// Returns `true` if transitioning from `self` to `next` is permitted by the
    /// regional health lifecycle:
    /// - `Healthy -> Degraded | Blackout` (plus idempotent `Healthy -> Healthy` refresh)
    /// - `Degraded -> Healthy | Blackout` (plus idempotent `Degraded -> Degraded` refresh)
    /// - `Blackout -> Recovering` (plus idempotent `Blackout -> Blackout` refresh;
    ///   direct `Blackout -> Healthy` and `Blackout -> Degraded` jumps are rejected so
    ///   recovery is always gated through `Recovering`)
    /// - `Recovering -> Healthy | Degraded | Blackout` (plus idempotent `Recovering -> Recovering`)
    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (
                Self::Healthy,
                Self::Healthy | Self::Degraded | Self::Blackout
            ) | (
                Self::Degraded,
                Self::Degraded | Self::Healthy | Self::Blackout
            ) | (Self::Blackout, Self::Blackout | Self::Recovering)
                | (
                    Self::Recovering,
                    Self::Recovering | Self::Healthy | Self::Degraded | Self::Blackout
                )
        )
    }
}

impl fmt::Display for RegionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Validate a region identifier (`1..=MAX_REGION_ID_LEN` bytes, ASCII `[a-z0-9-_]`).
pub fn validate_region_id(region_id: &str) -> Result<(), &'static str> {
    if region_id.is_empty() {
        return Err("region_id must not be empty");
    }
    if region_id.len() > MAX_REGION_ID_LEN {
        return Err("region_id exceeds maximum length of 64 bytes");
    }
    if !region_id
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        return Err("region_id must contain only ASCII [a-z0-9-_]");
    }
    Ok(())
}

/// Validate a region status reason string (`<= MAX_REGION_REASON_LEN` bytes).
pub fn validate_region_reason(reason: &str) -> Result<(), &'static str> {
    if reason.len() > MAX_REGION_REASON_LEN {
        return Err("region status reason exceeds maximum length of 256 bytes");
    }
    Ok(())
}

/// Replicated operational status record for a single region.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegionStatusRecord {
    pub region_id: String,
    pub state: RegionState,
    /// Strictly monotonic per-region epoch, starting at `1` on first registration
    /// and incremented by `1` on every accepted update.
    pub epoch: u64,
    pub updated_at_unix_ms: u64,
    pub reason: String,
}

/// Real-time notification payload emitted when a region's status is registered or transitioned.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegionStatusEvent {
    pub region_id: String,
    pub previous_state: Option<RegionState>,
    pub state: RegionState,
    pub epoch: u64,
    pub updated_at_unix_ms: u64,
    pub reason: String,
}

/// Real-time notification emitted immediately when a membership transition commits.
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum MembershipEvent {
    /// A worker joined (or rejoined with a higher monotonic [`LeaseTerm`]).
    /// Pushed immediately to scheduler shards without waiting for telemetry.
    WorkerJoined(WorkerRecord),
    /// A worker entered or updated draining state ("draining until T").
    WorkerDraining {
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        drain_until_ms: u64,
    },
    /// A worker departed due to monotonic lease expiration, cloud-confirmed
    /// termination, or drain completion. Drives switch/edge `on_worker_departed`
    /// tunnel and route cache eviction.
    WorkerDeparted {
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        reason: DepartureReason,
    },
    /// Group-to-replica-set directory entry was created, updated, or removed.
    GroupReplicasUpdated {
        group_id: GroupId,
        replicas: Vec<ReplicaEndpoint>,
    },
    /// A region's health / blackout status was registered or transitioned.
    RegionStatusChanged(RegionStatusEvent),
    /// A worker entered ops-only cordoned state (new placements stop, running jobs
    /// continue undisturbed, and no drain or termination is triggered).
    WorkerCordoned {
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    },
    /// A cordoned worker was uncordoned back to [`WorkerStatus::Active`].
    WorkerUncordoned {
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    },
}

/// Configuration for a [`crate::MembershipNode`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MembershipConfig {
    /// Monotonic lease duration granted to workers on join and renewal (ms).
    pub lease_duration_ms: u64,
    /// Monotonic fence margin strictly smaller than `lease_duration_ms` (ms).
    pub fence_margin_ms: u64,
    /// Worker telemetry cadence advertised in [`JoinResponse`] (ms).
    pub telemetry_interval_ms: u32,
    /// Interval between leader monotonic lease-expiry sweeps.
    pub sweep_interval: Duration,
    /// Default locality applied when `join(JoinRequest)` omits explicit locality.
    pub default_locality: Locality,
}

impl Default for MembershipConfig {
    fn default() -> Self {
        Self {
            lease_duration_ms: DEFAULT_LEASE_DURATION_MS,
            fence_margin_ms: DEFAULT_FENCE_MARGIN_MS,
            telemetry_interval_ms: DEFAULT_TELEMETRY_INTERVAL_MS,
            sweep_interval: Duration::from_millis(DEFAULT_SWEEP_INTERVAL_MS),
            default_locality: Locality::default(),
        }
    }
}

impl MembershipConfig {
    /// Validate monotonic lease, fence margin, and sweep bounds.
    pub fn validate(&self) -> Result<(), MembershipError> {
        if self.lease_duration_ms == 0 {
            return Err(MembershipError::InvalidConfig(
                "lease_duration_ms must be > 0".into(),
            ));
        }
        if self.lease_duration_ms > MAX_LEASE_DURATION_MS
            || Instant::now()
                .checked_add(Duration::from_millis(self.lease_duration_ms))
                .is_none()
        {
            return Err(MembershipError::InvalidConfig(format!(
                "lease_duration_ms ({}) exceeds maximum ({MAX_LEASE_DURATION_MS})",
                self.lease_duration_ms
            )));
        }
        if self.fence_margin_ms >= self.lease_duration_ms {
            return Err(MembershipError::InvalidConfig(format!(
                "fence_margin_ms ({}) must be strictly less than lease_duration_ms ({})",
                self.fence_margin_ms, self.lease_duration_ms
            )));
        }
        if self.sweep_interval.is_zero() {
            return Err(MembershipError::InvalidConfig(
                "sweep_interval must be > 0".into(),
            ));
        }
        Ok(())
    }
}

/// Validate a worker's `tunnel_addr` field on join.
///
/// Empty is valid (the worker has no tunnel). Non-empty values must parse as a
/// [`SocketAddr`] with a non-unspecified IP (neither `0.0.0.0`, `::`, nor
/// IPv4-mapped `::ffff:0.0.0.0`) and a non-zero port.
pub fn validate_tunnel_addr(tunnel_addr: &str) -> Result<(), &'static str> {
    if tunnel_addr.is_empty() {
        return Ok(());
    }
    let addr: SocketAddr = tunnel_addr
        .parse()
        .map_err(|_| "tunnel_addr must be a valid ip:port socket address")?;
    let unspecified = match addr.ip() {
        IpAddr::V4(v4) => v4.is_unspecified(),
        IpAddr::V6(v6) => {
            v6.is_unspecified() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_unspecified())
        }
    };
    if unspecified {
        return Err("tunnel_addr IP must not be unspecified");
    }
    if addr.port() == 0 {
        return Err("tunnel_addr port must be non-zero");
    }
    Ok(())
}
