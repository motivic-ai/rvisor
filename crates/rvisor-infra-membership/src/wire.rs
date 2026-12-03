//! Stream-safe binary wire framing (`"RVMB"`, v2) for `rvisor-infra-membership`
//! TCP RPC servers and clients.
//!
//! Enforces [`MAX_MEMBERSHIP_FRAME_PAYLOAD`] (16 MiB) on both encode and decode
//! and caps initial streaming read allocations at 64 KiB (`Read::take`) so
//! spoofed or truncated frame headers can never cause upfront OOM allocations.

use std::collections::HashMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::NodeId;
use rvisor_infra_svid::{MtlsClientStream, MtlsServerStream};
use rvisor_protocol::{JoinRequest, LeaderTerm, LeaseTerm, WireError, WorkerId};

use crate::codec::{
    Cursor, MAX_INITIAL_VEC_CAP, put_group_id, put_join_request, put_join_response, put_locality,
    put_membership_event, put_opt_u64, put_region_status_record, put_replicas, put_rpc_error_info,
    put_str, put_trailing_gpu_classes, put_trailing_opt_lease_term, put_u32, put_u64,
    put_worker_gpu_classes_table, put_worker_record, put_worker_status,
};
use crate::error::{MembershipError, RpcErrorInfo};
use crate::types::{
    GroupId, JoinOutcome, Locality, MembershipEvent, RegionState, RegionStatusRecord,
    RenewLeaseOutcome, ReplicaEndpoint, WorkerRecord,
};

/// 4-byte frame magic identifying membership RPC frames (`"RVMB"`).
pub const MEMBERSHIP_FRAME_MAGIC: [u8; 4] = *b"RVMB";

/// Current `"RVMB"` wire protocol version.
///
/// Version 2 carries `JoinRequest::tunnel_addr` and `WorkerRecord::tunnel_addr`; version 1 is refused.
pub const MEMBERSHIP_PROTOCOL_VERSION: u16 = 2;

/// Oldest `"RVMB"` wire protocol version accepted by this build.
pub const MIN_SUPPORTED_MEMBERSHIP_PROTOCOL_VERSION: u16 = 2;

/// Maximum permitted `"RVMB"` frame payload length (16 MiB).
pub const MAX_MEMBERSHIP_FRAME_PAYLOAD: u32 = 16 * 1024 * 1024;

/// Fixed 20-byte header preceding every `"RVMB"` frame.
pub const MEMBERSHIP_FRAME_HEADER_LEN: usize = 20;

/// Cap on upfront allocation when reading a frame payload off a stream.
const INITIAL_READ_CAP: usize = 64 * 1024;

/// Maximum socket read slice while polling for `stop` or enforcing a monotonic deadline.
const DEADLINE_POLL_SLICE: Duration = Duration::from_millis(50);

/// Chunk size used when streaming payloads under a per-frame deadline.
const STREAM_SCRATCH_LEN: usize = 16 * 1024;

/// Returns `true` if `version` is within the supported `"RVMB"` version window.
pub const fn is_supported_membership_version(version: u16) -> bool {
    version >= MIN_SUPPORTED_MEMBERSHIP_PROTOCOL_VERSION && version <= MEMBERSHIP_PROTOCOL_VERSION
}

/// Fixed 20-byte binary header preceding every [`MembershipMessage`].
///
/// Layout (little-endian):
/// - `0..4`: `MEMBERSHIP_FRAME_MAGIC` (`b"RVMB"`)
/// - `4..6`: `version: u16`
/// - `6..8`: `msg_type: u16`
/// - `8..12`: `payload_len: u32`
/// - `12..20`: `correlation_id: u64`
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MembershipFrameHeader {
    pub version: u16,
    pub msg_type: u16,
    pub payload_len: u32,
    pub correlation_id: u64,
}

