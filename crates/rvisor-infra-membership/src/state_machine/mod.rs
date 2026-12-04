//! Deterministic replicated membership [`StateMachine`] backed by
//! [`rvisor_infra_log::raft::RaftNode`].
//!
//! All replicated state transitions (`WorkerId` allocation, monotonic `LeaseTerm`
//! grants, lease renewals, draining-until-T, cloud-confirmed termination,
//! lease-expiry commits, region health updates, and group-to-replica-set
//! directory updates) are pure deterministic functions of committed Raft log entries.
//!
//! Local lease expiration deadlines are tracked exclusively on a monotonic
//! clock ([`Instant`]) — never wall-clock [`std::time::SystemTime`].

mod groups;
mod regions;
mod snapshot;
#[cfg(test)]
mod tests;
mod workers;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Instant;

use rvisor_infra_log::raft::StateMachine;
use rvisor_protocol::{HostProbe, LeaderTerm, LeaseTerm, WireError, WorkerId};

use crate::codec::{
    Cursor, MAX_INITIAL_VEC_CAP, put_group_id, put_host_probe, put_locality, put_opt_u64,
    put_replicas, put_str, put_u16, put_u32, put_u64,
};
use crate::error::MembershipError;
use crate::events::EventHub;
use crate::types::{
    DepartureReason, GroupId, JoinOutcome, Locality, MembershipEvent, RegionState,
    RegionStatusRecord, RenewLeaseOutcome, ReplicaEndpoint, WorkerRecord,
};

pub(crate) use groups::validate_replicas;
pub use snapshot::{SNAPSHOT_MAGIC, SNAPSHOT_VERSION};

const CMD_JOIN: u8 = 1;
const CMD_RENEW_LEASE: u8 = 2;
const CMD_MARK_DRAINING: u8 = 3;
const CMD_MARK_CLOUD_TERMINATED: u8 = 4;
const CMD_EXPIRE_LEASES: u8 = 5;
const CMD_SET_GROUP_REPLICAS: u8 = 6;
const CMD_MARK_DRAIN_COMPLETED: u8 = 7;
const CMD_UPDATE_REGION_STATUS: u8 = 8;
const CMD_MARK_CORDONED: u8 = 9;
const CMD_UNCORDON_WORKER: u8 = 10;

pub(super) const REPLY_OK: u8 = 0;
const REPLY_ERR_WORKER_NOT_FOUND: u8 = 1;
const REPLY_ERR_STALE_LEASE_TERM: u8 = 2;
const REPLY_ERR_WORKER_DEPARTED: u8 = 3;
const REPLY_ERR_INVALID: u8 = 4;
const REPLY_ERR_REGION_EPOCH_CONFLICT: u8 = 5;
const REPLY_ERR_INVALID_REGION_TRANSITION: u8 = 6;

/// Candidate worker lease identified by the leader's monotonic sweep as expired.
///
/// Guarded inside [`MembershipStateMachine::apply`] by `(lease_term, expected_renewal_seq)`
/// so a concurrent `RenewLease` or rejoin that commits first safely fences a stale sweep.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct LeaseExpiryCandidate {
    pub worker_id: WorkerId,
    pub lease_term: LeaseTerm,
    pub expected_renewal_seq: u64,
}

/// Replicated Raft command applied deterministically by [`MembershipStateMachine`].
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum MembershipCommand {
    Join {
        negotiated_protocol_version: u16,
        identity: String,
        listen_addr: String,
        tunnel_addr: String,
        probe: HostProbe,
        locality: Locality,
        lease_duration_ms: u64,
        fence_margin_ms: u64,
        tunnel_key: [u8; 32],
        telemetry_interval_ms: u32,
    },
    RenewLease {
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        draining: bool,
        drain_until_ms: u64,
    },
    MarkDraining {
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        drain_until_ms: u64,
    },
    MarkCloudTerminated {
        worker_id: WorkerId,
        expected_lease_term: Option<LeaseTerm>,
    },
    MarkDrainCompleted {
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    },
    ExpireLeases {
        candidates: Vec<LeaseExpiryCandidate>,
    },
    SetGroupReplicas {
        group_id: GroupId,
        replicas: Vec<ReplicaEndpoint>,
    },
    /// Register or transition a region's health / blackout status.
    ///
    /// First registration for an unknown `region_id` accepts any [`RegionState`]
    /// at `epoch = 1` (emitting `previous_state: None`). Subsequent transitions
    /// must satisfy [`RegionState::can_transition_to`] (so `Blackout -> Healthy`
    /// is always gated through `Recovering`). When `expected_epoch` is `Some(exp)`,
    /// the command is fenced against the region's current epoch (`0` when absent).
    UpdateRegionStatus {
        region_id: String,
        state: RegionState,
        expected_epoch: Option<u64>,
        updated_at_unix_ms: u64,
        reason: String,
    },
    /// Ops-cordon a worker (`Active -> Cordoned`, idempotent if already `Cordoned`).
    /// Rejects `Departed` and `Draining` workers and fences on exact `lease_term`.
    MarkCordoned {
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    },
    /// Uncordon an ops-cordoned worker (`Cordoned -> Active`, idempotent if already `Active`).
    /// Rejects `Departed` and `Draining` workers and fences on exact `lease_term`.
    UncordonWorker {
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    },
}

