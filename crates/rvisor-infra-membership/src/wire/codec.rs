//! [`MembershipMessage`] RPC definitions and payload encode/decode logic.

use rvisor_infra_log::raft::NodeId;
use rvisor_protocol::{JoinRequest, LeaderTerm, LeaseTerm, WireError, WorkerId};

use crate::codec::{
    Cursor, MAX_INITIAL_VEC_CAP, put_group_id, put_join_request, put_join_response, put_locality,
    put_membership_event, put_opt_u64, put_region_status_record, put_replicas, put_rpc_error_info,
    put_str, put_u32, put_u64, put_worker_record, put_worker_status,
};
use crate::error::RpcErrorInfo;
use crate::types::{
    GroupId, JoinOutcome, Locality, MembershipEvent, RegionState, RegionStatusRecord,
    RenewLeaseOutcome, ReplicaEndpoint, WorkerRecord,
};

use super::frame::{
    MAX_MEMBERSHIP_FRAME_PAYLOAD, MEMBERSHIP_PROTOCOL_VERSION, MembershipFrameHeader,
    is_supported_membership_version,
};

/// All `"RVMB"` TCP RPC messages exchanged between membership servers and clients
/// (workers, scheduler shards, autoscaler, switches, and edges).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MembershipMessage {
    Ping,
    Pong {
        node_id: NodeId,
        is_leader: bool,
        leader_id: Option<NodeId>,
        leader_term: LeaderTerm,
        commit_index: u64,
    },
    Join {
        request: JoinRequest,
        locality: Locality,
    },
    JoinReply {
        outcome: Option<JoinOutcome>,
        error: Option<RpcErrorInfo>,
    },
    RenewLease {
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        draining: bool,
        drain_until_ms: u64,
    },
    RenewLeaseReply {
        outcome: Option<RenewLeaseOutcome>,
        error: Option<RpcErrorInfo>,
    },
    MarkDraining {
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        drain_until_ms: u64,
    },
    MarkDrainingReply {
        record: Option<WorkerRecord>,
        error: Option<RpcErrorInfo>,
    },
    MarkCloudTerminated {
        worker_id: WorkerId,
        expected_lease_term: Option<LeaseTerm>,
    },
    MarkCloudTerminatedReply {
        record: Option<WorkerRecord>,
        error: Option<RpcErrorInfo>,
    },
    MarkDrainCompleted {
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    },
    MarkDrainCompletedReply {
        record: Option<WorkerRecord>,
        error: Option<RpcErrorInfo>,
    },
    ListWorkers {
        include_departed: bool,
    },
    ListWorkersReply {
        workers: Vec<WorkerRecord>,
        error: Option<RpcErrorInfo>,
    },
    SubscribeEvents {
        send_initial_workers: bool,
    },
    SubscribeEventsAck {
        ok: bool,
        error: Option<RpcErrorInfo>,
    },
    Event(MembershipEvent),
    GetGroupReplicas {
        group_id: GroupId,
    },
    GetGroupReplicasReply {
        replicas: Option<Vec<ReplicaEndpoint>>,
        error: Option<RpcErrorInfo>,
    },
    SetGroupReplicas {
        group_id: GroupId,
        replicas: Vec<ReplicaEndpoint>,
    },
    SetGroupReplicasReply {
        raft_index: u64,
        error: Option<RpcErrorInfo>,
    },
    UpdateRegionStatus {
        region_id: String,
        state: RegionState,
        expected_epoch: Option<u64>,
        updated_at_unix_ms: u64,
        reason: String,
    },
    UpdateRegionStatusReply {
        record: Option<RegionStatusRecord>,
        error: Option<RpcErrorInfo>,
    },
    ListRegionStatuses,
    ListRegionStatusesReply {
        regions: Vec<RegionStatusRecord>,
        error: Option<RpcErrorInfo>,
    },
    MarkCordoned {
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    },
    MarkCordonedReply {
        record: Option<WorkerRecord>,
        error: Option<RpcErrorInfo>,
    },
    UncordonWorker {
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    },
    UncordonWorkerReply {
        record: Option<WorkerRecord>,
        error: Option<RpcErrorInfo>,
    },
}

