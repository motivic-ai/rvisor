//! Deterministic replicated membership [`StateMachine`] backed by C1's
//! [`rvisor_infra_log::raft::RaftNode`].
//!
//! All replicated state transitions (`WorkerId` allocation, monotonic `LeaseTerm`
//! grants, lease renewals, draining-until-T, cloud-confirmed termination,
//! lease-expiry commits, and group-to-replica-set directory updates) are pure
//! deterministic functions of committed Raft log entries.
//!
//! Local lease expiration deadlines are tracked exclusively on a monotonic
//! clock ([`Instant`]) — never wall-clock [`std::time::SystemTime`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::StateMachine;
use rvisor_protocol::{HostProbe, LeaderTerm, LeaseTerm, WireError, WorkerId};

use crate::codec::{
    Cursor, MAX_INITIAL_VEC_CAP, crc32, put_group_id, put_host_probe, put_locality, put_opt_u64,
    put_region_status_record, put_replicas, put_str, put_trailing_gpu_classes,
    put_trailing_opt_lease_term, put_u16, put_u32, put_u64, put_worker_gpu_classes_table,
    put_worker_record,
};
use crate::error::MembershipError;
use crate::events::EventHub;
use crate::types::{
    DepartureReason, GroupId, JoinOutcome, Locality, MAX_GROUP_REPLICAS, MAX_LEASE_DURATION_MS,
    MembershipEvent, RegionState, RegionStatusEvent, RegionStatusRecord, RenewLeaseOutcome,
    ReplicaEndpoint, WorkerRecord, WorkerStatus, validate_region_id, validate_region_reason,
    validate_tunnel_addr,
};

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

const REPLY_OK: u8 = 0;
const REPLY_ERR_WORKER_NOT_FOUND: u8 = 1;
const REPLY_ERR_STALE_LEASE_TERM: u8 = 2;
const REPLY_ERR_WORKER_DEPARTED: u8 = 3;
const REPLY_ERR_INVALID: u8 = 4;
const REPLY_ERR_REGION_EPOCH_CONFLICT: u8 = 5;
const REPLY_ERR_INVALID_REGION_TRANSITION: u8 = 6;

/// Binary magic prefix for serialized membership snapshots (`"RVMS"`).
pub const SNAPSHOT_MAGIC: [u8; 4] = *b"RVMS";
/// Current membership snapshot schema version.
///
/// Version 2 carries `WorkerRecord::tunnel_addr`; version 1 is refused.
pub const SNAPSHOT_VERSION: u16 = 2;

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
                put_host_probe(&mut out, probe);
                put_locality(&mut out, locality)?;
                put_u64(&mut out, *lease_duration_ms);
                put_u64(&mut out, *fence_margin_ms);
                out.extend_from_slice(tunnel_key);
                put_u32(&mut out, *telemetry_interval_ms);
                put_trailing_gpu_classes(&mut out, &probe.gpu_classes)?;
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
                put_trailing_opt_lease_term(&mut out, *expected_lease_term);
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
            CMD_JOIN => {
                let negotiated_protocol_version = cur.get_u16()?;
                let identity = cur.get_str("cmd_join.identity")?;
                let listen_addr = cur.get_str("cmd_join.listen_addr")?;
                let tunnel_addr = cur.get_str("cmd_join.tunnel_addr")?;
                let mut probe = cur.get_host_probe()?;
                let locality = cur.get_locality()?;
                let lease_duration_ms = cur.get_u64()?;
                let fence_margin_ms = cur.get_u64()?;
                let tunnel_key = cur.get_array::<32>()?;
                let telemetry_interval_ms = cur.get_u32()?;
                probe.gpu_classes = cur.get_trailing_gpu_classes()?;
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
                }
            }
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
                    .get_trailing_opt_lease_term("cmd_mark_cloud_terminated.expected_lease_term")?,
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
struct LocalLeaseDeadline {
    expires_at: Instant,
    drain_deadline_at: Option<Instant>,
}

/// Deterministic replicated state machine for worker membership, monotonic leases,
/// and the group-to-replica-set directory.
pub struct MembershipStateMachine {
    next_worker_id: u64,
    next_lease_term: u64,
    last_applied_index: u64,
    /// Latest [`EventHub`] sequence number published by this state machine.
    last_event_seq: u64,
    identity_to_worker: BTreeMap<String, WorkerId>,
    workers: BTreeMap<WorkerId, WorkerRecord>,
    groups: BTreeMap<GroupId, Vec<ReplicaEndpoint>>,
    regions: BTreeMap<String, RegionStatusRecord>,
    /// Strictly monotonic local lease deadlines (never serialized, never wall-clock).
    local_deadlines: HashMap<WorkerId, LocalLeaseDeadline>,
    events: Arc<EventHub>,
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

    fn publish_event(&mut self, event: MembershipEvent) {
        self.last_event_seq = self.events.publish(event);
    }

    pub fn worker_count(&self) -> usize {
        self.workers.len()
    }

    pub fn active_worker_count(&self) -> usize {
        self.workers
            .values()
            .filter(|w| w.status.is_active())
            .count()
    }

    pub fn get_worker(&self, worker_id: WorkerId) -> Option<&WorkerRecord> {
        self.workers.get(&worker_id)
    }

    pub fn get_worker_by_identity(&self, identity: &str) -> Option<&WorkerRecord> {
        let wid = self.identity_to_worker.get(identity)?;
        self.workers.get(wid)
    }

    /// Return workers in deterministic `WorkerId` order.
    pub fn list_workers(&self, include_departed: bool) -> Vec<WorkerRecord> {
        self.workers
            .values()
            .filter(|w| include_departed || !w.status.is_departed())
            .cloned()
            .collect()
    }

    /// Look up the registered replica endpoints for consensus group `group_id`.
    pub fn get_group_replicas(&self, group_id: GroupId) -> Option<&[ReplicaEndpoint]> {
        self.groups.get(&group_id).map(Vec::as_slice)
    }

    /// Return all registered group-to-replica-set entries in deterministic order.
    pub fn list_groups(&self) -> Vec<(GroupId, Vec<ReplicaEndpoint>)> {
        self.groups
            .iter()
            .map(|(&gid, reps)| (gid, reps.clone()))
            .collect()
    }

    /// Look up the replicated health / blackout status record for `region_id`.
    pub fn get_region_status(&self, region_id: &str) -> Option<&RegionStatusRecord> {
        self.regions.get(region_id)
    }

    /// Return all replicated region status records in deterministic `region_id` order.
    pub fn list_region_statuses(&self) -> Vec<RegionStatusRecord> {
        self.regions.values().cloned().collect()
    }

    /// Return `true` when no non-departed worker and no consensus group replica
    /// resides in `region_id` (used to verify region evacuation completeness).
    pub fn is_region_empty(&self, region_id: &str) -> bool {
        let has_worker = self
            .workers
            .values()
            .any(|w| !w.status.is_departed() && w.locality.region_id == region_id);
        if has_worker {
            return false;
        }
        let has_replica = self
            .groups
            .values()
            .any(|reps| reps.iter().any(|r| r.region_id == region_id));
        !has_replica
    }

    /// Collect all non-departed workers whose local monotonic lease deadline has elapsed
    /// at monotonic timestamp `now`.
    pub fn expired_leases(&self, now: Instant) -> Vec<LeaseExpiryCandidate> {
        let mut expired = Vec::new();
        for (&worker_id, dl) in &self.local_deadlines {
            if now >= dl.expires_at
                && let Some(rec) = self.workers.get(&worker_id)
                && !rec.status.is_departed()
            {
                expired.push(LeaseExpiryCandidate {
                    worker_id,
                    lease_term: rec.lease_term,
                    expected_renewal_seq: rec.lease_renewal_seq,
                });
            }
        }
        expired.sort_unstable_by_key(|c| c.worker_id);
        expired
    }

    /// Return the remaining monotonic duration on `worker_id`'s local lease tracker, if live.
    pub fn local_lease_remaining(&self, worker_id: WorkerId, now: Instant) -> Option<Duration> {
        let dl = self.local_deadlines.get(&worker_id)?;
        Some(dl.expires_at.saturating_duration_since(now))
    }

    /// Return the remaining monotonic drain duration on `worker_id`'s local tracker, if draining.
    pub fn local_drain_remaining(&self, worker_id: WorkerId, now: Instant) -> Option<Duration> {
        let dl = self.local_deadlines.get(&worker_id)?;
        let drain_at = dl.drain_deadline_at?;
        Some(drain_at.saturating_duration_since(now))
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
            } => {
                if lease_duration_ms == 0
                    || lease_duration_ms > MAX_LEASE_DURATION_MS
                    || fence_margin_ms >= lease_duration_ms
                {
                    return encode_invalid_reply("invalid lease_duration_ms or fence_margin_ms");
                }
                if let Err(msg) = validate_tunnel_addr(&tunnel_addr) {
                    return encode_invalid_reply(msg);
                }
                let worker_id = if !identity.is_empty() {
                    if let Some(&existing_wid) = self.identity_to_worker.get(&identity) {
                        existing_wid
                    } else {
                        let wid = self.next_worker_id;
                        self.next_worker_id += 1;
                        self.identity_to_worker.insert(identity.clone(), wid);
                        wid
                    }
                } else {
                    let wid = self.next_worker_id;
                    self.next_worker_id += 1;
                    wid
                };

                let lease_term = LeaseTerm(self.next_lease_term);
                self.next_lease_term += 1;

                let record = WorkerRecord {
                    worker_id,
                    identity,
                    listen_addr,
                    tunnel_addr,
                    probe,
                    locality,
                    lease_term,
                    lease_renewal_seq: 0,
                    lease_duration_ms,
                    fence_margin_ms,
                    tunnel_key,
                    telemetry_interval_ms,
                    status: WorkerStatus::Active,
                };
                self.workers.insert(worker_id, record.clone());
                if let Some(expires_at) = now.checked_add(Duration::from_millis(lease_duration_ms))
                {
                    self.local_deadlines.insert(
                        worker_id,
                        LocalLeaseDeadline {
                            expires_at,
                            drain_deadline_at: None,
                        },
                    );
                }

                // Immediately push WorkerJoined to all subscribers (scheduler shards)
                // without waiting for any telemetry interval.
                self.publish_event(MembershipEvent::WorkerJoined(record.clone()));

                let mut out = Vec::with_capacity(256);
                out.push(REPLY_OK);
                put_u16(&mut out, negotiated_protocol_version);
                if let Err(e) = put_worker_record(&mut out, &record)
                    .and_then(|()| put_trailing_gpu_classes(&mut out, &record.probe.gpu_classes))
                {
                    return encode_invalid_reply(&e.to_string());
                }
                out
            }