impl MembershipCommand {
    /// Encode this command into compact little-endian binary bytes for Raft replication.
    pub fn encode(&self) -> Result<Vec<u8>, MembershipError> {
        let mut out = Vec::with_capacity(256);
        match self {
            Self::Join {
                negotiated_protocol_version,
                identity,
                listen_addr,
                tunnel_addr,
                probe,
                locality,
                lease_duration_ms,
                fence_margin_ms,
                tunnel_key,
                telemetry_interval_ms,
            } => {
                out.push(CMD_JOIN);
                put_u16(&mut out, *negotiated_protocol_version);
                put_str(&mut out, identity, "cmd_join.identity")?;
                put_str(&mut out, listen_addr, "cmd_join.listen_addr")?;
                put_str(&mut out, tunnel_addr, "cmd_join.tunnel_addr")?;
                put_host_probe(&mut out, probe)?;
                put_locality(&mut out, locality)?;
                put_u64(&mut out, *lease_duration_ms);
                put_u64(&mut out, *fence_margin_ms);
                out.extend_from_slice(tunnel_key);
                put_u32(&mut out, *telemetry_interval_ms);
            }
            Self::RenewLease {
                worker_id,
                lease_term,
                draining,
                drain_until_ms,
            } => {
                out.push(CMD_RENEW_LEASE);
                put_u64(&mut out, *worker_id);
                put_u64(&mut out, lease_term.0);
                out.push(u8::from(*draining));
                put_u64(&mut out, *drain_until_ms);
            }
            Self::MarkDraining {
                worker_id,
                lease_term,
                drain_until_ms,
            } => {
                out.push(CMD_MARK_DRAINING);
                put_u64(&mut out, *worker_id);
                put_u64(&mut out, lease_term.0);
                put_u64(&mut out, *drain_until_ms);
            }
            Self::MarkCloudTerminated {
                worker_id,
                expected_lease_term,
            } => {
                out.push(CMD_MARK_CLOUD_TERMINATED);
                put_u64(&mut out, *worker_id);
                put_opt_u64(&mut out, expected_lease_term.map(|lt| lt.0));
            }
            Self::MarkDrainCompleted {
                worker_id,
                lease_term,
            } => {
                out.push(CMD_MARK_DRAIN_COMPLETED);
                put_u64(&mut out, *worker_id);
                put_u64(&mut out, lease_term.0);
            }
            Self::ExpireLeases { candidates } => {
                out.push(CMD_EXPIRE_LEASES);
                let count = u32::try_from(candidates.len())
                    .map_err(|_| WireError::InvalidField("cmd_expire_leases.count"))?;
                put_u32(&mut out, count);
                for c in candidates {
                    put_u64(&mut out, c.worker_id);
                    put_u64(&mut out, c.lease_term.0);
                    put_u64(&mut out, c.expected_renewal_seq);
                }
            }
            Self::SetGroupReplicas { group_id, replicas } => {
                out.push(CMD_SET_GROUP_REPLICAS);
                put_group_id(&mut out, *group_id);
                put_replicas(&mut out, replicas)?;
            }
            Self::UpdateRegionStatus {
                region_id,
                state,
                expected_epoch,
                updated_at_unix_ms,
                reason,
            } => {
                out.push(CMD_UPDATE_REGION_STATUS);
                put_str(&mut out, region_id, "cmd_update_region_status.region_id")?;
                out.push(state.as_u8());
                put_opt_u64(&mut out, *expected_epoch);
                put_u64(&mut out, *updated_at_unix_ms);
                put_str(&mut out, reason, "cmd_update_region_status.reason")?;
            }
            Self::MarkCordoned {
                worker_id,
                lease_term,
            } => {
                out.push(CMD_MARK_CORDONED);
                put_u64(&mut out, *worker_id);
                put_u64(&mut out, lease_term.0);
            }
            Self::UncordonWorker {
                worker_id,
                lease_term,
            } => {
                out.push(CMD_UNCORDON_WORKER);
                put_u64(&mut out, *worker_id);
                put_u64(&mut out, lease_term.0);
            }
        }
        Ok(out)
    }