impl MembershipMessage {
    pub(super) const MSG_PING: u16 = 1;
    const MSG_PONG: u16 = 2;
    const MSG_JOIN: u16 = 3;
    const MSG_JOIN_REPLY: u16 = 4;
    const MSG_RENEW_LEASE: u16 = 5;
    const MSG_RENEW_LEASE_REPLY: u16 = 6;
    const MSG_MARK_DRAINING: u16 = 7;
    const MSG_MARK_DRAINING_REPLY: u16 = 8;
    pub(super) const MSG_MARK_CLOUD_TERMINATED: u16 = 9;
    const MSG_MARK_CLOUD_TERMINATED_REPLY: u16 = 10;
    const MSG_MARK_DRAIN_COMPLETED: u16 = 11;
    const MSG_MARK_DRAIN_COMPLETED_REPLY: u16 = 12;
    const MSG_LIST_WORKERS: u16 = 13;
    const MSG_LIST_WORKERS_REPLY: u16 = 14;
    const MSG_SUBSCRIBE_EVENTS: u16 = 15;
    const MSG_SUBSCRIBE_EVENTS_ACK: u16 = 16;
    const MSG_EVENT: u16 = 17;
    const MSG_GET_GROUP_REPLICAS: u16 = 18;
    const MSG_GET_GROUP_REPLICAS_REPLY: u16 = 19;
    const MSG_SET_GROUP_REPLICAS: u16 = 20;
    const MSG_SET_GROUP_REPLICAS_REPLY: u16 = 21;
    const MSG_UPDATE_REGION_STATUS: u16 = 22;
    const MSG_UPDATE_REGION_STATUS_REPLY: u16 = 23;
    const MSG_LIST_REGION_STATUSES: u16 = 24;
    const MSG_LIST_REGION_STATUSES_REPLY: u16 = 25;
    const MSG_MARK_CORDONED: u16 = 26;
    const MSG_MARK_CORDONED_REPLY: u16 = 27;
    const MSG_UNCORDON_WORKER: u16 = 28;
    const MSG_UNCORDON_WORKER_REPLY: u16 = 29;

    /// Encode this message with a versioned [`MembershipFrameHeader`].
    pub fn encode_frame(&self, correlation_id: u64) -> Result<Vec<u8>, WireError> {
        self.encode_frame_with_version(MEMBERSHIP_PROTOCOL_VERSION, correlation_id)
    }