impl MembershipFrameHeader {
    pub const WIRE_LEN: usize = MEMBERSHIP_FRAME_HEADER_LEN;

    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&MEMBERSHIP_FRAME_MAGIC);
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.msg_type.to_le_bytes());
        out[8..12].copy_from_slice(&self.payload_len.to_le_bytes());
        out[12..20].copy_from_slice(&self.correlation_id.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(WireError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: bytes.len(),
            });
        }
        let magic: [u8; 4] = bytes[0..4].try_into().unwrap();
        let rest: [u8; 16] = bytes[4..20].try_into().unwrap();
        Self::decode_after_magic(magic, &rest)
    }

    pub fn decode_after_magic(magic: [u8; 4], rest: &[u8; 16]) -> Result<Self, WireError> {
        if magic != MEMBERSHIP_FRAME_MAGIC {
            return Err(WireError::InvalidMagic(magic));
        }
        let version = u16::from_le_bytes(rest[0..2].try_into().unwrap());
        if !is_supported_membership_version(version) {
            return Err(WireError::UnsupportedVersion(version));
        }
        let msg_type = u16::from_le_bytes(rest[2..4].try_into().unwrap());
        let payload_len = u32::from_le_bytes(rest[4..8].try_into().unwrap());
        if payload_len > MAX_MEMBERSHIP_FRAME_PAYLOAD {
            return Err(WireError::FrameTooLarge {
                len: payload_len,
                max: MAX_MEMBERSHIP_FRAME_PAYLOAD,
            });
        }
        let correlation_id = u64::from_le_bytes(rest[8..16].try_into().unwrap());
        Ok(Self {
            version,
            msg_type,
            payload_len,
            correlation_id,
        })
    }
}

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
    const MSG_PING: u16 = 1;
    const MSG_PONG: u16 = 2;
    const MSG_JOIN: u16 = 3;
    const MSG_JOIN_REPLY: u16 = 4;
    const MSG_RENEW_LEASE: u16 = 5;
    const MSG_RENEW_LEASE_REPLY: u16 = 6;
    const MSG_MARK_DRAINING: u16 = 7;
    const MSG_MARK_DRAINING_REPLY: u16 = 8;
    const MSG_MARK_CLOUD_TERMINATED: u16 = 9;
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
                put_trailing_gpu_classes(&mut payload, &request.probe.gpu_classes)?;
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
                if let Some(o) = outcome {
                    put_trailing_gpu_classes(&mut payload, &o.record.probe.gpu_classes)?;
                }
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
                if let Some(r) = record {
                    put_trailing_gpu_classes(&mut payload, &r.probe.gpu_classes)?;
                }
                Self::MSG_MARK_DRAINING_REPLY
            }
            Self::MarkCloudTerminated {
                worker_id,
                expected_lease_term,
            } => {
                put_u64(&mut payload, *worker_id);
                put_trailing_opt_lease_term(&mut payload, *expected_lease_term);
                Self::MSG_MARK_CLOUD_TERMINATED
            }
            Self::MarkCloudTerminatedReply { record, error } => {
                put_opt_worker_record(&mut payload, record.as_ref())?;
                put_opt_error(&mut payload, error.as_ref())?;
                if let Some(r) = record {
                    put_trailing_gpu_classes(&mut payload, &r.probe.gpu_classes)?;
                }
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
                if let Some(r) = record {
                    put_trailing_gpu_classes(&mut payload, &r.probe.gpu_classes)?;
                }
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
                put_worker_gpu_classes_table(&mut payload, workers.iter())?;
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
                if let Some(r) = record {
                    put_trailing_gpu_classes(&mut payload, &r.probe.gpu_classes)?;
                }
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
                if let Some(r) = record {
                    put_trailing_gpu_classes(&mut payload, &r.probe.gpu_classes)?;
                }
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
            Self::MSG_JOIN => {
                let mut request = cur.get_join_request()?;
                let locality = cur.get_locality()?;
                request.probe.gpu_classes = cur.get_trailing_gpu_classes()?;
                Self::Join { request, locality }
            }
            Self::MSG_JOIN_REPLY => {
                let mut outcome = match cur.get_u8()? {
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
                if let Some(ref mut o) = outcome {
                    o.record.probe.gpu_classes = cur.get_trailing_gpu_classes()?;
                }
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
            Self::MSG_MARK_DRAINING_REPLY => {
                let mut record = get_opt_worker_record(&mut cur)?;
                let error = get_opt_error(&mut cur)?;
                if let Some(ref mut r) = record {
                    r.probe.gpu_classes = cur.get_trailing_gpu_classes()?;
                }
                Self::MarkDrainingReply { record, error }
            }
            Self::MSG_MARK_CLOUD_TERMINATED => Self::MarkCloudTerminated {
                worker_id: cur.get_u64()?,
                expected_lease_term: cur
                    .get_trailing_opt_lease_term("mark_cloud_terminated.expected_lease_term")?,
            },
            Self::MSG_MARK_CLOUD_TERMINATED_REPLY => {
                let mut record = get_opt_worker_record(&mut cur)?;
                let error = get_opt_error(&mut cur)?;
                if let Some(ref mut r) = record {
                    r.probe.gpu_classes = cur.get_trailing_gpu_classes()?;
                }
                Self::MarkCloudTerminatedReply { record, error }
            }
            Self::MSG_MARK_DRAIN_COMPLETED => Self::MarkDrainCompleted {
                worker_id: cur.get_u64()?,
                lease_term: LeaseTerm(cur.get_u64()?),
            },
            Self::MSG_MARK_DRAIN_COMPLETED_REPLY => {
                let mut record = get_opt_worker_record(&mut cur)?;
                let error = get_opt_error(&mut cur)?;
                if let Some(ref mut r) = record {
                    r.probe.gpu_classes = cur.get_trailing_gpu_classes()?;
                }
                Self::MarkDrainCompletedReply { record, error }
            }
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
                let gpu_entries = cur.get_trailing_worker_gpu_classes_table()?;
                if !gpu_entries.is_empty() {
                    let index_by_id: HashMap<WorkerId, usize> = workers
                        .iter()
                        .enumerate()
                        .map(|(i, w)| (w.worker_id, i))
                        .collect();
                    for (wid, classes) in gpu_entries {
                        if let Some(&idx) = index_by_id.get(&wid) {
                            workers[idx].probe.gpu_classes = classes;
                        }
                    }
                }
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
            Self::MSG_MARK_CORDONED_REPLY => {
                let mut record = get_opt_worker_record(&mut cur)?;
                let error = get_opt_error(&mut cur)?;
                if let Some(ref mut r) = record {
                    r.probe.gpu_classes = cur.get_trailing_gpu_classes()?;
                }
                Self::MarkCordonedReply { record, error }
            }
            Self::MSG_UNCORDON_WORKER => Self::UncordonWorker {
                worker_id: cur.get_u64()?,
                lease_term: LeaseTerm(cur.get_u64()?),
            },
            Self::MSG_UNCORDON_WORKER_REPLY => {
                let mut record = get_opt_worker_record(&mut cur)?;
                let error = get_opt_error(&mut cur)?;
                if let Some(ref mut r) = record {
                    r.probe.gpu_classes = cur.get_trailing_gpu_classes()?;
                }
                Self::UncordonWorkerReply { record, error }
            }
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

/// Write a framed `"RVMB"` [`MembershipMessage`] to `writer`.
pub fn write_membership_frame<W: Write>(
    writer: &mut W,
    correlation_id: u64,
    msg: &MembershipMessage,
) -> Result<(), MembershipError> {
    let bytes = msg.encode_frame(correlation_id)?;
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}

/// Stream-safely read one framed `"RVMB"` [`MembershipMessage`] from `reader`.
///
/// Validates header magic, version, and [`MAX_MEMBERSHIP_FRAME_PAYLOAD`] BEFORE
/// allocating, caps initial buffer allocation at 64 KiB, and reads via
/// `reader.take(payload_len)` so spoofed headers never trigger upfront OOM.
pub fn read_membership_frame<R: Read>(
    reader: &mut R,
) -> Result<(MembershipFrameHeader, MembershipMessage), MembershipError> {
    let mut hdr_buf = [0u8; MEMBERSHIP_FRAME_HEADER_LEN];
    reader.read_exact(&mut hdr_buf)?;
    let header = MembershipFrameHeader::decode(&hdr_buf)?;
    read_membership_payload(reader, header)
}

/// Read the payload for an already-decoded [`MembershipFrameHeader`] stream-safely.
pub fn read_membership_payload<R: Read>(
    reader: &mut R,
    header: MembershipFrameHeader,
) -> Result<(MembershipFrameHeader, MembershipMessage), MembershipError> {
    if header.payload_len > MAX_MEMBERSHIP_FRAME_PAYLOAD {
        return Err(MembershipError::FrameTooLarge {
            len: header.payload_len,
            max: MAX_MEMBERSHIP_FRAME_PAYLOAD,
        });
    }
    let payload_len = header.payload_len as usize;
    let mut payload = Vec::with_capacity(payload_len.min(INITIAL_READ_CAP));
    let mut limited = reader.take(payload_len as u64);
    let n = limited.read_to_end(&mut payload)?;
    if n < payload_len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("truncated RVMB payload: expected {payload_len} bytes, got {n}"),
        )
        .into());
    }
    let msg = MembershipMessage::decode_payload(header.version, header.msg_type, &payload)?;
    Ok((header, msg))
}