    /// Decode a binary [`MembershipCommand`] payload.
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let mut cur = Cursor::new(bytes);
        let tag = cur.get_u8()?;
        let cmd = match tag {
            CMD_JOIN => Self::Join {
                negotiated_protocol_version: cur.get_u16()?,
                identity: cur.get_str("cmd_join.identity")?,
                listen_addr: cur.get_str("cmd_join.listen_addr")?,
                tunnel_addr: cur.get_str("cmd_join.tunnel_addr")?,
                probe: cur.get_host_probe()?,
                locality: cur.get_locality()?,
                lease_duration_ms: cur.get_u64()?,
                fence_margin_ms: cur.get_u64()?,
                tunnel_key: cur.get_array::<32>()?,
                telemetry_interval_ms: cur.get_u32()?,
            },
            CMD_RENEW_LEASE => Self::RenewLease {
                worker_id: cur.get_u64()?,
                lease_term: LeaseTerm(cur.get_u64()?),
                draining: cur.get_bool("cmd_renew_lease.draining")?,
                drain_until_ms: cur.get_u64()?,
            },
            CMD_MARK_DRAINING => Self::MarkDraining {
                worker_id: cur.get_u64()?,
                lease_term: LeaseTerm(cur.get_u64()?),
                drain_until_ms: cur.get_u64()?,
            },
            CMD_MARK_CLOUD_TERMINATED => Self::MarkCloudTerminated {
                worker_id: cur.get_u64()?,
                expected_lease_term: cur
                    .get_opt_u64("cmd_mark_cloud_terminated.expected_lease_term")?
                    .map(LeaseTerm),
            },
            CMD_MARK_DRAIN_COMPLETED => Self::MarkDrainCompleted {
                worker_id: cur.get_u64()?,
                lease_term: LeaseTerm(cur.get_u64()?),
            },
            CMD_EXPIRE_LEASES => {
                let count = cur.get_u32()? as usize;
                let min_bytes = count.saturating_mul(24);
                if min_bytes > cur.remaining() {
                    return Err(WireError::BufferTooShort {
                        expected: min_bytes,
                        actual: cur.remaining(),
                    });
                }
                let mut candidates = Vec::with_capacity(count.min(MAX_INITIAL_VEC_CAP));
                for _ in 0..count {
                    candidates.push(LeaseExpiryCandidate {
                        worker_id: cur.get_u64()?,
                        lease_term: LeaseTerm(cur.get_u64()?),
                        expected_renewal_seq: cur.get_u64()?,
                    });
                }
                Self::ExpireLeases { candidates }
            }
            CMD_SET_GROUP_REPLICAS => Self::SetGroupReplicas {
                group_id: cur.get_group_id()?,
                replicas: cur.get_replicas()?,
            },
            CMD_UPDATE_REGION_STATUS => Self::UpdateRegionStatus {
                region_id: cur.get_str("cmd_update_region_status.region_id")?,
                state: RegionState::from_u8(cur.get_u8()?)?,
                expected_epoch: cur.get_opt_u64("cmd_update_region_status.expected_epoch")?,
                updated_at_unix_ms: cur.get_u64()?,
                reason: cur.get_str("cmd_update_region_status.reason")?,
            },
            CMD_MARK_CORDONED => Self::MarkCordoned {
                worker_id: cur.get_u64()?,
                lease_term: LeaseTerm(cur.get_u64()?),
            },
            CMD_UNCORDON_WORKER => Self::UncordonWorker {
                worker_id: cur.get_u64()?,
                lease_term: LeaseTerm(cur.get_u64()?),
            },
            other => {
                return Err(WireError::InvalidDiscriminant {
                    field: "membership_command.tag",
                    value: u64::from(other),
                });
            }
        };
        cur.ensure_empty()?;
        Ok(cmd)
    }
}