    pub fn encode_frame_with_version(
        &self,
        version: u16,
        correlation_id: u64,
    ) -> Result<Vec<u8>, WireError> {
        if !is_supported_membership_version(version) {
            return Err(WireError::UnsupportedVersion(version));
        }
        let mut payload = Vec::with_capacity(128);
        let msg_type = match self {
            Self::Ping => Self::MSG_PING,
            Self::Pong {
                node_id,
                is_leader,
                leader_id,
                leader_term,
                commit_index,
            } => {
                put_u64(&mut payload, *node_id);
                payload.push(u8::from(*is_leader));
                put_opt_u64(&mut payload, *leader_id);
                put_u64(&mut payload, leader_term.0);
                put_u64(&mut payload, *commit_index);
                Self::MSG_PONG
            }
            Self::Join { request, locality } => {
                put_join_request(&mut payload, request)?;
                put_locality(&mut payload, locality)?;
                Self::MSG_JOIN
            }
            Self::JoinReply { outcome, error } => {
                match outcome {
                    None => payload.push(0),
                    Some(o) => {
                        payload.push(1);
                        put_join_response(&mut payload, &o.response);
                        put_worker_record(&mut payload, &o.record)?;
                        put_u64(&mut payload, o.raft_index);
                        put_u64(&mut payload, o.leader_term.0);
                    }
                }
                put_opt_error(&mut payload, error.as_ref())?;
                Self::MSG_JOIN_REPLY
            }
            Self::RenewLease {
                worker_id,
                lease_term,
                draining,
                drain_until_ms,
            } => {
                put_u64(&mut payload, *worker_id);
                put_u64(&mut payload, lease_term.0);
                payload.push(u8::from(*draining));
                put_u64(&mut payload, *drain_until_ms);
                Self::MSG_RENEW_LEASE
            }
            Self::RenewLeaseReply { outcome, error } => {
                match outcome {
                    None => payload.push(0),
                    Some(o) => {
                        payload.push(1);
                        put_u64(&mut payload, o.worker_id);
                        put_u64(&mut payload, o.lease_term.0);
                        put_u64(&mut payload, o.lease_renewal_seq);
                        put_u64(&mut payload, o.lease_duration_ms);
                        put_u64(&mut payload, o.fence_margin_ms);
                        put_worker_status(&mut payload, o.status);
                        put_u64(&mut payload, o.raft_index);
                        put_u64(&mut payload, o.leader_term.0);
                    }
                }
                put_opt_error(&mut payload, error.as_ref())?;
                Self::MSG_RENEW_LEASE_REPLY
            }
            Self::MarkDraining {
                worker_id,
                lease_term,
                drain_until_ms,
            } => {
                put_u64(&mut payload, *worker_id);
                put_u64(&mut payload, lease_term.0);
                put_u64(&mut payload, *drain_until_ms);
                Self::MSG_MARK_DRAINING
            }
            Self::MarkDrainingReply { record, error } => {
                put_opt_worker_record(&mut payload, record.as_ref())?;
                put_opt_error(&mut payload, error.as_ref())?;
                Self::MSG_MARK_DRAINING_REPLY
            }
            Self::MarkCloudTerminated {
                worker_id,
                expected_lease_term,
            } => {
                put_u64(&mut payload, *worker_id);
                put_opt_u64(&mut payload, expected_lease_term.map(|lt| lt.0));
                Self::MSG_MARK_CLOUD_TERMINATED
            }
            Self::MarkCloudTerminatedReply { record, error } => {
                put_opt_worker_record(&mut payload, record.as_ref())?;
                put_opt_error(&mut payload, error.as_ref())?;
                Self::MSG_MARK_CLOUD_TERMINATED_REPLY
            }
            Self::MarkDrainCompleted {
                worker_id,
                lease_term,
            } => {
                put_u64(&mut payload, *worker_id);
                put_u64(&mut payload, lease_term.0);
                Self::MSG_MARK_DRAIN_COMPLETED
            }
            Self::MarkDrainCompletedReply { record, error } => {
                put_opt_worker_record(&mut payload, record.as_ref())?;
                put_opt_error(&mut payload, error.as_ref())?;
                Self::MSG_MARK_DRAIN_COMPLETED_REPLY
            }
            Self::ListWorkers { include_departed } => {
                payload.push(u8::from(*include_departed));
                Self::MSG_LIST_WORKERS
            }
            Self::ListWorkersReply { workers, error } => {
                let count = u32::try_from(workers.len())
                    .map_err(|_| WireError::InvalidField("list_workers.count"))?;
                put_u32(&mut payload, count);
                for w in workers {
                    put_worker_record(&mut payload, w)?;
                }
                put_opt_error(&mut payload, error.as_ref())?;
                Self::MSG_LIST_WORKERS_REPLY
            }
            Self::SubscribeEvents {
                send_initial_workers,
            } => {
                payload.push(u8::from(*send_initial_workers));
                Self::MSG_SUBSCRIBE_EVENTS
            }
            Self::SubscribeEventsAck { ok, error } => {
                payload.push(u8::from(*ok));
                put_opt_error(&mut payload, error.as_ref())?;
                Self::MSG_SUBSCRIBE_EVENTS_ACK
            }
            Self::Event(ev) => {
                put_membership_event(&mut payload, ev)?;
                Self::MSG_EVENT
            }
            Self::GetGroupReplicas { group_id } => {
                put_group_id(&mut payload, *group_id);
                Self::MSG_GET_GROUP_REPLICAS
            }
            Self::GetGroupReplicasReply { replicas, error } => {
                match replicas {
                    None => payload.push(0),
                    Some(reps) => {
                        payload.push(1);
                        put_replicas(&mut payload, reps)?;
                    }
                }
                put_opt_error(&mut payload, error.as_ref())?;
                Self::MSG_GET_GROUP_REPLICAS_REPLY
            }
            Self::SetGroupReplicas { group_id, replicas } => {
                put_group_id(&mut payload, *group_id);
                put_replicas(&mut payload, replicas)?;
                Self::MSG_SET_GROUP_REPLICAS
            }
            Self::SetGroupReplicasReply { raft_index, error } => {
                put_u64(&mut payload, *raft_index);
                put_opt_error(&mut payload, error.as_ref())?;
                Self::MSG_SET_GROUP_REPLICAS_REPLY
            }
            Self::UpdateRegionStatus {
                region_id,
                state,
                expected_epoch,
                updated_at_unix_ms,
                reason,
            } => {
                put_str(&mut payload, region_id, "update_region_status.region_id")?;
                payload.push(state.as_u8());
                put_opt_u64(&mut payload, *expected_epoch);
                put_u64(&mut payload, *updated_at_unix_ms);
                put_str(&mut payload, reason, "update_region_status.reason")?;
                Self::MSG_UPDATE_REGION_STATUS
            }
            Self::UpdateRegionStatusReply { record, error } => {
                put_opt_region_status_record(&mut payload, record.as_ref())?;
                put_opt_error(&mut payload, error.as_ref())?;
                Self::MSG_UPDATE_REGION_STATUS_REPLY
            }
            Self::ListRegionStatuses => Self::MSG_LIST_REGION_STATUSES,
            Self::ListRegionStatusesReply { regions, error } => {
                let count = u32::try_from(regions.len())
                    .map_err(|_| WireError::InvalidField("list_region_statuses.count"))?;
                put_u32(&mut payload, count);
                for r in regions {
                    put_region_status_record(&mut payload, r)?;
                }
                put_opt_error(&mut payload, error.as_ref())?;
                Self::MSG_LIST_REGION_STATUSES_REPLY
            }
            Self::MarkCordoned {
                worker_id,
                lease_term,
            } => {
                put_u64(&mut payload, *worker_id);
                put_u64(&mut payload, lease_term.0);
                Self::MSG_MARK_CORDONED
            }
            Self::MarkCordonedReply { record, error } => {
                put_opt_worker_record(&mut payload, record.as_ref())?;
                put_opt_error(&mut payload, error.as_ref())?;
                Self::MSG_MARK_CORDONED_REPLY
            }
            Self::UncordonWorker {
                worker_id,
                lease_term,
            } => {
                put_u64(&mut payload, *worker_id);
                put_u64(&mut payload, lease_term.0);
                Self::MSG_UNCORDON_WORKER
            }
            Self::UncordonWorkerReply { record, error } => {
                put_opt_worker_record(&mut payload, record.as_ref())?;
                put_opt_error(&mut payload, error.as_ref())?;
                Self::MSG_UNCORDON_WORKER_REPLY
            }
        };

        let payload_len =
            u32::try_from(payload.len()).map_err(|_| WireError::InvalidField("payload_len"))?;
        if payload_len > MAX_MEMBERSHIP_FRAME_PAYLOAD {
            return Err(WireError::FrameTooLarge {
                len: payload_len,
                max: MAX_MEMBERSHIP_FRAME_PAYLOAD,
            });
        }
        let header = MembershipFrameHeader {
            version,
            msg_type,
            payload_len,
            correlation_id,
        };
        let mut frame = Vec::with_capacity(MembershipFrameHeader::WIRE_LEN + payload.len());
        frame.extend_from_slice(&header.encode());
        frame.extend_from_slice(&payload);
        Ok(frame)
    }