/// Internal transport stream supporting both plaintext TCP and mTLS 1.3 streams.
pub(crate) enum MembershipIo {
    Plain(TcpStream),
    MtlsServer(Box<MtlsServerStream>),
    MtlsClient(Box<MtlsClientStream>),
}

impl MembershipIo {
    pub(crate) fn tcp_ref(&self) -> &TcpStream {
        match self {
            Self::Plain(s) => s,
            Self::MtlsServer(s) => s.get_ref(),
            Self::MtlsClient(s) => s.get_ref(),
        }
    }

    pub(crate) fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        self.tcp_ref().set_read_timeout(dur)
    }

    pub(crate) fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        self.tcp_ref().set_write_timeout(dur)
    }

    pub(crate) fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        self.tcp_ref().set_nodelay(nodelay)
    }

    pub(crate) fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.tcp_ref().shutdown(how)
    }
}

impl Read for MembershipIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::MtlsServer(s) => s.read(buf),
            Self::MtlsClient(s) => s.read(buf),
        }
    }
}

impl Write for MembershipIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::MtlsServer(s) => s.write(buf),
            Self::MtlsClient(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::MtlsServer(s) => s.flush(),
            Self::MtlsClient(s) => s.flush(),
        }
    }
}

/// Error returned by [`read_tcp_frame_with_deadlines`], separating a clean
/// pre-frame idle timeout (byte 0 never arrived; TCP stream still synchronized)
/// from fatal mid-frame timeouts/errors that desynchronize the stream.
pub(crate) enum TcpFrameReadError {
    /// `idle_timeout` expired before byte 0 of the next frame arrived.
    IdleTimeout,
    /// Shutdown signal (`stop`) observed before byte 0 arrived.
    Stopped,
    /// Mid-frame timeout (total `frame_timeout` exceeded), EOF, I/O error,
    /// or wire framing error; caller MUST disconnect/poison the stream.
    Fatal(MembershipError),
}