#[derive(Copy, Clone, Debug)]
pub(super) struct LocalLeaseDeadline {
    pub(super) expires_at: Instant,
    pub(super) drain_deadline_at: Option<Instant>,
}

/// Deterministic replicated state machine for worker membership, monotonic leases,
/// region health, and the group-to-replica-set directory.
pub struct MembershipStateMachine {
    pub(super) next_worker_id: u64,
    pub(super) next_lease_term: u64,
    pub(super) last_applied_index: u64,
    /// Latest [`EventHub`] sequence number published by this state machine.
    pub(super) last_event_seq: u64,
    pub(super) identity_to_worker: BTreeMap<String, WorkerId>,
    pub(super) workers: BTreeMap<WorkerId, WorkerRecord>,
    pub(super) groups: BTreeMap<GroupId, Vec<ReplicaEndpoint>>,
    pub(super) regions: BTreeMap<String, RegionStatusRecord>,
    /// Strictly monotonic local lease deadlines (never serialized, never wall-clock).
    pub(super) local_deadlines: HashMap<WorkerId, LocalLeaseDeadline>,
    pub(super) events: Arc<EventHub>,
}

impl Default for MembershipStateMachine {
    fn default() -> Self {
        Self::new(Arc::new(EventHub::new()))
    }
}

impl MembershipStateMachine {
    /// Create a fresh empty [`MembershipStateMachine`] publishing live events to `events`.
    pub fn new(events: Arc<EventHub>) -> Self {
        let initial_seq = events.current_seq();
        Self {
            next_worker_id: 1,
            next_lease_term: 1,
            last_applied_index: 0,
            last_event_seq: initial_seq,
            identity_to_worker: BTreeMap::new(),
            workers: BTreeMap::new(),
            groups: BTreeMap::new(),
            regions: BTreeMap::new(),
            local_deadlines: HashMap::new(),
            events,
        }
    }

    pub fn next_worker_id(&self) -> u64 {
        self.next_worker_id
    }

    pub fn next_lease_term(&self) -> LeaseTerm {
        LeaseTerm(self.next_lease_term)
    }

    pub fn last_applied_index(&self) -> u64 {
        self.last_applied_index
    }

    /// Latest monotonic [`EventHub`] sequence number reflected in this state machine.
    pub fn last_event_seq(&self) -> u64 {
        self.last_event_seq
    }

    pub(super) fn publish_event(&mut self, event: MembershipEvent) {
        self.last_event_seq = self.events.publish(event);
    }

    fn apply_command(&mut self, cmd: MembershipCommand, now: Instant) -> Vec<u8> {
        match cmd {
            MembershipCommand::Join {
                negotiated_protocol_version,
                identity,
                listen_addr,
                tunnel_addr,
                probe,
                locality,
                lease_duration_ms,
                fence_margin_ms,
                tunnel_key,
                telemetry_interval_ms,
            } => self.apply_join(
                negotiated_protocol_version,
                identity,
                listen_addr,
                tunnel_addr,
                probe,
                locality,
                lease_duration_ms,
                fence_margin_ms,
                tunnel_key,
                telemetry_interval_ms,
                now,
            ),
            MembershipCommand::RenewLease {
                worker_id,
                lease_term,
                draining,
                drain_until_ms,
            } => self.apply_renew_lease(worker_id, lease_term, draining, drain_until_ms, now),
            MembershipCommand::MarkDraining {
                worker_id,
                lease_term,
                drain_until_ms,
            } => self.apply_mark_draining(worker_id, lease_term, drain_until_ms, now),
            MembershipCommand::MarkCloudTerminated {
                worker_id,
                expected_lease_term,
            } => self.apply_mark_cloud_terminated(worker_id, expected_lease_term),
            MembershipCommand::MarkDrainCompleted {
                worker_id,
                lease_term,
            } => self.apply_mark_drain_completed(worker_id, lease_term),
            MembershipCommand::ExpireLeases { candidates } => self.apply_expire_leases(candidates),
            MembershipCommand::SetGroupReplicas { group_id, replicas } => {
                self.apply_set_group_replicas(group_id, replicas)
            }
            MembershipCommand::UpdateRegionStatus {
                region_id,
                state,
                expected_epoch,
                updated_at_unix_ms,
                reason,
            } => self.apply_update_region_status(
                region_id,
                state,
                expected_epoch,
                updated_at_unix_ms,
                reason,
            ),
            MembershipCommand::MarkCordoned {
                worker_id,
                lease_term,
            } => self.apply_mark_cordoned(worker_id, lease_term),
            MembershipCommand::UncordonWorker {
                worker_id,
                lease_term,
            } => self.apply_uncordon_worker(worker_id, lease_term),
        }
    }
}