    pub fn decode_payload(version: u16, msg_type: u16, payload: &[u8]) -> Result<Self, WireError> {
        if !is_supported_membership_version(version) {
            return Err(WireError::UnsupportedVersion(version));
        }
        let mut cur = Cursor::new(payload);
        let msg = match msg_type {
            Self::MSG_PING => Self::Ping,
            Self::MSG_PONG => Self::Pong {
                node_id: cur.get_u64()?,
                is_leader: cur.get_bool("pong.is_leader")?,
                leader_id: cur.get_opt_u64("pong.leader_id")?,
                leader_term: LeaderTerm(cur.get_u64()?),
                commit_index: cur.get_u64()?,
            },
            Self::MSG_JOIN => Self::Join {
                request: cur.get_join_request()?,
                locality: cur.get_locality()?,
            },
            Self::MSG_JOIN_REPLY => {
                let outcome = match cur.get_u8()? {
                    0 => None,
                    1 => Some(JoinOutcome {
                        response: cur.get_join_response()?,
                        record: cur.get_worker_record()?,
                        raft_index: cur.get_u64()?,
                        leader_term: LeaderTerm(cur.get_u64()?),
                    }),
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "join_reply.outcome",
                            value: u64::from(v),
                        });
                    }
                };
                let error = get_opt_error(&mut cur)?;
                Self::JoinReply { outcome, error }
            }
            Self::MSG_RENEW_LEASE => Self::RenewLease {
                worker_id: cur.get_u64()?,
                lease_term: LeaseTerm(cur.get_u64()?),
                draining: cur.get_bool("renew_lease.draining")?,
                drain_until_ms: cur.get_u64()?,
            },
            Self::MSG_RENEW_LEASE_REPLY => {
                let outcome = match cur.get_u8()? {
                    0 => None,
                    1 => Some(RenewLeaseOutcome {
                        worker_id: cur.get_u64()?,
                        lease_term: LeaseTerm(cur.get_u64()?),
                        lease_renewal_seq: cur.get_u64()?,
                        lease_duration_ms: cur.get_u64()?,
                        fence_margin_ms: cur.get_u64()?,
                        status: cur.get_worker_status()?,
                        raft_index: cur.get_u64()?,
                        leader_term: LeaderTerm(cur.get_u64()?),
                    }),
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "renew_lease_reply.outcome",
                            value: u64::from(v),
                        });
                    }
                };
                let error = get_opt_error(&mut cur)?;
                Self::RenewLeaseReply { outcome, error }
            }
            Self::MSG_MARK_DRAINING => Self::MarkDraining {
                worker_id: cur.get_u64()?,
                lease_term: LeaseTerm(cur.get_u64()?),
                drain_until_ms: cur.get_u64()?,
            },
            Self::MSG_MARK_DRAINING_REPLY => Self::MarkDrainingReply {
                record: get_opt_worker_record(&mut cur)?,
                error: get_opt_error(&mut cur)?,
            },
            Self::MSG_MARK_CLOUD_TERMINATED => Self::MarkCloudTerminated {
                worker_id: cur.get_u64()?,
                expected_lease_term: cur
                    .get_opt_u64("mark_cloud_terminated.expected_lease_term")?
                    .map(LeaseTerm),
            },
            Self::MSG_MARK_CLOUD_TERMINATED_REPLY => Self::MarkCloudTerminatedReply {
                record: get_opt_worker_record(&mut cur)?,
                error: get_opt_error(&mut cur)?,
            },
            Self::MSG_MARK_DRAIN_COMPLETED => Self::MarkDrainCompleted {
                worker_id: cur.get_u64()?,
                lease_term: LeaseTerm(cur.get_u64()?),
            },
            Self::MSG_MARK_DRAIN_COMPLETED_REPLY => Self::MarkDrainCompletedReply {
                record: get_opt_worker_record(&mut cur)?,
                error: get_opt_error(&mut cur)?,
            },
            Self::MSG_LIST_WORKERS => Self::ListWorkers {
                include_departed: cur.get_bool("list_workers.include_departed")?,
            },
            Self::MSG_LIST_WORKERS_REPLY => {
                let count = cur.get_u32()? as usize;
                let min_bytes = count.saturating_mul(64);
                if min_bytes > cur.remaining() {
                    return Err(WireError::BufferTooShort {
                        expected: min_bytes,
                        actual: cur.remaining(),
                    });
                }
                let mut workers = Vec::with_capacity(count.min(MAX_INITIAL_VEC_CAP));
                for _ in 0..count {
                    workers.push(cur.get_worker_record()?);
                }
                let error = get_opt_error(&mut cur)?;
                Self::ListWorkersReply { workers, error }
            }
            Self::MSG_SUBSCRIBE_EVENTS => Self::SubscribeEvents {
                send_initial_workers: cur.get_bool("subscribe_events.send_initial_workers")?,
            },
            Self::MSG_SUBSCRIBE_EVENTS_ACK => Self::SubscribeEventsAck {
                ok: cur.get_bool("subscribe_events_ack.ok")?,
                error: get_opt_error(&mut cur)?,
            },
            Self::MSG_EVENT => Self::Event(cur.get_membership_event()?),
            Self::MSG_GET_GROUP_REPLICAS => Self::GetGroupReplicas {
                group_id: cur.get_group_id()?,
            },
            Self::MSG_GET_GROUP_REPLICAS_REPLY => {
                let replicas = match cur.get_u8()? {
                    0 => None,
                    1 => Some(cur.get_replicas()?),
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "get_group_replicas_reply.replicas",
                            value: u64::from(v),
                        });
                    }
                };
                let error = get_opt_error(&mut cur)?;
                Self::GetGroupReplicasReply { replicas, error }
            }
            Self::MSG_SET_GROUP_REPLICAS => Self::SetGroupReplicas {
                group_id: cur.get_group_id()?,
                replicas: cur.get_replicas()?,
            },
            Self::MSG_SET_GROUP_REPLICAS_REPLY => Self::SetGroupReplicasReply {
                raft_index: cur.get_u64()?,
                error: get_opt_error(&mut cur)?,
            },
            Self::MSG_UPDATE_REGION_STATUS => Self::UpdateRegionStatus {
                region_id: cur.get_str("update_region_status.region_id")?,
                state: RegionState::from_u8(cur.get_u8()?)?,
                expected_epoch: cur.get_opt_u64("update_region_status.expected_epoch")?,
                updated_at_unix_ms: cur.get_u64()?,
                reason: cur.get_str("update_region_status.reason")?,
            },
            Self::MSG_UPDATE_REGION_STATUS_REPLY => Self::UpdateRegionStatusReply {
                record: get_opt_region_status_record(&mut cur)?,
                error: get_opt_error(&mut cur)?,
            },
            Self::MSG_LIST_REGION_STATUSES => Self::ListRegionStatuses,
            Self::MSG_LIST_REGION_STATUSES_REPLY => {
                let count = cur.get_u32()? as usize;
                let min_bytes = count.saturating_mul(21);
                if min_bytes > cur.remaining() {
                    return Err(WireError::BufferTooShort {
                        expected: min_bytes,
                        actual: cur.remaining(),
                    });
                }
                let mut regions = Vec::with_capacity(count.min(MAX_INITIAL_VEC_CAP));
                for _ in 0..count {
                    regions.push(cur.get_region_status_record()?);
                }
                let error = get_opt_error(&mut cur)?;
                Self::ListRegionStatusesReply { regions, error }
            }
            Self::MSG_MARK_CORDONED => Self::MarkCordoned {
                worker_id: cur.get_u64()?,
                lease_term: LeaseTerm(cur.get_u64()?),
            },
            Self::MSG_MARK_CORDONED_REPLY => Self::MarkCordonedReply {
                record: get_opt_worker_record(&mut cur)?,
                error: get_opt_error(&mut cur)?,
            },
            Self::MSG_UNCORDON_WORKER => Self::UncordonWorker {
                worker_id: cur.get_u64()?,
                lease_term: LeaseTerm(cur.get_u64()?),
            },
            Self::MSG_UNCORDON_WORKER_REPLY => Self::UncordonWorkerReply {
                record: get_opt_worker_record(&mut cur)?,
                error: get_opt_error(&mut cur)?,
            },
            other => {
                return Err(WireError::InvalidDiscriminant {
                    field: "membership.msg_type",
                    value: u64::from(other),
                });
            }
        };
        cur.ensure_empty()?;
        Ok(msg)
    }
}