            MembershipCommand::RenewLease {
                worker_id,
                lease_term,
                draining,
                drain_until_ms,
            } => {
                let Some(rec) = self.workers.get_mut(&worker_id) else {
                    return encode_not_found_reply(worker_id);
                };
                if rec.lease_term != lease_term {
                    return encode_stale_lease_reply(worker_id, rec.lease_term, lease_term);
                }
                if let WorkerStatus::Departed { reason } = rec.status {
                    return encode_departed_reply(worker_id, rec.lease_term, reason);
                }

                rec.lease_renewal_seq = rec.lease_renewal_seq.saturating_add(1);
                let mut emit_draining = None;
                let mut drain_deadline_at = self
                    .local_deadlines
                    .get(&worker_id)
                    .and_then(|d| d.drain_deadline_at);

                if draining {
                    let prev_status = rec.status;
                    rec.status = WorkerStatus::Draining { drain_until_ms };
                    drain_deadline_at = now.checked_add(Duration::from_millis(
                        drain_until_ms.min(MAX_LEASE_DURATION_MS),
                    ));
                    if prev_status != rec.status {
                        emit_draining = Some(drain_until_ms);
                    }
                }

                let lease_duration_ms = rec.lease_duration_ms;
                let fence_margin_ms = rec.fence_margin_ms;
                let renewal_seq = rec.lease_renewal_seq;
                let status = rec.status;

                if let Some(expires_at) = now.checked_add(Duration::from_millis(lease_duration_ms))
                {
                    self.local_deadlines.insert(
                        worker_id,
                        LocalLeaseDeadline {
                            expires_at,
                            drain_deadline_at,
                        },
                    );
                }

                if let Some(until_ms) = emit_draining {
                    self.publish_event(MembershipEvent::WorkerDraining {
                        worker_id,
                        lease_term,
                        drain_until_ms: until_ms,
                    });
                }

                let mut out = Vec::with_capacity(48);
                out.push(REPLY_OK);
                put_u64(&mut out, worker_id);
                put_u64(&mut out, lease_term.0);
                put_u64(&mut out, renewal_seq);
                put_u64(&mut out, lease_duration_ms);
                put_u64(&mut out, fence_margin_ms);
                crate::codec::put_worker_status(&mut out, status);
                out
            }

            MembershipCommand::MarkDraining {
                worker_id,
                lease_term,
                drain_until_ms,
            } => {
                let Some(rec) = self.workers.get_mut(&worker_id) else {
                    return encode_not_found_reply(worker_id);
                };
                if rec.lease_term != lease_term {
                    return encode_stale_lease_reply(worker_id, rec.lease_term, lease_term);
                }
                if let WorkerStatus::Departed { reason } = rec.status {
                    return encode_departed_reply(worker_id, rec.lease_term, reason);
                }

                let prev_status = rec.status;
                rec.status = WorkerStatus::Draining { drain_until_ms };
                let cloned = rec.clone();

                if let Some(dl) = self.local_deadlines.get_mut(&worker_id) {
                    dl.drain_deadline_at = now.checked_add(Duration::from_millis(
                        drain_until_ms.min(MAX_LEASE_DURATION_MS),
                    ));
                }

                if prev_status != cloned.status {
                    self.publish_event(MembershipEvent::WorkerDraining {
                        worker_id,
                        lease_term,
                        drain_until_ms,
                    });
                }

                let mut out = Vec::with_capacity(256);
                out.push(REPLY_OK);
                if let Err(e) = put_worker_record(&mut out, &cloned)
                    .and_then(|()| put_trailing_gpu_classes(&mut out, &cloned.probe.gpu_classes))
                {
                    return encode_invalid_reply(&e.to_string());
                }
                out
            }

            MembershipCommand::MarkCloudTerminated {
                worker_id,
                expected_lease_term,
            } => {
                let Some(rec) = self.workers.get_mut(&worker_id) else {
                    return encode_not_found_reply(worker_id);
                };
                if let Some(exp) = expected_lease_term
                    && rec.lease_term != exp
                {
                    return encode_stale_lease_reply(worker_id, rec.lease_term, exp);
                }
                let already_departed = rec.status.is_departed();
                if !already_departed {
                    rec.status = WorkerStatus::Departed {
                        reason: DepartureReason::CloudTerminated,
                    };
                }
                let cloned = rec.clone();
                self.local_deadlines.remove(&worker_id);

                if !already_departed {
                    self.publish_event(MembershipEvent::WorkerDeparted {
                        worker_id,
                        lease_term: cloned.lease_term,
                        reason: DepartureReason::CloudTerminated,
                    });
                }

                let mut out = Vec::with_capacity(256);
                out.push(REPLY_OK);
                if let Err(e) = put_worker_record(&mut out, &cloned)
                    .and_then(|()| put_trailing_gpu_classes(&mut out, &cloned.probe.gpu_classes))
                {
                    return encode_invalid_reply(&e.to_string());
                }
                out
            }

            MembershipCommand::MarkDrainCompleted {
                worker_id,
                lease_term,
            } => {
                let Some(rec) = self.workers.get_mut(&worker_id) else {
                    return encode_not_found_reply(worker_id);
                };
                if rec.lease_term != lease_term {
                    return encode_stale_lease_reply(worker_id, rec.lease_term, lease_term);
                }
                let already_departed = rec.status.is_departed();
                if !already_departed {
                    rec.status = WorkerStatus::Departed {
                        reason: DepartureReason::DrainCompleted,
                    };
                }
                let cloned = rec.clone();
                self.local_deadlines.remove(&worker_id);

                if !already_departed {
                    self.publish_event(MembershipEvent::WorkerDeparted {
                        worker_id,
                        lease_term: cloned.lease_term,
                        reason: DepartureReason::DrainCompleted,
                    });
                }

                let mut out = Vec::with_capacity(256);
                out.push(REPLY_OK);
                if let Err(e) = put_worker_record(&mut out, &cloned)
                    .and_then(|()| put_trailing_gpu_classes(&mut out, &cloned.probe.gpu_classes))
                {
                    return encode_invalid_reply(&e.to_string());
                }
                out
            }

            MembershipCommand::ExpireLeases { candidates } => {
                let mut departed_count = 0u32;
                let mut departures = Vec::new();
                for c in candidates {
                    if let Some(rec) = self.workers.get_mut(&c.worker_id)
                        && !rec.status.is_departed()
                        && rec.lease_term == c.lease_term
                        && rec.lease_renewal_seq == c.expected_renewal_seq
                    {
                        rec.status = WorkerStatus::Departed {
                            reason: DepartureReason::LeaseExpired,
                        };
                        let wid = rec.worker_id;
                        let lt = rec.lease_term;
                        self.local_deadlines.remove(&wid);
                        departed_count += 1;
                        departures.push(MembershipEvent::WorkerDeparted {
                            worker_id: wid,
                            lease_term: lt,
                            reason: DepartureReason::LeaseExpired,
                        });
                    }
                }
                if !departures.is_empty() {
                    self.last_event_seq = self.events.publish_batch(departures);
                }
                let mut out = Vec::with_capacity(5);
                out.push(REPLY_OK);
                put_u32(&mut out, departed_count);
                out
            }

            MembershipCommand::SetGroupReplicas { group_id, replicas } => {
                if let Err(msg) = validate_replicas(&replicas) {
                    return encode_invalid_reply(msg);
                }
                if replicas.is_empty() {
                    self.groups.remove(&group_id);
                } else {
                    self.groups.insert(group_id, replicas.clone());
                }
                self.publish_event(MembershipEvent::GroupReplicasUpdated { group_id, replicas });
                vec![REPLY_OK]
            }

            MembershipCommand::UpdateRegionStatus {
                region_id,
                state,
                expected_epoch,
                updated_at_unix_ms,
                reason,
            } => {
                if let Err(msg) = validate_region_id(&region_id) {
                    return encode_invalid_reply(msg);
                }
                if let Err(msg) = validate_region_reason(&reason) {
                    return encode_invalid_reply(msg);
                }

                let existing = self.regions.get(&region_id);
                let current_epoch = existing.map_or(0, |r| r.epoch);
                let previous_state = existing.map(|r| r.state);

                if let Some(exp) = expected_epoch
                    && exp != current_epoch
                {
                    return encode_region_epoch_conflict_reply(&region_id, current_epoch, exp);
                }

                if let Some(prev) = previous_state
                    && !prev.can_transition_to(state)
                {
                    return encode_invalid_region_transition_reply(&region_id, prev, state);
                }

                let new_epoch = current_epoch.saturating_add(1);
                let record = RegionStatusRecord {
                    region_id: region_id.clone(),
                    state,
                    epoch: new_epoch,
                    updated_at_unix_ms,
                    reason: reason.clone(),
                };
                self.regions.insert(region_id.clone(), record.clone());

                self.publish_event(MembershipEvent::RegionStatusChanged(RegionStatusEvent {
                    region_id,
                    previous_state,
                    state,
                    epoch: new_epoch,
                    updated_at_unix_ms,
                    reason,
                }));

                let mut out = Vec::with_capacity(128);
                out.push(REPLY_OK);
                if let Err(e) = put_region_status_record(&mut out, &record) {
                    return encode_invalid_reply(&e.to_string());
                }
                out
            }