impl StateMachine for MembershipStateMachine {
    fn apply(&mut self, index: u64, _term: LeaderTerm, payload: &[u8]) -> Vec<u8> {
        if index <= self.last_applied_index {
            return Vec::new();
        }
        self.last_applied_index = index;
        let cmd = match MembershipCommand::decode(payload) {
            Ok(c) => c,
            Err(e) => return encode_invalid_reply(&e.to_string()),
        };
        self.apply_command(cmd, Instant::now())
    }

    fn encode_snapshot(&self) -> Result<Vec<u8>, String> {
        snapshot::encode_snapshot_impl(self)
    }

    fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<(), String> {
        snapshot::restore_snapshot_impl(self, bytes)
    }
}

// --- Reply encoding / decoding helpers ---

pub(super) fn encode_not_found_reply(worker_id: WorkerId) -> Vec<u8> {
    let mut out = Vec::with_capacity(9);
    out.push(REPLY_ERR_WORKER_NOT_FOUND);
    put_u64(&mut out, worker_id);
    out
}

pub(super) fn encode_stale_lease_reply(
    worker_id: WorkerId,
    expected: LeaseTerm,
    actual: LeaseTerm,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(25);
    out.push(REPLY_ERR_STALE_LEASE_TERM);
    put_u64(&mut out, worker_id);
    put_u64(&mut out, expected.0);
    put_u64(&mut out, actual.0);
    out
}

pub(super) fn encode_departed_reply(
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    reason: DepartureReason,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(18);
    out.push(REPLY_ERR_WORKER_DEPARTED);
    put_u64(&mut out, worker_id);
    put_u64(&mut out, lease_term.0);
    out.push(reason as u8);
    out
}

pub(super) fn encode_invalid_reply(msg: &str) -> Vec<u8> {
    let max_len = usize::from(u16::MAX);
    let clamped = if msg.len() > max_len {
        &msg[..msg.floor_char_boundary(max_len)]
    } else {
        msg
    };
    let mut out = Vec::with_capacity(3 + clamped.len());
    out.push(REPLY_ERR_INVALID);
    let _ = put_str(&mut out, clamped, "reply.invalid");
    out
}

pub(super) fn encode_region_epoch_conflict_reply(
    region_id: &str,
    current_epoch: u64,
    expected_epoch: u64,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(19 + region_id.len());
    out.push(REPLY_ERR_REGION_EPOCH_CONFLICT);
    let _ = put_str(&mut out, region_id, "reply.region_epoch_conflict.region_id");
    put_u64(&mut out, current_epoch);
    put_u64(&mut out, expected_epoch);
    out
}

pub(super) fn encode_invalid_region_transition_reply(
    region_id: &str,
    from: RegionState,
    to: RegionState,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + region_id.len());
    out.push(REPLY_ERR_INVALID_REGION_TRANSITION);
    let _ = put_str(
        &mut out,
        region_id,
        "reply.invalid_region_transition.region_id",
    );
    out.push(from.as_u8());
    out.push(to.as_u8());
    out
}