fn put_opt_error(out: &mut Vec<u8>, err: Option<&RpcErrorInfo>) -> Result<(), WireError> {
    match err {
        None => {
            out.push(0);
            Ok(())
        }
        Some(e) => {
            out.push(1);
            put_rpc_error_info(out, e)
        }
    }
}

fn get_opt_error(cur: &mut Cursor<'_>) -> Result<Option<RpcErrorInfo>, WireError> {
    match cur.get_u8()? {
        0 => Ok(None),
        1 => Ok(Some(cur.get_rpc_error_info()?)),
        v => Err(WireError::InvalidDiscriminant {
            field: "membership_reply.error",
            value: u64::from(v),
        }),
    }
}

fn put_opt_worker_record(out: &mut Vec<u8>, rec: Option<&WorkerRecord>) -> Result<(), WireError> {
    match rec {
        None => {
            out.push(0);
            Ok(())
        }
        Some(r) => {
            out.push(1);
            put_worker_record(out, r)
        }
    }
}

fn get_opt_worker_record(cur: &mut Cursor<'_>) -> Result<Option<WorkerRecord>, WireError> {
    match cur.get_u8()? {
        0 => Ok(None),
        1 => Ok(Some(cur.get_worker_record()?)),
        v => Err(WireError::InvalidDiscriminant {
            field: "membership_reply.worker_record",
            value: u64::from(v),
        }),
    }
}

fn put_opt_region_status_record(
    out: &mut Vec<u8>,
    rec: Option<&RegionStatusRecord>,
) -> Result<(), WireError> {
    match rec {
        None => {
            out.push(0);
            Ok(())
        }
        Some(r) => {
            out.push(1);
            put_region_status_record(out, r)
        }
    }
}

fn get_opt_region_status_record(
    cur: &mut Cursor<'_>,
) -> Result<Option<RegionStatusRecord>, WireError> {
    match cur.get_u8()? {
        0 => Ok(None),
        1 => Ok(Some(cur.get_region_status_record()?)),
        v => Err(WireError::InvalidDiscriminant {
            field: "membership_reply.region_status_record",
            value: u64::from(v),
        }),
    }
}