            MembershipCommand::MarkCordoned {
                worker_id,
                lease_term,
            } => {
                let Some(rec) = self.workers.get_mut(&worker_id) else {
                    return encode_not_found_reply(worker_id);
                };
                if rec.lease_term != lease_term {
                    return encode_stale_lease_reply(worker_id, rec.lease_term, lease_term);
                }
                match rec.status {
                    WorkerStatus::Departed { reason } => {
                        return encode_departed_reply(worker_id, rec.lease_term, reason);
                    }
                    WorkerStatus::Draining { .. } => {
                        return encode_invalid_reply("cannot cordon a draining worker");
                    }
                    WorkerStatus::Cordoned => {}
                    WorkerStatus::Active => {
                        rec.status = WorkerStatus::Cordoned;
                        self.publish_event(MembershipEvent::WorkerCordoned {
                            worker_id,
                            lease_term,
                        });
                    }
                }
                let cloned = self.workers[&worker_id].clone();
                let mut out = Vec::with_capacity(256);
                out.push(REPLY_OK);
                if let Err(e) = put_worker_record(&mut out, &cloned)
                    .and_then(|()| put_trailing_gpu_classes(&mut out, &cloned.probe.gpu_classes))
                {
                    return encode_invalid_reply(&e.to_string());
                }
                out
            }

            MembershipCommand::UncordonWorker {
                worker_id,
                lease_term,
            } => {
                let Some(rec) = self.workers.get_mut(&worker_id) else {
                    return encode_not_found_reply(worker_id);
                };
                if rec.lease_term != lease_term {
                    return encode_stale_lease_reply(worker_id, rec.lease_term, lease_term);
                }
                match rec.status {
                    WorkerStatus::Departed { reason } => {
                        return encode_departed_reply(worker_id, rec.lease_term, reason);
                    }
                    WorkerStatus::Draining { .. } => {
                        return encode_invalid_reply("cannot uncordon a draining worker");
                    }
                    WorkerStatus::Active => {}
                    WorkerStatus::Cordoned => {
                        rec.status = WorkerStatus::Active;
                        self.publish_event(MembershipEvent::WorkerUncordoned {
                            worker_id,
                            lease_term,
                        });
                    }
                }
                let cloned = self.workers[&worker_id].clone();
                let mut out = Vec::with_capacity(256);
                out.push(REPLY_OK);
                if let Err(e) = put_worker_record(&mut out, &cloned)
                    .and_then(|()| put_trailing_gpu_classes(&mut out, &cloned.probe.gpu_classes))
                {
                    return encode_invalid_reply(&e.to_string());
                }
                out
            }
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
        let mut out = Vec::with_capacity(64 + self.workers.len() * 192 + self.groups.len() * 64);
        out.extend_from_slice(&SNAPSHOT_MAGIC);
        put_u16(&mut out, SNAPSHOT_VERSION);
        put_u64(&mut out, self.next_worker_id);
        put_u64(&mut out, self.next_lease_term);
        put_u64(&mut out, self.last_applied_index);

        let id_count = u32::try_from(self.identity_to_worker.len())
            .map_err(|_| "identity map count overflow".to_owned())?;
        put_u32(&mut out, id_count);
        for (identity, &wid) in &self.identity_to_worker {
            put_str(&mut out, identity, "snapshot.identity").map_err(|e| e.to_string())?;
            put_u64(&mut out, wid);
        }

        let worker_count = u32::try_from(self.workers.len())
            .map_err(|_| "worker table count overflow".to_owned())?;
        put_u32(&mut out, worker_count);
        for rec in self.workers.values() {
            put_worker_record(&mut out, rec).map_err(|e| e.to_string())?;
        }

        let group_count = u32::try_from(self.groups.len())
            .map_err(|_| "group directory count overflow".to_owned())?;
        put_u32(&mut out, group_count);
        for (&gid, replicas) in &self.groups {
            put_group_id(&mut out, gid);
            put_replicas(&mut out, replicas).map_err(|e| e.to_string())?;
        }

        // Backward-compatible trailing sections: omitted when empty so snapshots without
        // region statuses or GPU slot classes remain byte-identical to legacy v1 snapshots.
        let has_gpu_classes = self
            .workers
            .values()
            .any(|w| !w.probe.gpu_classes.is_empty());
        if !self.regions.is_empty() || has_gpu_classes {
            let region_count = u32::try_from(self.regions.len())
                .map_err(|_| "region status table count overflow".to_owned())?;
            put_u32(&mut out, region_count);
            for rec in self.regions.values() {
                put_region_status_record(&mut out, rec).map_err(|e| e.to_string())?;
            }
        }
        if has_gpu_classes {
            put_worker_gpu_classes_table(&mut out, self.workers.values())
                .map_err(|e| e.to_string())?;
        }

        let checksum = crc32(&out);
        put_u32(&mut out, checksum);
        Ok(out)
    }

    fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<(), String> {
        if bytes.len() < 10 {
            return Err(format!(
                "membership snapshot too short: {} bytes",
                bytes.len()
            ));
        }
        let body_len = bytes.len() - 4;
        let expected_crc = u32::from_le_bytes(bytes[body_len..].try_into().unwrap());
        let actual_crc = crc32(&bytes[..body_len]);
        if expected_crc != actual_crc {
            return Err(format!(
                "membership snapshot CRC-32 mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
            ));
        }

        let mut cur = Cursor::new(&bytes[..body_len]);
        let magic = cur.get_array::<4>().map_err(|e| e.to_string())?;
        if magic != SNAPSHOT_MAGIC {
            return Err(format!("invalid membership snapshot magic: {magic:?}"));
        }
        let version = cur.get_u16().map_err(|e| e.to_string())?;
        if version != SNAPSHOT_VERSION {
            return Err(format!(
                "unsupported membership snapshot version: {version}"
            ));
        }

        let next_worker_id = cur.get_u64().map_err(|e| e.to_string())?;
        let next_lease_term = cur.get_u64().map_err(|e| e.to_string())?;
        let last_applied_index = cur.get_u64().map_err(|e| e.to_string())?;

        let id_count = cur.get_u32().map_err(|e| e.to_string())? as usize;
        if id_count.saturating_mul(10) > cur.remaining() {
            return Err("truncated membership snapshot identity table".into());
        }
        let mut identity_to_worker = BTreeMap::new();
        for _ in 0..id_count {
            let identity = cur
                .get_str("snapshot.identity")
                .map_err(|e| e.to_string())?;
            let wid = cur.get_u64().map_err(|e| e.to_string())?;
            identity_to_worker.insert(identity, wid);
        }

        let worker_count = cur.get_u32().map_err(|e| e.to_string())? as usize;
        if worker_count.saturating_mul(64) > cur.remaining() {
            return Err("truncated membership snapshot worker table".into());
        }
        let mut workers = BTreeMap::new();
        for _ in 0..worker_count {
            let rec = cur.get_worker_record().map_err(|e| e.to_string())?;
            workers.insert(rec.worker_id, rec);
        }

        let group_count = cur.get_u32().map_err(|e| e.to_string())? as usize;
        if group_count.saturating_mul(13) > cur.remaining() {
            return Err("truncated membership snapshot group directory".into());
        }
        let mut groups = BTreeMap::new();
        for _ in 0..group_count {
            let gid = cur.get_group_id().map_err(|e| e.to_string())?;
            let replicas = cur.get_replicas().map_err(|e| e.to_string())?;
            groups.insert(gid, replicas);
        }

        let mut regions = BTreeMap::new();
        if cur.remaining() > 0 {
            let region_count = cur.get_u32().map_err(|e| e.to_string())? as usize;
            // Minimum encoded size per RegionStatusRecord:
            // 2 (region_id len) + 1 (state) + 8 (epoch) + 8 (updated_at_unix_ms) + 2 (reason len) = 21 bytes.
            if region_count.saturating_mul(21) > cur.remaining() {
                return Err("truncated membership snapshot region status table".into());
            }
            for _ in 0..region_count {
                let rec = cur.get_region_status_record().map_err(|e| e.to_string())?;
                regions.insert(rec.region_id.clone(), rec);
            }
        }
        if cur.remaining() > 0 {
            let gpu_entries = cur
                .get_trailing_worker_gpu_classes_table()
                .map_err(|e| e.to_string())?;
            for (wid, classes) in gpu_entries {
                if let Some(rec) = workers.get_mut(&wid) {
                    rec.probe.gpu_classes = classes;
                }
            }
        }
        cur.ensure_empty().map_err(|e| e.to_string())?;

        // Rebuild local monotonic lease timers with a full safe grace window from `Instant::now()`
        // so snapshot install/recovery never prematurely fences live workers.
        let now = Instant::now();
        let mut local_deadlines = HashMap::with_capacity(workers.len());
        for (&wid, rec) in &workers {
            if !rec.status.is_departed() {
                let dur = Duration::from_millis(rec.lease_duration_ms.min(MAX_LEASE_DURATION_MS));
                if let Some(expires_at) = now.checked_add(dur) {
                    let drain_deadline_at = match rec.status {
                        WorkerStatus::Draining { drain_until_ms } => now.checked_add(
                            Duration::from_millis(drain_until_ms.min(MAX_LEASE_DURATION_MS)),
                        ),
                        _ => None,
                    };
                    local_deadlines.insert(
                        wid,
                        LocalLeaseDeadline {
                            expires_at,
                            drain_deadline_at,
                        },
                    );
                }
            }
        }

        // Identify any previously live workers that are now departed or absent in
        // the restored snapshot so departure hooks (switch/edge cache eviction) run.
        let mut newly_departed: Vec<(WorkerId, LeaseTerm, DepartureReason)> = Vec::new();
        for (&wid, old_rec) in &self.workers {
            if old_rec.status.is_departed() {
                continue;
            }
            match workers.get(&wid) {
                Some(new_rec) => {
                    if let WorkerStatus::Departed { reason } = new_rec.status {
                        newly_departed.push((wid, new_rec.lease_term, reason));
                    }
                }
                None => {
                    newly_departed.push((wid, old_rec.lease_term, DepartureReason::LeaseExpired));
                }
            }
        }

        self.next_worker_id = next_worker_id.max(1);
        self.next_lease_term = next_lease_term.max(1);
        self.last_applied_index = last_applied_index;
        self.last_event_seq = self.events.current_seq();
        self.identity_to_worker = identity_to_worker;
        self.workers = workers;
        self.groups = groups;
        self.regions = regions;
        self.local_deadlines = local_deadlines;

        // Disconnect existing event subscribers (while keeping the hub open for
        // reconnects) so lagged/snapshotted followers force clients to resync cleanly.
        self.events.disconnect_subscribers();
        for (wid, lt, reason) in newly_departed {
            self.events.notify_departure_hooks(wid, lt, reason);
        }
        Ok(())
    }
}