pub(super) fn check_ok_reply(resp: &[u8]) -> Result<&[u8], MembershipError> {
    let mut cur = Cursor::new(resp);
    let status = cur.get_u8()?;
    match status {
        REPLY_OK => Ok(&resp[1..]),
        REPLY_ERR_WORKER_NOT_FOUND => {
            let wid = cur.get_u64()?;
            Err(MembershipError::WorkerNotFound(wid))
        }
        REPLY_ERR_STALE_LEASE_TERM => {
            let worker_id = cur.get_u64()?;
            let expected = LeaseTerm(cur.get_u64()?);
            let actual = LeaseTerm(cur.get_u64()?);
            Err(MembershipError::StaleLeaseTerm {
                worker_id,
                expected,
                actual,
            })
        }
        REPLY_ERR_WORKER_DEPARTED => {
            let worker_id = cur.get_u64()?;
            let lease_term = LeaseTerm(cur.get_u64()?);
            let reason = DepartureReason::from_u8(cur.get_u8()?)?;
            Err(MembershipError::WorkerDeparted {
                worker_id,
                lease_term,
                reason,
            })
        }
        REPLY_ERR_INVALID => {
            let msg = cur.get_str("reply.invalid")?;
            Err(MembershipError::InvalidRequest(msg))
        }
        REPLY_ERR_REGION_EPOCH_CONFLICT => {
            let region_id = cur.get_str("reply.region_epoch_conflict.region_id")?;
            let current_epoch = cur.get_u64()?;
            let expected_epoch = cur.get_u64()?;
            Err(MembershipError::RegionEpochConflict {
                region_id,
                current_epoch,
                expected_epoch,
            })
        }
        REPLY_ERR_INVALID_REGION_TRANSITION => {
            let region_id = cur.get_str("reply.invalid_region_transition.region_id")?;
            let from = RegionState::from_u8(cur.get_u8()?)?;
            let to = RegionState::from_u8(cur.get_u8()?)?;
            Err(MembershipError::InvalidRegionTransition {
                region_id,
                from,
                to,
            })
        }
        other => Err(MembershipError::Wire(WireError::InvalidDiscriminant {
            field: "membership_reply.status",
            value: u64::from(other),
        })),
    }
}

pub(crate) fn decode_join_reply(
    raft_index: u64,
    leader_term: LeaderTerm,
    resp: &[u8],
) -> Result<JoinOutcome, MembershipError> {
    let body = check_ok_reply(resp)?;
    let mut cur = Cursor::new(body);
    let negotiated_protocol_version = cur.get_u16()?;
    let record = cur.get_worker_record()?;
    cur.ensure_empty()?;
    let response = record.to_join_response(negotiated_protocol_version);
    Ok(JoinOutcome {
        response,
        record,
        raft_index,
        leader_term,
    })
}

pub(crate) fn decode_renew_reply(
    raft_index: u64,
    leader_term: LeaderTerm,
    resp: &[u8],
) -> Result<RenewLeaseOutcome, MembershipError> {
    let body = check_ok_reply(resp)?;
    let mut cur = Cursor::new(body);
    let worker_id = cur.get_u64()?;
    let lease_term = LeaseTerm(cur.get_u64()?);
    let lease_renewal_seq = cur.get_u64()?;
    let lease_duration_ms = cur.get_u64()?;
    let fence_margin_ms = cur.get_u64()?;
    let status = cur.get_worker_status()?;
    cur.ensure_empty()?;
    Ok(RenewLeaseOutcome {
        worker_id,
        lease_term,
        lease_renewal_seq,
        lease_duration_ms,
        fence_margin_ms,
        status,
        raft_index,
        leader_term,
    })
}

pub(crate) fn decode_worker_record_reply(resp: &[u8]) -> Result<WorkerRecord, MembershipError> {
    let body = check_ok_reply(resp)?;
    let mut cur = Cursor::new(body);
    let rec = cur.get_worker_record()?;
    cur.ensure_empty()?;
    Ok(rec)
}

pub(crate) fn decode_expire_reply(resp: &[u8]) -> Result<u32, MembershipError> {
    let body = check_ok_reply(resp)?;
    let mut cur = Cursor::new(body);
    let count = cur.get_u32()?;
    cur.ensure_empty()?;
    Ok(count)
}

pub(crate) fn decode_empty_ok_reply(resp: &[u8]) -> Result<(), MembershipError> {
    let body = check_ok_reply(resp)?;
    if !body.is_empty() {
        return Err(MembershipError::Wire(WireError::TrailingBytes(body.len())));
    }
    Ok(())
}

pub(crate) fn decode_region_status_reply(
    resp: &[u8],
) -> Result<RegionStatusRecord, MembershipError> {
    let body = check_ok_reply(resp)?;
    let mut cur = Cursor::new(body);
    let rec = cur.get_region_status_record()?;
    cur.ensure_empty()?;
    Ok(rec)
}
