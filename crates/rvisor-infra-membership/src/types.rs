//! Core domain types for replicated worker membership, monotonic leases,
//! immediate membership push events, and the group-to-replica-set directory.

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
    /// Worker is cordoned ("draining until T") and refuses new placements while
    /// evacuating existing jobs within `drain_until_ms` monotonic milliseconds.
    Draining { drain_until_ms: u64 },
    /// Worker has departed; switches and schedulers must evict it immediately.
    Departed { reason: DepartureReason },
}

impl WorkerStatus {
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Active)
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