pub(crate) fn validate_replicas(replicas: &[ReplicaEndpoint]) -> Result<(), &'static str> {
    if replicas.len() > MAX_GROUP_REPLICAS {
        return Err("group replica count exceeds maximum");
    }
    let mut seen = HashSet::with_capacity(replicas.len());
    for ep in replicas {
        if ep.node_id == 0 {
            return Err("replica node_id must be >= 1");
        }
        if !seen.insert(ep.node_id) {
            return Err("duplicate replica node_id in group directory");
        }
    }
    Ok(())
}

// --- Reply encoding / decoding helpers ---

fn encode_not_found_reply(worker_id: WorkerId) -> Vec<u8> {
    let mut out = Vec::with_capacity(9);
    out.push(REPLY_ERR_WORKER_NOT_FOUND);
    put_u64(&mut out, worker_id);
    out
}

fn encode_stale_lease_reply(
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

fn encode_departed_reply(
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

fn encode_invalid_reply(msg: &str) -> Vec<u8> {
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

fn encode_region_epoch_conflict_reply(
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

fn encode_invalid_region_transition_reply(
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

fn check_ok_reply(resp: &[u8]) -> Result<&[u8], MembershipError> {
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
    let mut record = cur.get_worker_record()?;
    record.probe.gpu_classes = cur.get_trailing_gpu_classes()?;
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
    let mut rec = cur.get_worker_record()?;
    rec.probe.gpu_classes = cur.get_trailing_gpu_classes()?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ReplicaRole;
    use rvisor_protocol::HostArch;

    fn sample_probe(reclaimable: bool) -> HostProbe {
        HostProbe {
            arch: HostArch::Arm64,
            cpu_feature_fingerprint: [0x11; 32],
            total_memory_mib: 65_536,
            total_cpu_millis: 16_000,
            has_kvm: true,
            vivid: false,
            vivid_partial_restore: false,
            reclaimable,
            reclaim_notice_ms: if reclaimable { 120_000 } else { 0 },
            gpu_count: 1,
            kernel_major: 6,
            kernel_minor: 18,
            page_size_bytes: 4096,
            user_va_bits: 48,
            warden_build_digest: [0x22; 32],
            gpu_classes: Vec::new(),
        }
    }

    #[test]
    fn monotonic_worker_id_and_rejoin_bumps_lease_term() {
        let hub = Arc::new(EventHub::new());
        let sub = hub.subscribe();
        let mut sm = MembershipStateMachine::new(Arc::clone(&hub));

        let cmd1 = MembershipCommand::Join {
            negotiated_protocol_version: 1,
            identity: "i-spot-001".into(),
            listen_addr: "10.0.1.10:9000".into(),
            tunnel_addr: String::new(),
            probe: sample_probe(true),
            locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0xAA; 32],
            telemetry_interval_ms: 5_000,
        };
        let r1 = sm.apply(1, LeaderTerm(1), &cmd1.encode().unwrap());
        let j1 = decode_join_reply(1, LeaderTerm(1), &r1).unwrap();
        assert_eq!(j1.response.worker_id, 1);
        assert_eq!(j1.response.lease_term, LeaseTerm(1));
        assert_eq!(j1.record.status, WorkerStatus::Active);
        assert_eq!(
            sub.try_recv(),
            Some(MembershipEvent::WorkerJoined(j1.record.clone()))
        );

        // Second distinct worker gets WorkerId 2, LeaseTerm 2.
        let cmd2 = MembershipCommand::Join {
            negotiated_protocol_version: 1,
            identity: "i-ondemand-002".into(),
            listen_addr: "10.0.1.11:9000".into(),
            tunnel_addr: String::new(),
            probe: sample_probe(false),
            locality: Locality::new("us-east-1", "us-east-1b", "vpc-1"),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0xBB; 32],
            telemetry_interval_ms: 5_000,
        };
        let r2 = sm.apply(2, LeaderTerm(1), &cmd2.encode().unwrap());
        let j2 = decode_join_reply(2, LeaderTerm(1), &r2).unwrap();
        assert_eq!(j2.response.worker_id, 2);
        assert_eq!(j2.response.lease_term, LeaseTerm(2));
        let _ = sub.try_recv();

        // Rejoining existing identity keeps WorkerId 1 and strictly bumps LeaseTerm -> 3!
        let cmd3 = MembershipCommand::Join {
            negotiated_protocol_version: 1,
            identity: "i-spot-001".into(),
            listen_addr: "10.0.1.10:9001".into(),
            tunnel_addr: String::new(),
            probe: sample_probe(true),
            locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0xCC; 32],
            telemetry_interval_ms: 5_000,
        };
        let r3 = sm.apply(3, LeaderTerm(1), &cmd3.encode().unwrap());
        let j3 = decode_join_reply(3, LeaderTerm(1), &r3).unwrap();
        assert_eq!(j3.response.worker_id, 1);
        assert_eq!(j3.response.lease_term, LeaseTerm(3));
        assert_eq!(j3.record.listen_addr, "10.0.1.10:9001");
        assert_eq!(j3.record.tunnel_key, [0xCC; 32]);
        assert_eq!(
            sub.try_recv(),
            Some(MembershipEvent::WorkerJoined(j3.record))
        );

        // Stale renewal under old LeaseTerm(1) is rejected!
        let stale_renew = MembershipCommand::RenewLease {
            worker_id: 1,
            lease_term: LeaseTerm(1),
            draining: false,
            drain_until_ms: 0,
        };
        let r4 = sm.apply(4, LeaderTerm(1), &stale_renew.encode().unwrap());
        assert!(matches!(
            decode_renew_reply(4, LeaderTerm(1), &r4),
            Err(MembershipError::StaleLeaseTerm {
                worker_id: 1,
                expected: LeaseTerm(3),
                actual: LeaseTerm(1),
            })
        ));
    }

    #[test]
    fn renewal_fences_stale_expiry_sweep_and_draining_is_sticky() {
        let hub = Arc::new(EventHub::new());
        let sub = hub.subscribe();
        let mut sm = MembershipStateMachine::new(Arc::clone(&hub));

        let join = MembershipCommand::Join {
            negotiated_protocol_version: 1,
            identity: "w-1".into(),
            listen_addr: "127.0.0.1:10001".into(),
            tunnel_addr: String::new(),
            probe: sample_probe(true),
            locality: Locality::new("us-west-2", "us-west-2a", "vpc-9"),
            lease_duration_ms: 500,
            fence_margin_ms: 100,
            tunnel_key: [7; 32],
            telemetry_interval_ms: 1_000,
        };
        sm.apply(1, LeaderTerm(1), &join.encode().unwrap());
        let _ = sub.try_recv();

        // Mark draining ("draining until T").
        let drain = MembershipCommand::MarkDraining {
            worker_id: 1,
            lease_term: LeaseTerm(1),
            drain_until_ms: 115_000,
        };
        let dr = sm.apply(2, LeaderTerm(1), &drain.encode().unwrap());
        let rec = decode_worker_record_reply(&dr).unwrap();
        assert_eq!(
            rec.status,
            WorkerStatus::Draining {
                drain_until_ms: 115_000
            }
        );
        assert_eq!(
            sub.try_recv(),
            Some(MembershipEvent::WorkerDraining {
                worker_id: 1,
                lease_term: LeaseTerm(1),
                drain_until_ms: 115_000,
            })
        );

        // Renewing with draining=false keeps worker cordoned (Draining is sticky until rejoin).
        let renew = MembershipCommand::RenewLease {
            worker_id: 1,
            lease_term: LeaseTerm(1),
            draining: false,
            drain_until_ms: 0,
        };
        let rr = sm.apply(3, LeaderTerm(1), &renew.encode().unwrap());
        let rout = decode_renew_reply(3, LeaderTerm(1), &rr).unwrap();
        assert_eq!(rout.lease_renewal_seq, 1);
        assert_eq!(
            rout.status,
            WorkerStatus::Draining {
                drain_until_ms: 115_000
            }
        );

        // Stale expiry sweep referencing expected_renewal_seq=0 must be a clean no-op!
        let stale_exp = MembershipCommand::ExpireLeases {
            candidates: vec![LeaseExpiryCandidate {
                worker_id: 1,
                lease_term: LeaseTerm(1),
                expected_renewal_seq: 0,
            }],
        };
        let er1 = sm.apply(4, LeaderTerm(1), &stale_exp.encode().unwrap());
        assert_eq!(decode_expire_reply(&er1).unwrap(), 0);
        assert!(sub.try_recv().is_none());
        assert!(!sm.get_worker(1).unwrap().status.is_departed());

        // Matching expiry sweep (expected_renewal_seq=1) departs the worker and emits event.
        let valid_exp = MembershipCommand::ExpireLeases {
            candidates: vec![LeaseExpiryCandidate {
                worker_id: 1,
                lease_term: LeaseTerm(1),
                expected_renewal_seq: 1,
            }],
        };
        let er2 = sm.apply(5, LeaderTerm(1), &valid_exp.encode().unwrap());
        assert_eq!(decode_expire_reply(&er2).unwrap(), 1);
        assert_eq!(
            sub.try_recv(),
            Some(MembershipEvent::WorkerDeparted {
                worker_id: 1,
                lease_term: LeaseTerm(1),
                reason: DepartureReason::LeaseExpired,
            })
        );
        assert_eq!(
            sm.get_worker(1).unwrap().status,
            WorkerStatus::Departed {
                reason: DepartureReason::LeaseExpired
            }
        );
    }

    #[test]
    fn snapshot_roundtrip_preserves_workers_groups_and_detects_corruption() {
        let mut sm = MembershipStateMachine::default();
        let join = MembershipCommand::Join {
            negotiated_protocol_version: 1,
            identity: "w-snap".into(),
            listen_addr: "10.1.2.3:8080".into(),
            tunnel_addr: "10.1.2.3:45000".into(),
            probe: sample_probe(false),
            locality: Locality::new("eu-central-1", "eu-central-1a", "vpc-eu"),
            lease_duration_ms: 20_000,
            fence_margin_ms: 4_000,
            tunnel_key: [0x5A; 32],
            telemetry_interval_ms: 2_500,
        };
        sm.apply(1, LeaderTerm(1), &join.encode().unwrap());

        let group_id = GroupId::log_shard(7);
        let replicas = vec![
            ReplicaEndpoint {
                node_id: 1,
                raft_addr: "10.1.2.10:7001".into(),
                client_addr: "10.1.2.10:7101".into(),
                region_id: "eu-central-1".into(),
                az_id: "eu-central-1a".into(),
                role: ReplicaRole::Voter,
            },
            ReplicaEndpoint {
                node_id: 2,
                raft_addr: "10.1.2.11:7001".into(),
                client_addr: "10.1.2.11:7101".into(),
                region_id: "eu-central-1".into(),
                az_id: "eu-central-1b".into(),
                role: ReplicaRole::Learner,
            },
        ];
        let set_grp = MembershipCommand::SetGroupReplicas {
            group_id,
            replicas: replicas.clone(),
        };
        sm.apply(2, LeaderTerm(1), &set_grp.encode().unwrap());

        let snap = sm.encode_snapshot().unwrap();
        let mut restored = MembershipStateMachine::default();
        restored.restore_snapshot(&snap).unwrap();

        assert_eq!(restored.next_worker_id(), 2);
        assert_eq!(restored.next_lease_term(), LeaseTerm(2));
        assert_eq!(restored.last_applied_index(), 2);
        assert_eq!(restored.get_worker(1), sm.get_worker(1));
        assert_eq!(
            restored.get_group_replicas(group_id),
            Some(replicas.as_slice())
        );
        assert!(!restored.is_region_empty("eu-central-1"));
        assert!(restored.is_region_empty("us-east-1"));
        assert!(restored.local_lease_remaining(1, Instant::now()).is_some());

        // Corrupt a byte -> CRC-32 verification rejects snapshot cleanly.
        let mut bad = snap.clone();
        bad[12] ^= 0xFF;
        let mut fresh = MembershipStateMachine::default();
        assert!(fresh.restore_snapshot(&bad).is_err());
    }

    #[test]
    fn join_command_and_snapshot_keep_the_capability_bits_in_the_byte_that_held_has_kvm() {
        let join = |has_kvm, vivid, vivid_partial_restore| MembershipCommand::Join {
            negotiated_protocol_version: 1,
            identity: "w-vivid".into(),
            listen_addr: "10.1.2.3:8080".into(),
            tunnel_addr: String::new(),
            probe: HostProbe {
                has_kvm,
                vivid,
                vivid_partial_restore,
                ..sample_probe(false)
            },
            locality: Locality::new("eu-central-1", "eu-central-1a", "vpc-eu"),
            lease_duration_ms: 20_000,
            fence_margin_ms: 4_000,
            tunnel_key: [0x5A; 32],
            telemetry_interval_ms: 2_500,
        };

        // A command written when the byte was `has_kvm` alone (0 or 1) is the same bytes now.
        let plain = join(false, false, false).encode().unwrap();
        let kvm = join(true, false, false).encode().unwrap();
        let differing: Vec<usize> = (0..plain.len()).filter(|&i| plain[i] != kvm[i]).collect();
        let [at] = differing[..] else {
            panic!("has_kvm changes {} bytes", differing.len());
        };
        assert_eq!((plain[at], kvm[at]), (0, 1));

        for (has_kvm, vivid, partial, byte) in [
            (false, false, false, 0),
            (true, false, false, 1),
            (true, true, false, 3),
            (true, true, true, 7),
        ] {
            let cmd = join(has_kvm, vivid, partial);
            let bytes = cmd.encode().unwrap();
            assert_eq!(bytes[at], byte);
            assert_eq!(MembershipCommand::decode(&bytes).unwrap(), cmd);
        }
        for byte in [2, 4, 8] {
            let mut bytes = kvm.clone();
            bytes[at] = byte;
            assert!(MembershipCommand::decode(&bytes).is_err(), "{byte}");
        }

        let mut sm = MembershipStateMachine::default();
        sm.apply(1, LeaderTerm(1), &join(true, true, true).encode().unwrap());
        let mut restored = MembershipStateMachine::default();
        restored
            .restore_snapshot(&sm.encode_snapshot().unwrap())
            .unwrap();
        let probe = &restored.get_worker(1).unwrap().probe;
        assert!(probe.has_kvm && probe.vivid && probe.vivid_partial_restore);
    }

    #[test]
    fn restore_snapshot_disconnects_subscribers_and_fires_departure_hooks() {
        use crate::events::RecvTimeoutError;
        use std::sync::Mutex;

        let hub = Arc::new(EventHub::new());
        let mut sm = MembershipStateMachine::new(Arc::clone(&hub));

        // Join workers 1 and 2 on `sm`.
        for (idx, id) in [(1u64, "w1"), (2u64, "w2")] {
            let join = MembershipCommand::Join {
                negotiated_protocol_version: 1,
                identity: id.into(),
                listen_addr: format!("10.0.0.{idx}:9000"),
                tunnel_addr: String::new(),
                probe: sample_probe(true),
                locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
                lease_duration_ms: 30_000,
                fence_margin_ms: 5_000,
                tunnel_key: [idx as u8; 32],
                telemetry_interval_ms: 5_000,
            };
            sm.apply(idx, LeaderTerm(1), &join.encode().unwrap());
        }

        // Snapshot a diverged leader state where worker 1 is CloudTerminated and worker 2 is absent.
        let mut leader_sm = MembershipStateMachine::default();
        let join1 = MembershipCommand::Join {
            negotiated_protocol_version: 1,
            identity: "w1".into(),
            listen_addr: "10.0.0.1:9000".into(),
            tunnel_addr: String::new(),
            probe: sample_probe(true),
            locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [1; 32],
            telemetry_interval_ms: 5_000,
        };
        leader_sm.apply(1, LeaderTerm(1), &join1.encode().unwrap());
        leader_sm.apply(
            2,
            LeaderTerm(1),
            &MembershipCommand::MarkCloudTerminated {
                worker_id: 1,
                expected_lease_term: None,
            }
            .encode()
            .unwrap(),
        );
        let snap = leader_sm.encode_snapshot().unwrap();

        let sub = hub.subscribe();
        let departed: Arc<Mutex<Vec<(WorkerId, LeaseTerm, DepartureReason)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let departed_c = Arc::clone(&departed);
        hub.register_departure_hook(move |wid, lt, reason| {
            departed_c.lock().unwrap().push((wid, lt, reason));
        });

        sm.restore_snapshot(&snap).unwrap();

        // Existing subscriber is disconnected so it reconnects and resyncs.
        assert_eq!(
            sub.recv_timeout(Duration::from_millis(50)),
            Err(RecvTimeoutError::Closed)
        );
        // Departure hooks fired for both newly-departed worker 1 and absent worker 2!
        let recorded = departed.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                (1, LeaseTerm(1), DepartureReason::CloudTerminated),
                (2, LeaseTerm(2), DepartureReason::LeaseExpired),
            ]
        );
        // Hub remains open for new subscribers after snapshot install.
        let sub_after = hub.subscribe();
        assert_eq!(hub.subscriber_count(), 1);
        let join3 = MembershipCommand::Join {
            negotiated_protocol_version: 1,
            identity: "w3".into(),
            listen_addr: "10.0.0.3:9000".into(),
            tunnel_addr: String::new(),
            probe: sample_probe(false),
            locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [3; 32],
            telemetry_interval_ms: 5_000,
        };
        sm.apply(3, LeaderTerm(2), &join3.encode().unwrap());
        assert!(matches!(
            sub_after.try_recv(),
            Some(MembershipEvent::WorkerJoined(rec)) if rec.worker_id == 2
        ));
    }

    #[test]
    fn encode_invalid_reply_handles_multibyte_utf8_truncation_without_panic() {
        let huge_utf8 = "🦀".repeat(20_000); // 80,000 bytes (> u16::MAX)
        let encoded = encode_invalid_reply(&huge_utf8);
        match check_ok_reply(&encoded) {
            Err(MembershipError::InvalidRequest(msg)) => {
                assert!(msg.len() <= usize::from(u16::MAX));
                assert!(msg.ends_with('🦀'));
            }
            other => panic!("expected InvalidRequest, got {other:?}"),
        }
    }

    #[test]
    fn mark_cloud_terminated_atomic_lease_term_fencing_and_legacy_decode() {
        // 1. Codec backward compatibility & strict validation.
        let unfenced = MembershipCommand::MarkCloudTerminated {
            worker_id: 42,
            expected_lease_term: None,
        };
        let unfenced_bytes = unfenced.encode().unwrap();
        assert_eq!(unfenced_bytes.len(), 9); // 1-byte tag + 8-byte worker_id (legacy layout)
        assert_eq!(
            MembershipCommand::decode(&unfenced_bytes).unwrap(),
            unfenced
        );

        // Explicit trailing tag `0` also decodes cleanly to `None`.
        let mut explicit_none = unfenced_bytes.clone();
        explicit_none.push(0);
        assert_eq!(MembershipCommand::decode(&explicit_none).unwrap(), unfenced);

        let fenced = MembershipCommand::MarkCloudTerminated {
            worker_id: 42,
            expected_lease_term: Some(LeaseTerm(9)),
        };
        let fenced_bytes = fenced.encode().unwrap();
        assert_eq!(fenced_bytes.len(), 18); // 1-byte tag + 8-byte wid + 1-byte tag + 8-byte term
        assert_eq!(MembershipCommand::decode(&fenced_bytes).unwrap(), fenced);

        // Invalid trailing tag, truncated lease term, and extra trailing bytes fail cleanly.
        let mut bad_tag = unfenced_bytes.clone();
        bad_tag.push(2);
        assert!(matches!(
            MembershipCommand::decode(&bad_tag),
            Err(WireError::InvalidDiscriminant { .. })
        ));
        let mut truncated = unfenced_bytes.clone();
        truncated.extend_from_slice(&[1, 0, 0]);
        assert!(matches!(
            MembershipCommand::decode(&truncated),
            Err(WireError::BufferTooShort { .. })
        ));
        let mut trailing = fenced_bytes.clone();
        trailing.push(0xFF);
        assert!(matches!(
            MembershipCommand::decode(&trailing),
            Err(WireError::TrailingBytes(1))
        ));

        // 2. State machine atomic fencing semantics.
        let hub = Arc::new(EventHub::new());
        let sub = hub.subscribe();
        let mut sm = MembershipStateMachine::new(Arc::clone(&hub));

        let join_cmd = |listen_addr: &str| MembershipCommand::Join {
            negotiated_protocol_version: 1,
            identity: "w-fenced".into(),
            listen_addr: listen_addr.into(),
            tunnel_addr: String::new(),
            probe: sample_probe(true),
            locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x11; 32],
            telemetry_interval_ms: 5_000,
        };
        sm.apply(
            1,
            LeaderTerm(1),
            &join_cmd("10.0.0.1:9000").encode().unwrap(),
        );
        let r2 = sm.apply(
            2,
            LeaderTerm(1),
            &join_cmd("10.0.0.1:9001").encode().unwrap(),
        );
        let j2 = decode_join_reply(2, LeaderTerm(1), &r2).unwrap();
        assert_eq!(j2.record.worker_id, 1);
        assert_eq!(j2.record.lease_term, LeaseTerm(2));
        let _ = sub.try_recv();
        let _ = sub.try_recv();

        // Stale lower LeaseTerm(1) and LeaseTerm(0) rejected without mutating state or emitting events.
        for bad_lt in [LeaseTerm(0), LeaseTerm(1), LeaseTerm(3)] {
            let cmd = MembershipCommand::MarkCloudTerminated {
                worker_id: 1,
                expected_lease_term: Some(bad_lt),
            };
            let idx = 3 + bad_lt.0;
            let reply = sm.apply(idx, LeaderTerm(1), &cmd.encode().unwrap());
            assert!(matches!(
                decode_worker_record_reply(&reply),
                Err(MembershipError::StaleLeaseTerm {
                    worker_id: 1,
                    expected: LeaseTerm(2),
                    actual,
                }) if actual == bad_lt
            ));
            assert_eq!(sm.get_worker(1).unwrap().status, WorkerStatus::Active);
            assert!(sm.local_lease_remaining(1, Instant::now()).is_some());
            assert!(sub.try_recv().is_none());
        }

        // Exact LeaseTerm(2) succeeds atomically and emits WorkerDeparted once.
        let ok_cmd = MembershipCommand::MarkCloudTerminated {
            worker_id: 1,
            expected_lease_term: Some(LeaseTerm(2)),
        };
        let ok_reply = sm.apply(10, LeaderTerm(1), &ok_cmd.encode().unwrap());
        let rec = decode_worker_record_reply(&ok_reply).unwrap();
        assert_eq!(
            rec.status,
            WorkerStatus::Departed {
                reason: DepartureReason::CloudTerminated
            }
        );
        assert!(sm.local_lease_remaining(1, Instant::now()).is_none());
        assert_eq!(
            sub.try_recv(),
            Some(MembershipEvent::WorkerDeparted {
                worker_id: 1,
                lease_term: LeaseTerm(2),
                reason: DepartureReason::CloudTerminated,
            })
        );

        // Idempotent retry on exact departed LeaseTerm(2) and unfenced None; mismatched term fails.
        let retry_exact = sm.apply(11, LeaderTerm(1), &ok_cmd.encode().unwrap());
        assert_eq!(decode_worker_record_reply(&retry_exact).unwrap(), rec);
        assert!(sub.try_recv().is_none());

        let retry_none = sm.apply(
            12,
            LeaderTerm(1),
            &MembershipCommand::MarkCloudTerminated {
                worker_id: 1,
                expected_lease_term: None,
            }
            .encode()
            .unwrap(),
        );
        assert_eq!(decode_worker_record_reply(&retry_none).unwrap(), rec);
        assert!(sub.try_recv().is_none());

        let retry_stale = sm.apply(
            13,
            LeaderTerm(1),
            &MembershipCommand::MarkCloudTerminated {
                worker_id: 1,
                expected_lease_term: Some(LeaseTerm(1)),
            }
            .encode()
            .unwrap(),
        );
        assert!(matches!(
            decode_worker_record_reply(&retry_stale),
            Err(MembershipError::StaleLeaseTerm {
                worker_id: 1,
                expected: LeaseTerm(2),
                actual: LeaseTerm(1),
            })
        ));

        // Rejoin bumps LeaseTerm -> 3; replaying old LeaseTerm(2) is fenced cleanly!
        let r3 = sm.apply(
            14,
            LeaderTerm(1),
            &join_cmd("10.0.0.1:9002").encode().unwrap(),
        );
        let j3 = decode_join_reply(14, LeaderTerm(1), &r3).unwrap();
        assert_eq!(j3.record.lease_term, LeaseTerm(3));
        let _ = sub.try_recv();

        let replay_old = sm.apply(15, LeaderTerm(1), &ok_cmd.encode().unwrap());
        assert!(matches!(
            decode_worker_record_reply(&replay_old),
            Err(MembershipError::StaleLeaseTerm {
                worker_id: 1,
                expected: LeaseTerm(3),
                actual: LeaseTerm(2),
            })
        ));
        assert_eq!(sm.get_worker(1).unwrap().status, WorkerStatus::Active);
        assert!(sub.try_recv().is_none());
    }

    #[test]
    fn region_state_transitions_and_validation() {
        // Discriminants & string names.
        for (raw, expected, name) in [
            (1u8, RegionState::Healthy, "healthy"),
            (2u8, RegionState::Degraded, "degraded"),
            (3u8, RegionState::Blackout, "blackout"),
            (4u8, RegionState::Recovering, "recovering"),
        ] {
            assert_eq!(RegionState::from_u8(raw).unwrap(), expected);
            assert_eq!(expected.as_u8(), raw);
            assert_eq!(expected.as_str(), name);
            assert_eq!(expected.to_string(), name);
        }
        for bad in [0u8, 5, 255] {
            assert!(matches!(
                RegionState::from_u8(bad),
                Err(WireError::InvalidDiscriminant { .. })
            ));
        }

        // Exhaustive 4x4 lifecycle transition matrix.
        use RegionState::{Blackout, Degraded, Healthy, Recovering};
        let allowed = [
            (Healthy, Healthy, true),
            (Healthy, Degraded, true),
            (Healthy, Blackout, true),
            (Healthy, Recovering, false),
            (Degraded, Healthy, true),
            (Degraded, Degraded, true),
            (Degraded, Blackout, true),
            (Degraded, Recovering, false),
            (Blackout, Healthy, false),
            (Blackout, Degraded, false),
            (Blackout, Blackout, true),
            (Blackout, Recovering, true),
            (Recovering, Healthy, true),
            (Recovering, Degraded, true),
            (Recovering, Blackout, true),
            (Recovering, Recovering, true),
        ];
        for (from, to, expect) in allowed {
            assert_eq!(
                from.can_transition_to(to),
                expect,
                "transition {from} -> {to}"
            );
        }

        // Region ID and reason validation bounds.
        assert!(validate_region_id("us-east-1").is_ok());
        assert!(validate_region_id("eu_central-2").is_ok());
        assert!(validate_region_id(&"a".repeat(64)).is_ok());
        assert!(validate_region_id("").is_err());
        assert!(validate_region_id(&"a".repeat(65)).is_err());
        assert!(validate_region_id("US-EAST-1").is_err());
        assert!(validate_region_id("us east 1").is_err());
        assert!(validate_region_id("us/east-1").is_err());

        assert!(validate_region_reason("").is_ok());
        assert!(validate_region_reason(&"r".repeat(256)).is_ok());
        assert!(validate_region_reason(&"r".repeat(257)).is_err());
    }

    #[test]
    fn region_status_lifecycle_epoch_cas_and_events() {
        let hub = Arc::new(EventHub::new());
        let sub = hub.subscribe();
        let mut sm = MembershipStateMachine::new(Arc::clone(&hub));

        let mut next_idx = 1u64;
        let mut apply_update = |sm: &mut MembershipStateMachine,
                                region_id: &str,
                                state: RegionState,
                                expected_epoch: Option<u64>,
                                ts: u64,
                                reason: &str| {
            let cmd = MembershipCommand::UpdateRegionStatus {
                region_id: region_id.to_owned(),
                state,
                expected_epoch,
                updated_at_unix_ms: ts,
                reason: reason.to_owned(),
            };
            let encoded = cmd.encode().unwrap();
            assert_eq!(MembershipCommand::decode(&encoded).unwrap(), cmd);
            let idx = next_idx;
            next_idx += 1;
            let reply = sm.apply(idx, LeaderTerm(1), &encoded);
            decode_region_status_reply(&reply)
        };

        // Initial registration with wrong expected_epoch (1 instead of 0) fails cleanly.
        assert!(matches!(
            apply_update(&mut sm, "us-east-1", RegionState::Healthy, Some(1), 1000, "init"),
            Err(MembershipError::RegionEpochConflict {
                region_id,
                current_epoch: 0,
                expected_epoch: 1,
            }) if region_id == "us-east-1"
        ));
        assert!(sm.get_region_status("us-east-1").is_none());
        assert!(sub.try_recv().is_none());

        // Initial registration with expected_epoch = Some(0) succeeds at epoch 1.
        let r1 = apply_update(
            &mut sm,
            "us-east-1",
            RegionState::Healthy,
            Some(0),
            1000,
            "initial registration",
        )
        .unwrap();
        assert_eq!(r1.epoch, 1);
        assert_eq!(r1.state, RegionState::Healthy);
        assert_eq!(
            sub.try_recv(),
            Some(MembershipEvent::RegionStatusChanged(RegionStatusEvent {
                region_id: "us-east-1".into(),
                previous_state: None,
                state: RegionState::Healthy,
                epoch: 1,
                updated_at_unix_ms: 1000,
                reason: "initial registration".into(),
            }))
        );

        // Stale CAS (expected_epoch = Some(0)) rejected without mutating state or emitting events.
        assert!(matches!(
            apply_update(&mut sm, "us-east-1", RegionState::Degraded, Some(0), 2000, "stale"),
            Err(MembershipError::RegionEpochConflict {
                region_id,
                current_epoch: 1,
                expected_epoch: 0,
            }) if region_id == "us-east-1"
        ));
        assert_eq!(sm.get_region_status("us-east-1").unwrap().epoch, 1);
        assert!(sub.try_recv().is_none());

        // Healthy -> Degraded -> Blackout.
        let r2 = apply_update(
            &mut sm,
            "us-east-1",
            RegionState::Degraded,
            Some(1),
            2000,
            "elevated 5xx",
        )
        .unwrap();
        assert_eq!(r2.epoch, 2);
        assert_eq!(
            sub.try_recv(),
            Some(MembershipEvent::RegionStatusChanged(RegionStatusEvent {
                region_id: "us-east-1".into(),
                previous_state: Some(RegionState::Healthy),
                state: RegionState::Degraded,
                epoch: 2,
                updated_at_unix_ms: 2000,
                reason: "elevated 5xx".into(),
            }))
        );

        let r3 = apply_update(
            &mut sm,
            "us-east-1",
            RegionState::Blackout,
            Some(2),
            3000,
            "az fiber cut",
        )
        .unwrap();
        assert_eq!(r3.epoch, 3);
        let _ = sub.try_recv();

        // Direct Blackout -> Healthy and Blackout -> Degraded MUST be rejected!
        for forbidden in [RegionState::Healthy, RegionState::Degraded] {
            assert!(matches!(
                apply_update(&mut sm, "us-east-1", forbidden, Some(3), 4000, "skip"),
                Err(MembershipError::InvalidRegionTransition {
                    region_id,
                    from: RegionState::Blackout,
                    to,
                }) if region_id == "us-east-1" && to == forbidden
            ));
            assert_eq!(sm.get_region_status("us-east-1").unwrap().epoch, 3);
            assert_eq!(
                sm.get_region_status("us-east-1").unwrap().state,
                RegionState::Blackout
            );
            assert!(sub.try_recv().is_none());
        }

        // Same-state refresh (Blackout -> Blackout) is allowed and bumps epoch.
        let r4 = apply_update(
            &mut sm,
            "us-east-1",
            RegionState::Blackout,
            Some(3),
            4500,
            "still blacked out",
        )
        .unwrap();
        assert_eq!(r4.epoch, 4);
        assert_eq!(
            sub.try_recv(),
            Some(MembershipEvent::RegionStatusChanged(RegionStatusEvent {
                region_id: "us-east-1".into(),
                previous_state: Some(RegionState::Blackout),
                state: RegionState::Blackout,
                epoch: 4,
                updated_at_unix_ms: 4500,
                reason: "still blacked out".into(),
            }))
        );

        // Gated recovery: Blackout -> Recovering -> Healthy.
        let r5 = apply_update(
            &mut sm,
            "us-east-1",
            RegionState::Recovering,
            Some(4),
            5000,
            "probes passing",
        )
        .unwrap();
        assert_eq!(r5.epoch, 5);
        let _ = sub.try_recv();

        let r6 = apply_update(
            &mut sm,
            "us-east-1",
            RegionState::Healthy,
            Some(5),
            6000,
            "full traffic restored",
        )
        .unwrap();
        assert_eq!(r6.epoch, 6);
        assert_eq!(
            sub.try_recv(),
            Some(MembershipEvent::RegionStatusChanged(RegionStatusEvent {
                region_id: "us-east-1".into(),
                previous_state: Some(RegionState::Recovering),
                state: RegionState::Healthy,
                epoch: 6,
                updated_at_unix_ms: 6000,
                reason: "full traffic restored".into(),
            }))
        );

        // First registration for a new region allows any initial state (e.g. Blackout) at epoch 1.
        let r_eu = apply_update(
            &mut sm,
            "eu-west-1",
            RegionState::Blackout,
            None,
            7000,
            "bootstrapped during outage",
        )
        .unwrap();
        assert_eq!(r_eu.epoch, 1);
        assert_eq!(r_eu.state, RegionState::Blackout);
        let _ = sub.try_recv();

        // Validation rejects bad region_id and oversized reason inside apply.
        assert!(matches!(
            apply_update(&mut sm, "BAD REGION!", RegionState::Healthy, None, 8000, ""),
            Err(MembershipError::InvalidRequest(_))
        ));
        assert!(matches!(
            apply_update(
                &mut sm,
                "ap-south-1",
                RegionState::Healthy,
                None,
                8000,
                &"x".repeat(257),
            ),
            Err(MembershipError::InvalidRequest(_))
        ));
        assert!(sub.try_recv().is_none());
    }

    #[test]
    fn region_status_snapshot_roundtrip_and_v1_backward_compat() {
        // 1. Build a legacy v1 snapshot without any region statuses.
        let mut legacy_sm = MembershipStateMachine::default();
        let join = MembershipCommand::Join {
            negotiated_protocol_version: 1,
            identity: "w-legacy".into(),
            listen_addr: "10.0.0.1:9000".into(),
            tunnel_addr: String::new(),
            probe: sample_probe(false),
            locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x11; 32],
            telemetry_interval_ms: 5_000,
        };
        legacy_sm.apply(1, LeaderTerm(1), &join.encode().unwrap());
        let legacy_snap = legacy_sm.encode_snapshot().unwrap();

        // 2. Populate a second state machine with region statuses and verify snapshot roundtrip.
        let mut sm = MembershipStateMachine::default();
        sm.apply(1, LeaderTerm(1), &join.encode().unwrap());
        for (idx, (reg, st, ts, reason)) in [
            (
                2u64,
                ("us-east-1", RegionState::Blackout, 1000u64, "outage"),
            ),
            (
                3u64,
                ("eu-west-1", RegionState::Degraded, 2000u64, "high latency"),
            ),
            (4u64, ("ap-south-1", RegionState::Healthy, 3000u64, "ok")),
        ] {
            let cmd = MembershipCommand::UpdateRegionStatus {
                region_id: reg.into(),
                state: st,
                expected_epoch: None,
                updated_at_unix_ms: ts,
                reason: reason.into(),
            };
            sm.apply(idx, LeaderTerm(1), &cmd.encode().unwrap());
        }

        let snap_with_regions = sm.encode_snapshot().unwrap();
        assert!(snap_with_regions.len() > legacy_snap.len());

        let mut restored = MembershipStateMachine::default();
        restored.restore_snapshot(&snap_with_regions).unwrap();
        let listed = restored.list_region_statuses();
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[0].region_id, "ap-south-1");
        assert_eq!(listed[1].region_id, "eu-west-1");
        assert_eq!(listed[2].region_id, "us-east-1");
        assert_eq!(listed[2].state, RegionState::Blackout);
        assert_eq!(listed[2].epoch, 1);
        assert_eq!(listed[2].reason, "outage");

        // 3. Restoring a legacy v1 snapshot without a trailing regions section clears regions cleanly.
        restored.restore_snapshot(&legacy_snap).unwrap();
        assert!(restored.list_region_statuses().is_empty());
        assert!(restored.get_region_status("us-east-1").is_none());
        assert_eq!(restored.worker_count(), 1);

        // 4. Corrupting a byte inside the trailing regions section fails CRC-32 cleanly.
        let mut corrupted = snap_with_regions.clone();
        let idx = corrupted.len() - 6;
        corrupted[idx] ^= 0x55;
        let mut fresh = MembershipStateMachine::default();
        assert!(fresh.restore_snapshot(&corrupted).is_err());
    }

    #[test]
    fn gpu_classes_command_snapshot_roundtrip_and_legacy_compat() {
        use rvisor_protocol::{GpuClass, GpuSlotClass};

        let gpu_classes = vec![
            GpuSlotClass {
                class: GpuClass {
                    pci_vendor_id: 0x10de,
                    pci_device_id: 0x2330,
                    memory_mib: 81_920,
                    driver_version: "580.105.08".into(),
                    mig_profile: String::new(),
                },
                model: "NVIDIA H100 80GB HBM3".into(),
                count: 4,
            },
            GpuSlotClass {
                class: GpuClass {
                    pci_vendor_id: 0x10de,
                    pci_device_id: 0x2330,
                    memory_mib: 81_920,
                    driver_version: "580.105.08".into(),
                    mig_profile: "1g.10gb".into(),
                },
                model: "NVIDIA H100 80GB HBM3".into(),
                count: 7,
            },
        ];

        // 1. Legacy CMD_JOIN without gpu_classes decodes cleanly with empty gpu_classes.
        let legacy_join = MembershipCommand::Join {
            negotiated_protocol_version: 3,
            identity: "w-cpu".into(),
            listen_addr: "10.0.0.1:9000".into(),
            tunnel_addr: String::new(),
            probe: sample_probe(false),
            locality: Locality::new("us-west-2", "usw2-az1", "vpc-1"),
            lease_duration_ms: 15_000,
            fence_margin_ms: 3_000,
            tunnel_key: [0x22; 32],
            telemetry_interval_ms: 5_000,
        };
        let legacy_bytes = legacy_join.encode().unwrap();
        let decoded_legacy = MembershipCommand::decode(&legacy_bytes).unwrap();
        assert_eq!(decoded_legacy, legacy_join);

        // 2. CMD_JOIN with gpu_classes round-trips and preserves gpu_classes in reply & state.
        let mut gpu_probe = sample_probe(false);
        gpu_probe.gpu_count = 5;
        gpu_probe.gpu_classes = gpu_classes.clone();
        let gpu_join = MembershipCommand::Join {
            negotiated_protocol_version: 3,
            identity: "w-gpu".into(),
            listen_addr: "10.0.0.2:9000".into(),
            tunnel_addr: String::new(),
            probe: gpu_probe,
            locality: Locality::new("us-west-2", "usw2-az1", "vpc-1"),
            lease_duration_ms: 15_000,
            fence_margin_ms: 3_000,
            tunnel_key: [0x33; 32],
            telemetry_interval_ms: 5_000,
        };
        let gpu_bytes = gpu_join.encode().unwrap();
        assert!(gpu_bytes.len() > legacy_bytes.len());
        assert_eq!(MembershipCommand::decode(&gpu_bytes).unwrap(), gpu_join);

        let mut sm = MembershipStateMachine::default();
        let legacy_reply = sm.apply(1, LeaderTerm(1), &legacy_bytes);
        let legacy_outcome = decode_join_reply(1, LeaderTerm(1), &legacy_reply).unwrap();
        assert!(legacy_outcome.record.probe.gpu_classes.is_empty());
        let snap_without_gpu = sm.encode_snapshot().unwrap();

        let gpu_reply = sm.apply(2, LeaderTerm(1), &gpu_bytes);
        let gpu_outcome = decode_join_reply(2, LeaderTerm(1), &gpu_reply).unwrap();
        assert_eq!(gpu_outcome.record.probe.gpu_classes, gpu_classes);

        // MarkCordoned reply also preserves gpu_classes.
        let cordon_cmd = MembershipCommand::MarkCordoned {
            worker_id: gpu_outcome.record.worker_id,
            lease_term: gpu_outcome.record.lease_term,
        };
        let cordon_reply = sm.apply(3, LeaderTerm(1), &cordon_cmd.encode().unwrap());
        let cordoned = decode_worker_record_reply(&cordon_reply).unwrap();
        assert_eq!(cordoned.probe.gpu_classes, gpu_classes);

        // 3. Snapshot round-trip without regions preserves gpu_classes.
        let snap_gpu_no_regions = sm.encode_snapshot().unwrap();
        let mut restored = MembershipStateMachine::default();
        restored.restore_snapshot(&snap_gpu_no_regions).unwrap();
        assert!(restored.list_region_statuses().is_empty());
        assert_eq!(
            restored
                .get_worker(gpu_outcome.record.worker_id)
                .unwrap()
                .probe
                .gpu_classes,
            gpu_classes
        );
        assert!(
            restored
                .get_worker(legacy_outcome.record.worker_id)
                .unwrap()
                .probe
                .gpu_classes
                .is_empty()
        );

        // 4. Snapshot round-trip WITH regions preserves both regions and gpu_classes.
        let region_cmd = MembershipCommand::UpdateRegionStatus {
            region_id: "us-west-2".into(),
            state: RegionState::Healthy,
            expected_epoch: None,
            updated_at_unix_ms: 42,
            reason: "ok".into(),
        };
        sm.apply(4, LeaderTerm(1), &region_cmd.encode().unwrap());
        let snap_gpu_with_regions = sm.encode_snapshot().unwrap();
        let mut restored2 = MembershipStateMachine::default();
        restored2.restore_snapshot(&snap_gpu_with_regions).unwrap();
        assert_eq!(restored2.list_region_statuses().len(), 1);
        assert_eq!(
            restored2
                .get_worker(gpu_outcome.record.worker_id)
                .unwrap()
                .probe
                .gpu_classes,
            gpu_classes
        );

        // 5. Restoring legacy snapshot without gpu_classes succeeds cleanly.
        restored2.restore_snapshot(&snap_without_gpu).unwrap();
        assert_eq!(restored2.worker_count(), 1);
        assert!(
            restored2
                .get_worker(legacy_outcome.record.worker_id)
                .unwrap()
                .probe
                .gpu_classes
                .is_empty()
        );
    }

    #[test]
    fn tunnel_addr_validation_snapshot_and_v1_snapshot_refusal() {
        let mut sm = MembershipStateMachine::default();

        // Invalid tunnel_addr values are refused with messages naming `tunnel_addr`.
        let mut next_log_idx = 1u64;
        for bad in [
            "not-an-addr",
            "localhost:45000",
            "10.0.0.1",
            "0.0.0.0:45000",
            "[::]:45000",
            "[::ffff:0.0.0.0]:45000",
            "10.0.0.1:0",
            "[fd00::1]:0",
        ] {
            let cmd = MembershipCommand::Join {
                negotiated_protocol_version: 3,
                identity: "w-bad".into(),
                listen_addr: "10.0.0.1:9000".into(),
                tunnel_addr: bad.into(),
                probe: sample_probe(false),
                locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
                lease_duration_ms: 30_000,
                fence_margin_ms: 5_000,
                tunnel_key: [0x11; 32],
                telemetry_interval_ms: 5_000,
            };
            let log_idx = next_log_idx;
            next_log_idx += 1;
            let reply = sm.apply(log_idx, LeaderTerm(1), &cmd.encode().unwrap());
            let err = decode_join_reply(log_idx, LeaderTerm(1), &reply)
                .expect_err("invalid tunnel_addr must be refused");
            match err {
                MembershipError::InvalidRequest(msg) => {
                    assert!(
                        msg.contains("tunnel_addr"),
                        "error for {bad:?} must name tunnel_addr, got {msg:?}"
                    );
                }
                other => panic!("expected InvalidRequest for {bad:?}, got {other:?}"),
            }
            assert_eq!(sm.worker_count(), 0);
        }

        // Valid IPv4, IPv6, and empty tunnel_addr join and survive snapshot round-trip.
        for (idx, (id, addr)) in [
            ("w-v4", "10.0.0.7:45000"),
            ("w-v6", "[fd00::7]:45000"),
            ("w-none", ""),
        ]
        .into_iter()
        .enumerate()
        {
            let cmd = MembershipCommand::Join {
                negotiated_protocol_version: 3,
                identity: id.into(),
                listen_addr: format!("10.0.0.{}:9000", idx + 1),
                tunnel_addr: addr.into(),
                probe: sample_probe(false),
                locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
                lease_duration_ms: 30_000,
                fence_margin_ms: 5_000,
                tunnel_key: [0x22; 32],
                telemetry_interval_ms: 5_000,
            };
            let log_idx = next_log_idx;
            next_log_idx += 1;
            let reply = sm.apply(log_idx, LeaderTerm(1), &cmd.encode().unwrap());
            let out = decode_join_reply(log_idx, LeaderTerm(1), &reply).unwrap();
            assert_eq!(out.record.tunnel_addr, addr);
        }

        let snap = sm.encode_snapshot().unwrap();
        let mut restored = MembershipStateMachine::default();
        restored.restore_snapshot(&snap).unwrap();
        assert_eq!(
            restored.get_worker(1).unwrap().tunnel_addr,
            "10.0.0.7:45000"
        );
        assert_eq!(
            restored.get_worker(2).unwrap().tunnel_addr,
            "[fd00::7]:45000"
        );
        assert_eq!(restored.get_worker(3).unwrap().tunnel_addr, "");

        // v1 RVMS snapshots are refused now that SNAPSHOT_VERSION = 2.
        let mut v1_snap = snap;
        let body_len = v1_snap.len() - 4;
        v1_snap[4..6].copy_from_slice(&1u16.to_le_bytes());
        let crc = crc32(&v1_snap[..body_len]);
        v1_snap[body_len..].copy_from_slice(&crc.to_le_bytes());
        let err = restored
            .restore_snapshot(&v1_snap)
            .expect_err("v1 RVMS snapshot must be refused");
        assert!(
            err.contains("unsupported membership snapshot version: 1"),
            "expected unsupported version 1 error, got {err:?}"
        );
    }
}