/// Read one `"RVMB"` frame from a blocking [`MembershipIo`] stream with:
/// - optional `idle_timeout` waiting for byte 0 of the header, and
/// - a strict total monotonic `frame_timeout` once byte 0 arrives (covering
///   remaining header bytes and the full payload) so 1-byte-per-tick slowloris
///   attacks cannot hold connections open indefinitely.
pub(crate) fn read_tcp_frame_with_deadlines(
    stream: &mut MembershipIo,
    idle_timeout: Option<Duration>,
    frame_timeout: Duration,
    stop: Option<&AtomicBool>,
) -> Result<(MembershipFrameHeader, MembershipMessage), TcpFrameReadError> {
    let mut hdr_buf = [0u8; MEMBERSHIP_FRAME_HEADER_LEN];

    // Phase A: wait for byte 0 under `idle_timeout` (stream remains synchronized on timeout).
    let idle_deadline = idle_timeout.and_then(|d| Instant::now().checked_add(d));
    loop {
        if stop.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Err(TcpFrameReadError::Stopped);
        }
        let read_to = match idle_deadline {
            Some(dl) => {
                let rem = dl.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(TcpFrameReadError::IdleTimeout);
                }
                let slice = if stop.is_some() {
                    rem.min(DEADLINE_POLL_SLICE)
                } else {
                    rem
                };
                Some(slice.max(Duration::from_millis(1)))
            }
            None => stop.map(|_| DEADLINE_POLL_SLICE),
        };
        stream
            .set_read_timeout(read_to)
            .map_err(|e| TcpFrameReadError::Fatal(e.into()))?;

        match stream.read(&mut hdr_buf[0..1]) {
            Ok(0) => {
                return Err(TcpFrameReadError::Fatal(
                    io::Error::new(ErrorKind::UnexpectedEof, "peer closed RVMB stream").into(),
                ));
            }
            Ok(_) => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(e) => return Err(TcpFrameReadError::Fatal(e.into())),
        }
    }

    // Phase B: first byte arrived -> enforce one hard monotonic `frame_timeout` across
    // the remaining 19 header bytes AND the entire payload!
    let frame_deadline = Instant::now().checked_add(frame_timeout);
    read_exact_deadline(stream, &mut hdr_buf[1..], frame_deadline, stop)?;

    let header = MembershipFrameHeader::decode(&hdr_buf)
        .map_err(|e| TcpFrameReadError::Fatal(MembershipError::from(e)))?;

    let payload_len = header.payload_len as usize;
    let mut payload = Vec::with_capacity(payload_len.min(INITIAL_READ_CAP));
    let mut scratch = [0u8; STREAM_SCRATCH_LEN];
    while payload.len() < payload_len {
        if stop.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Err(TcpFrameReadError::Fatal(MembershipError::Stopped));
        }
        let read_to = remaining_frame_slice(frame_deadline, stop)?;
        stream
            .set_read_timeout(read_to)
            .map_err(|e| TcpFrameReadError::Fatal(e.into()))?;
        let want = (payload_len - payload.len()).min(scratch.len());
        match stream.read(&mut scratch[..want]) {
            Ok(0) => {
                return Err(TcpFrameReadError::Fatal(
                    io::Error::new(
                        ErrorKind::UnexpectedEof,
                        format!(
                            "truncated RVMB payload: expected {payload_len} bytes, got {}",
                            payload.len()
                        ),
                    )
                    .into(),
                ));
            }
            Ok(n) => payload.extend_from_slice(&scratch[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(e) => return Err(TcpFrameReadError::Fatal(e.into())),
        }
    }

    let msg = MembershipMessage::decode_payload(header.version, header.msg_type, &payload)
        .map_err(|e| TcpFrameReadError::Fatal(MembershipError::from(e)))?;
    Ok((header, msg))
}

fn remaining_frame_slice(
    frame_deadline: Option<Instant>,
    stop: Option<&AtomicBool>,
) -> Result<Option<Duration>, TcpFrameReadError> {
    match frame_deadline {
        Some(dl) => {
            let rem = dl.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(TcpFrameReadError::Fatal(MembershipError::Timeout));
            }
            let slice = if stop.is_some() {
                rem.min(DEADLINE_POLL_SLICE)
            } else {
                rem
            };
            Ok(Some(slice.max(Duration::from_millis(1))))
        }
        None => Ok(stop.map(|_| DEADLINE_POLL_SLICE)),
    }
}

fn read_exact_deadline(
    stream: &mut MembershipIo,
    buf: &mut [u8],
    frame_deadline: Option<Instant>,
    stop: Option<&AtomicBool>,
) -> Result<(), TcpFrameReadError> {
    let mut offset = 0usize;
    while offset < buf.len() {
        if stop.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Err(TcpFrameReadError::Fatal(MembershipError::Stopped));
        }
        let read_to = remaining_frame_slice(frame_deadline, stop)?;
        stream
            .set_read_timeout(read_to)
            .map_err(|e| TcpFrameReadError::Fatal(e.into()))?;
        match stream.read(&mut buf[offset..]) {
            Ok(0) => {
                return Err(TcpFrameReadError::Fatal(
                    io::Error::new(ErrorKind::UnexpectedEof, "truncated RVMB header").into(),
                ));
            }
            Ok(n) => offset += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(e) => return Err(TcpFrameReadError::Fatal(e.into())),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::RpcErrorCode;
    use crate::types::{DepartureReason, ReplicaRole, WorkerStatus};
    use rvisor_protocol::{HostArch, HostProbe};

    fn sample_record() -> WorkerRecord {
        WorkerRecord {
            worker_id: 7,
            identity: "i-abc123".into(),
            listen_addr: "10.0.0.7:9100".into(),
            tunnel_addr: "10.0.0.7:45000".into(),
            probe: HostProbe {
                arch: HostArch::X86_64,
                cpu_feature_fingerprint: [0x33; 32],
                total_memory_mib: 32_768,
                total_cpu_millis: 8_000,
                has_kvm: true,
                vivid: false,
                vivid_partial_restore: false,
                reclaimable: true,
                reclaim_notice_ms: 120_000,
                gpu_count: 0,
                kernel_major: 6,
                kernel_minor: 18,
                page_size_bytes: 4096,
                user_va_bits: 47,
                warden_build_digest: [0x44; 32],
                gpu_classes: Vec::new(),
            },
            locality: Locality::new("us-east-1", "us-east-1c", "vpc-42"),
            lease_term: LeaseTerm(9),
            lease_renewal_seq: 4,
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x55; 32],
            telemetry_interval_ms: 5_000,
            status: WorkerStatus::Draining {
                drain_until_ms: 95_000,
            },
        }
    }

    #[test]
    fn roundtrip_all_rvmb_messages() {
        let rec = sample_record();
        let join_req = JoinRequest {
            min_protocol_version: 1,
            max_protocol_version: 1,
            identity: rec.identity.clone(),
            listen_addr: rec.listen_addr.clone(),
            tunnel_addr: rec.tunnel_addr.clone(),
            probe: rec.probe.clone(),
        };
        let gid = GroupId::log_shard(3);
        let reps = vec![ReplicaEndpoint {
            node_id: 1,
            raft_addr: "10.0.0.1:7000".into(),
            client_addr: "10.0.0.1:7001".into(),
            region_id: "us-east-1".into(),
            az_id: "us-east-1a".into(),
            role: ReplicaRole::Voter,
        }];
        let err = RpcErrorInfo {
            code: RpcErrorCode::NotLeader,
            leader_hint: Some(2),
            message: "try node 2".into(),
        };
        let region_rec = RegionStatusRecord {
            region_id: "us-east-1".into(),
            state: RegionState::Blackout,
            epoch: 3,
            updated_at_unix_ms: 1_700_000_000_000,
            reason: "regional blackout detected".into(),
        };
        let region_ev_initial = crate::types::RegionStatusEvent {
            region_id: "us-east-1".into(),
            previous_state: None,
            state: RegionState::Healthy,
            epoch: 1,
            updated_at_unix_ms: 1_700_000_000_000,
            reason: "boot".into(),
        };
        let region_ev_transition = crate::types::RegionStatusEvent {
            region_id: "us-east-1".into(),
            previous_state: Some(RegionState::Blackout),
            state: RegionState::Recovering,
            epoch: 4,
            updated_at_unix_ms: 1_700_000_010_000,
            reason: "probes green".into(),
        };

        let samples = vec![
            MembershipMessage::Ping,
            MembershipMessage::Pong {
                node_id: 1,
                is_leader: true,
                leader_id: Some(1),
                leader_term: LeaderTerm(4),
                commit_index: 99,
            },
            MembershipMessage::Join {
                request: join_req,
                locality: rec.locality.clone(),
            },
            MembershipMessage::JoinReply {
                outcome: Some(JoinOutcome {
                    response: rec.to_join_response(1),
                    record: rec.clone(),
                    raft_index: 12,
                    leader_term: LeaderTerm(2),
                }),
                error: None,
            },
            MembershipMessage::RenewLease {
                worker_id: 7,
                lease_term: LeaseTerm(9),
                draining: true,
                drain_until_ms: 60_000,
            },
            MembershipMessage::RenewLeaseReply {
                outcome: Some(RenewLeaseOutcome {
                    worker_id: 7,
                    lease_term: LeaseTerm(9),
                    lease_renewal_seq: 5,
                    lease_duration_ms: 30_000,
                    fence_margin_ms: 5_000,
                    status: WorkerStatus::Draining {
                        drain_until_ms: 60_000,
                    },
                    raft_index: 13,
                    leader_term: LeaderTerm(2),
                }),
                error: None,
            },
            MembershipMessage::MarkDraining {
                worker_id: 7,
                lease_term: LeaseTerm(9),
                drain_until_ms: 45_000,
            },
            MembershipMessage::MarkDrainingReply {
                record: Some(rec.clone()),
                error: None,
            },
            MembershipMessage::MarkCloudTerminated {
                worker_id: 7,
                expected_lease_term: None,
            },
            MembershipMessage::MarkCloudTerminated {
                worker_id: 7,
                expected_lease_term: Some(LeaseTerm(9)),
            },
            MembershipMessage::MarkCloudTerminatedReply {
                record: None,
                error: Some(err.clone()),
            },
            MembershipMessage::MarkDrainCompleted {
                worker_id: 7,
                lease_term: LeaseTerm(9),
            },
            MembershipMessage::MarkDrainCompletedReply {
                record: Some(rec.clone()),
                error: None,
            },
            MembershipMessage::ListWorkers {
                include_departed: true,
            },
            MembershipMessage::ListWorkersReply {
                workers: vec![rec.clone()],
                error: None,
            },
            MembershipMessage::SubscribeEvents {
                send_initial_workers: false,
            },
            MembershipMessage::SubscribeEventsAck {
                ok: true,
                error: None,
            },
            MembershipMessage::Event(MembershipEvent::WorkerJoined(rec)),
            MembershipMessage::Event(MembershipEvent::WorkerDraining {
                worker_id: 7,
                lease_term: LeaseTerm(9),
                drain_until_ms: 45_000,
            }),
            MembershipMessage::Event(MembershipEvent::WorkerDeparted {
                worker_id: 7,
                lease_term: LeaseTerm(9),
                reason: DepartureReason::CloudTerminated,
            }),
            MembershipMessage::Event(MembershipEvent::GroupReplicasUpdated {
                group_id: gid,
                replicas: reps.clone(),
            }),
            MembershipMessage::Event(MembershipEvent::RegionStatusChanged(region_ev_initial)),
            MembershipMessage::Event(MembershipEvent::RegionStatusChanged(region_ev_transition)),
            MembershipMessage::GetGroupReplicas { group_id: gid },
            MembershipMessage::GetGroupReplicasReply {
                replicas: Some(reps.clone()),
                error: None,
            },
            MembershipMessage::SetGroupReplicas {
                group_id: gid,
                replicas: reps,
            },
            MembershipMessage::SetGroupReplicasReply {
                raft_index: 25,
                error: Some(err.clone()),
            },
            MembershipMessage::UpdateRegionStatus {
                region_id: "us-east-1".into(),
                state: RegionState::Blackout,
                expected_epoch: Some(2),
                updated_at_unix_ms: 1_700_000_000_000,
                reason: "regional blackout detected".into(),
            },
            MembershipMessage::UpdateRegionStatus {
                region_id: "eu-west-1".into(),
                state: RegionState::Healthy,
                expected_epoch: None,
                updated_at_unix_ms: 1_700_000_000_001,
                reason: String::new(),
            },
            MembershipMessage::UpdateRegionStatusReply {
                record: Some(region_rec.clone()),
                error: None,
            },
            MembershipMessage::UpdateRegionStatusReply {
                record: None,
                error: Some(RpcErrorInfo {
                    code: RpcErrorCode::RegionEpochConflict,
                    leader_hint: None,
                    message: "epoch mismatch".into(),
                }),
            },
            MembershipMessage::UpdateRegionStatusReply {
                record: None,
                error: Some(RpcErrorInfo {
                    code: RpcErrorCode::InvalidRegionTransition,
                    leader_hint: None,
                    message: "blackout -> healthy disallowed".into(),
                }),
            },
            MembershipMessage::ListRegionStatuses,
            MembershipMessage::ListRegionStatusesReply {
                regions: vec![region_rec],
                error: None,
            },
            MembershipMessage::ListRegionStatusesReply {
                regions: Vec::new(),
                error: Some(err),
            },
        ];

        for (i, msg) in samples.iter().enumerate() {
            let cid = (i as u64) + 100;
            let mut buf = Vec::new();
            write_membership_frame(&mut buf, cid, msg).unwrap();
            let mut slice = buf.as_slice();
            let (hdr, decoded) = read_membership_frame(&mut slice).unwrap();
            assert_eq!(hdr.correlation_id, cid);
            assert_eq!(decoded, *msg);
            assert!(slice.is_empty());
        }
    }

    #[test]
    fn spoofed_large_headers_never_allocate_and_reject_cleanly() {
        // 1. Header claiming u32::MAX (> MAX_MEMBERSHIP_FRAME_PAYLOAD) rejected before allocation.
        let mut oversized = [0u8; MEMBERSHIP_FRAME_HEADER_LEN];
        oversized[0..4].copy_from_slice(&MEMBERSHIP_FRAME_MAGIC);
        oversized[4..6].copy_from_slice(&MEMBERSHIP_PROTOCOL_VERSION.to_le_bytes());
        oversized[6..8].copy_from_slice(&1u16.to_le_bytes());
        oversized[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut r1 = oversized.as_slice();
        assert!(matches!(
            read_membership_frame(&mut r1),
            Err(MembershipError::FrameTooLarge {
                len: u32::MAX,
                max: MAX_MEMBERSHIP_FRAME_PAYLOAD
            })
        ));

        // 2. Header claiming 15 MiB (< cap) over a truncated 10-byte stream fails with UnexpectedEof
        //    without allocating 15 MiB upfront.
        let mut truncated = Vec::new();
        let hdr = MembershipFrameHeader {
            version: MEMBERSHIP_PROTOCOL_VERSION,
            msg_type: 1,
            payload_len: 15 * 1024 * 1024,
            correlation_id: 7,
        };
        truncated.extend_from_slice(&hdr.encode());
        truncated.extend_from_slice(&[0u8; 10]);
        let mut r2 = truncated.as_slice();
        match read_membership_frame(&mut r2) {
            Err(MembershipError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof),
            other => panic!("expected UnexpectedEof, got {other:?}"),
        }

        // 3. Invalid magic rejected cleanly.
        let mut bad_magic = oversized;
        bad_magic[0..4].copy_from_slice(b"NOPE");
        bad_magic[8..12].copy_from_slice(&0u32.to_le_bytes());
        let mut r3 = bad_magic.as_slice();
        assert!(matches!(
            read_membership_frame(&mut r3),
            Err(MembershipError::Wire(WireError::InvalidMagic(_)))
        ));

        // 4. Direct call to `read_membership_payload` with manually constructed oversized header
        //    also enforces MAX_MEMBERSHIP_FRAME_PAYLOAD before allocating.
        let manual_hdr = MembershipFrameHeader {
            version: MEMBERSHIP_PROTOCOL_VERSION,
            msg_type: 1,
            payload_len: MAX_MEMBERSHIP_FRAME_PAYLOAD + 1,
            correlation_id: 1,
        };
        let mut empty: &[u8] = &[];
        assert!(matches!(
            read_membership_payload(&mut empty, manual_hdr),
            Err(MembershipError::FrameTooLarge {
                len,
                max: MAX_MEMBERSHIP_FRAME_PAYLOAD
            }) if len == MAX_MEMBERSHIP_FRAME_PAYLOAD + 1
        ));
    }

    #[test]
    fn mark_cloud_terminated_wire_backward_compat_and_validation() {
        // Legacy 8-byte payload (worker_id only, no trailing optional lease_term) decodes to None.
        let legacy_payload = 77u64.to_le_bytes();
        let decoded = MembershipMessage::decode_payload(
            MEMBERSHIP_PROTOCOL_VERSION,
            MembershipMessage::MSG_MARK_CLOUD_TERMINATED,
            &legacy_payload,
        )
        .unwrap();
        assert_eq!(
            decoded,
            MembershipMessage::MarkCloudTerminated {
                worker_id: 77,
                expected_lease_term: None,
            }
        );

        // Encoding expected_lease_term: None emits the exact 8-byte legacy payload.
        let frame_none = MembershipMessage::MarkCloudTerminated {
            worker_id: 77,
            expected_lease_term: None,
        }
        .encode_frame(1)
        .unwrap();
        assert_eq!(frame_none.len(), MEMBERSHIP_FRAME_HEADER_LEN + 8);

        // Explicit tag 0 also decodes to None.
        let mut explicit_none = Vec::from(legacy_payload);
        explicit_none.push(0);
        assert_eq!(
            MembershipMessage::decode_payload(
                MEMBERSHIP_PROTOCOL_VERSION,
                MembershipMessage::MSG_MARK_CLOUD_TERMINATED,
                &explicit_none,
            )
            .unwrap(),
            MembershipMessage::MarkCloudTerminated {
                worker_id: 77,
                expected_lease_term: None,
            }
        );

        // Fenced payload encodes as 17 bytes (8B worker_id + 1B tag + 8B lease_term).
        let frame_some = MembershipMessage::MarkCloudTerminated {
            worker_id: 77,
            expected_lease_term: Some(LeaseTerm(12)),
        }
        .encode_frame(2)
        .unwrap();
        assert_eq!(frame_some.len(), MEMBERSHIP_FRAME_HEADER_LEN + 17);

        // Invalid trailing tag, truncated term, and extra trailing bytes are rejected cleanly.
        let mut bad_tag = Vec::from(legacy_payload);
        bad_tag.push(9);
        assert!(matches!(
            MembershipMessage::decode_payload(
                MEMBERSHIP_PROTOCOL_VERSION,
                MembershipMessage::MSG_MARK_CLOUD_TERMINATED,
                &bad_tag,
            ),
            Err(WireError::InvalidDiscriminant { .. })
        ));

        let mut truncated = Vec::from(legacy_payload);
        truncated.extend_from_slice(&[1, 0, 0, 0]);
        assert!(matches!(
            MembershipMessage::decode_payload(
                MEMBERSHIP_PROTOCOL_VERSION,
                MembershipMessage::MSG_MARK_CLOUD_TERMINATED,
                &truncated,
            ),
            Err(WireError::BufferTooShort { .. })
        ));

        let mut extra = Vec::from(legacy_payload);
        extra.extend_from_slice(&[0, 0xAA]);
        assert!(matches!(
            MembershipMessage::decode_payload(
                MEMBERSHIP_PROTOCOL_VERSION,
                MembershipMessage::MSG_MARK_CLOUD_TERMINATED,
                &extra,
            ),
            Err(WireError::TrailingBytes(1))
        ));
    }

    #[test]
    fn gpu_classes_wire_roundtrip_and_legacy_compat() {
        use rvisor_protocol::{GpuClass, GpuSlotClass};

        let classes = vec![
            GpuSlotClass {
                class: GpuClass {
                    pci_vendor_id: 0x10de,
                    pci_device_id: 0x2330,
                    memory_mib: 10_240,
                    driver_version: "580.105.08".into(),
                    mig_profile: "1g.10gb".into(),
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
                    mig_profile: String::new(),
                },
                model: "NVIDIA H100 80GB HBM3".into(),
                count: 8,
            },
        ];

        let mut rec = sample_record();
        rec.probe.gpu_count = 8;
        rec.probe.gpu_classes = classes.clone();

        let req = JoinRequest {
            min_protocol_version: 1,
            max_protocol_version: 3,
            identity: rec.identity.clone(),
            listen_addr: rec.listen_addr.clone(),
            tunnel_addr: rec.tunnel_addr.clone(),
            probe: rec.probe.clone(),
        };

        let join_msg = MembershipMessage::Join {
            request: req,
            locality: Locality::new("us-east-1", "use1-az1", "vpc-gpu"),
        };
        let frame = join_msg.encode_frame(101).unwrap();
        let mut cursor = std::io::Cursor::new(frame);
        let (hdr, decoded) = read_membership_frame(&mut cursor).unwrap();
        assert_eq!(hdr.correlation_id, 101);
        assert_eq!(decoded, join_msg);

        let cpu_rec = WorkerRecord {
            worker_id: 99,
            ..sample_record()
        };

        let messages = vec![
            MembershipMessage::JoinReply {
                outcome: Some(JoinOutcome {
                    response: rec.to_join_response(3),
                    record: rec.clone(),
                    raft_index: 5,
                    leader_term: LeaderTerm(2),
                }),
                error: None,
            },
            MembershipMessage::ListWorkersReply {
                workers: vec![cpu_rec.clone(), rec.clone()],
                error: None,
            },
            MembershipMessage::Event(MembershipEvent::WorkerJoined(rec.clone())),
            MembershipMessage::MarkDrainingReply {
                record: Some(rec.clone()),
                error: None,
            },
            MembershipMessage::MarkCordonedReply {
                record: Some(rec.clone()),
                error: None,
            },
            MembershipMessage::UncordonWorkerReply {
                record: Some(rec.clone()),
                error: None,
            },
            MembershipMessage::MarkDrainCompletedReply {
                record: Some(rec.clone()),
                error: None,
            },
            MembershipMessage::MarkCloudTerminatedReply {
                record: Some(rec.clone()),
                error: None,
            },
        ];

        for (i, msg) in messages.into_iter().enumerate() {
            let bytes = msg.encode_frame(200 + i as u64).unwrap();
            let mut cur = std::io::Cursor::new(bytes);
            let (_h, got) = read_membership_frame(&mut cur).unwrap();
            assert_eq!(got, msg);
        }

        // Empty gpu_classes encodes and decodes with empty Vec.
        let legacy_event = MembershipMessage::Event(MembershipEvent::WorkerJoined(cpu_rec.clone()));
        let legacy_bytes = legacy_event.encode_frame(300).unwrap();
        let mut cur = std::io::Cursor::new(legacy_bytes);
        let (_h, decoded_legacy) = read_membership_frame(&mut cur).unwrap();
        assert_eq!(decoded_legacy, legacy_event);
    }

    #[test]
    fn rvmb_v1_frames_are_refused() {
        let mut frame = MembershipMessage::Ping.encode_frame(1).unwrap();
        frame[4..6].copy_from_slice(&1u16.to_le_bytes());
        let mut cur = std::io::Cursor::new(frame);
        let err = read_membership_frame(&mut cur).expect_err("v1 RVMB frame must be refused");
        assert!(
            matches!(err, MembershipError::Wire(WireError::UnsupportedVersion(1))),
            "expected UnsupportedVersion(1), got {err:?}"
        );
    }
}
