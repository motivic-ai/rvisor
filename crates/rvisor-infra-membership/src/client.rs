//! Framed `"RVMB"` TCP RPC client and push-event stream consumer for
//! `rvisor-infra-membership`.

use std::io::{self, ErrorKind};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::time::Duration;

use rvisor_infra_log::raft::NodeId;
use rvisor_protocol::{JoinRequest, LeaderTerm, LeaseTerm, WireError, WorkerId};

use crate::error::MembershipError;
use crate::types::{
    GroupId, JoinOutcome, Locality, MembershipEvent, RenewLeaseOutcome, ReplicaEndpoint,
    WorkerRecord,
};
use crate::wire::{MembershipMessage, read_membership_frame, write_membership_frame};

const DEFAULT_CLIENT_TIMEOUT: Duration = Duration::from_secs(5);

/// Health and leadership summary returned by [`MembershipClient::ping`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PingReply {
    pub node_id: NodeId,
    pub is_leader: bool,
    pub leader_id: Option<NodeId>,
    pub leader_term: LeaderTerm,
    pub commit_index: u64,
}

/// Framed `"RVMB"` TCP RPC client for [`crate::MembershipServer`].
pub struct MembershipClient {
    stream: TcpStream,
    next_corr_id: u64,
}

impl MembershipClient {
    /// Connect to a [`crate::MembershipServer`] at `addr` with default timeout.
    pub fn connect(addr: SocketAddr) -> Result<Self, MembershipError> {
        Self::connect_timeout(addr, DEFAULT_CLIENT_TIMEOUT)
    }

    /// Connect to `addr` with an explicit connect and I/O timeout.
    pub fn connect_timeout(addr: SocketAddr, timeout: Duration) -> Result<Self, MembershipError> {
        let stream = TcpStream::connect_timeout(&addr, timeout)?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        Ok(Self {
            stream,
            next_corr_id: 1,
        })
    }

    pub fn set_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_read_timeout(timeout)?;
        self.stream.set_write_timeout(timeout)
    }

    fn call(&mut self, req: &MembershipMessage) -> Result<MembershipMessage, MembershipError> {
        let cid = self.next_corr_id;
        self.next_corr_id += 1;
        write_membership_frame(&mut self.stream, cid, req)?;
        let (hdr, resp) = match read_membership_frame(&mut self.stream) {
            Ok(pair) => pair,
            Err(MembershipError::Io(e))
                if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
            {
                return Err(MembershipError::Timeout);
            }
            Err(other) => return Err(other),
        };
        if hdr.correlation_id != cid {
            return Err(MembershipError::Wire(WireError::InvalidField(
                "correlation_id mismatch",
            )));
        }
        Ok(resp)
    }

    /// Query replica health, leadership, term, and commit index.
    pub fn ping(&mut self) -> Result<PingReply, MembershipError> {
        match self.call(&MembershipMessage::Ping)? {
            MembershipMessage::Pong {
                node_id,
                is_leader,
                leader_id,
                leader_term,
                commit_index,
            } => Ok(PingReply {
                node_id,
                is_leader,
                leader_id,
                leader_term,
                commit_index,
            }),
            other => Err(MembershipError::InvalidRequest(format!(
                "unexpected reply to Ping: {other:?}"
            ))),
        }
    }

    /// Perform a 1-RTT worker `join` using default locality.
    pub fn join(&mut self, request: JoinRequest) -> Result<JoinOutcome, MembershipError> {
        self.join_with_locality(request, Locality::default())
    }

    /// Perform a 1-RTT worker `join` with explicit worker [`Locality`].
    pub fn join_with_locality(
        &mut self,
        request: JoinRequest,
        locality: Locality,
    ) -> Result<JoinOutcome, MembershipError> {
        match self.call(&MembershipMessage::Join { request, locality })? {
            MembershipMessage::JoinReply {
                outcome: Some(o),
                error: None,
            } => Ok(o),
            MembershipMessage::JoinReply {
                error: Some(err), ..
            } => Err(err.into_error()),
            other => Err(MembershipError::InvalidRequest(format!(
                "unexpected reply to Join: {other:?}"
            ))),
        }
    }

    /// Renew a worker's monotonic lease, optionally reporting draining-until-T.
    pub fn renew_lease(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        draining: bool,
        drain_until_ms: u64,
    ) -> Result<RenewLeaseOutcome, MembershipError> {
        match self.call(&MembershipMessage::RenewLease {
            worker_id,
            lease_term,
            draining,
            drain_until_ms,
        })? {
            MembershipMessage::RenewLeaseReply {
                outcome: Some(o),
                error: None,
            } => Ok(o),
            MembershipMessage::RenewLeaseReply {
                error: Some(err), ..
            } => Err(err.into_error()),
            other => Err(MembershipError::InvalidRequest(format!(
                "unexpected reply to RenewLease: {other:?}"
            ))),
        }
    }

    /// Mark a worker as `"draining until T"` (`drain_until_ms` monotonic milliseconds).
    pub fn mark_draining(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        drain_until_ms: u64,
    ) -> Result<WorkerRecord, MembershipError> {
        match self.call(&MembershipMessage::MarkDraining {
            worker_id,
            lease_term,
            drain_until_ms,
        })? {
            MembershipMessage::MarkDrainingReply {
                record: Some(rec),
                error: None,
            } => Ok(rec),
            MembershipMessage::MarkDrainingReply {
                error: Some(err), ..
            } => Err(err.into_error()),
            other => Err(MembershipError::InvalidRequest(format!(
                "unexpected reply to MarkDraining: {other:?}"
            ))),
        }
    }

    /// Fast-path cloud-confirmed termination bypassing monotonic lease expiration.
    pub fn mark_cloud_terminated(
        &mut self,
        worker_id: WorkerId,
    ) -> Result<WorkerRecord, MembershipError> {
        match self.call(&MembershipMessage::MarkCloudTerminated { worker_id })? {
            MembershipMessage::MarkCloudTerminatedReply {
                record: Some(rec),
                error: None,
            } => Ok(rec),
            MembershipMessage::MarkCloudTerminatedReply {
                error: Some(err), ..
            } => Err(err.into_error()),
            other => Err(MembershipError::InvalidRequest(format!(
                "unexpected reply to MarkCloudTerminated: {other:?}"
            ))),
        }
    }

    /// Mark a draining worker as cleanly departed once evacuation completes.
    pub fn mark_drain_completed(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> Result<WorkerRecord, MembershipError> {
        match self.call(&MembershipMessage::MarkDrainCompleted {
            worker_id,
            lease_term,
        })? {
            MembershipMessage::MarkDrainCompletedReply {
                record: Some(rec),
                error: None,
            } => Ok(rec),
            MembershipMessage::MarkDrainCompletedReply {
                error: Some(err), ..
            } => Err(err.into_error()),
            other => Err(MembershipError::InvalidRequest(format!(
                "unexpected reply to MarkDrainCompleted: {other:?}"
            ))),
        }
    }

    /// List registered workers via linearizable leader read.
    pub fn list_workers(
        &mut self,
        include_departed: bool,
    ) -> Result<Vec<WorkerRecord>, MembershipError> {
        match self.call(&MembershipMessage::ListWorkers { include_departed })? {
            MembershipMessage::ListWorkersReply {
                workers,
                error: None,
            } => Ok(workers),
            MembershipMessage::ListWorkersReply {
                error: Some(err), ..
            } => Err(err.into_error()),
            other => Err(MembershipError::InvalidRequest(format!(
                "unexpected reply to ListWorkers: {other:?}"
            ))),
        }
    }

    /// Fetch the replica endpoints for consensus group `group_id`.
    pub fn get_group_replicas(
        &mut self,
        group_id: GroupId,
    ) -> Result<Option<Vec<ReplicaEndpoint>>, MembershipError> {
        match self.call(&MembershipMessage::GetGroupReplicas { group_id })? {
            MembershipMessage::GetGroupReplicasReply {
                replicas,
                error: None,
            } => Ok(replicas),
            MembershipMessage::GetGroupReplicasReply {
                error: Some(err), ..
            } => Err(err.into_error()),
            other => Err(MembershipError::InvalidRequest(format!(
                "unexpected reply to GetGroupReplicas: {other:?}"
            ))),
        }
    }

    /// Update the replica endpoints for consensus group `group_id`, returning the committed Raft index.
    pub fn set_group_replicas(
        &mut self,
        group_id: GroupId,
        replicas: Vec<ReplicaEndpoint>,
    ) -> Result<u64, MembershipError> {
        match self.call(&MembershipMessage::SetGroupReplicas { group_id, replicas })? {
            MembershipMessage::SetGroupReplicasReply {
                raft_index,
                error: None,
            } => Ok(raft_index),
            MembershipMessage::SetGroupReplicasReply {
                error: Some(err), ..
            } => Err(err.into_error()),
            other => Err(MembershipError::InvalidRequest(format!(
                "unexpected reply to SetGroupReplicas: {other:?}"
            ))),
        }
    }

    /// Upgrade this TCP connection into a server-pushed [`RemoteEventStream`] receiving
    /// immediate `WorkerJoined`, `WorkerDraining`, `WorkerDeparted`, and
    /// `GroupReplicasUpdated` notifications.
    ///
    /// By the time this returns `Ok(stream)`, the server has already registered the
    /// subscription on its `EventHub`, so every subsequent commit is guaranteed delivered.
    pub fn subscribe_events(
        mut self,
        send_initial_workers: bool,
    ) -> Result<RemoteEventStream, MembershipError> {
        match self.call(&MembershipMessage::SubscribeEvents {
            send_initial_workers,
        })? {
            MembershipMessage::SubscribeEventsAck {
                ok: true,
                error: None,
            } => Ok(RemoteEventStream {
                stream: self.stream,
            }),
            MembershipMessage::SubscribeEventsAck {
                error: Some(err), ..
            } => Err(err.into_error()),
            other => Err(MembershipError::InvalidRequest(format!(
                "unexpected reply to SubscribeEvents: {other:?}"
            ))),
        }
    }
}

/// Active TCP stream receiving server-pushed [`MembershipEvent`] frames.
pub struct RemoteEventStream {
    stream: TcpStream,
}

impl RemoteEventStream {
    /// Block indefinitely until the next pushed [`MembershipEvent`] arrives.
    pub fn next_event(&mut self) -> Result<MembershipEvent, MembershipError> {
        self.stream.set_read_timeout(None)?;
        self.read_one_event()
    }

    /// Wait up to `timeout` for the next pushed [`MembershipEvent`].
    pub fn recv_timeout(&mut self, timeout: Duration) -> Result<MembershipEvent, MembershipError> {
        let effective = if timeout.is_zero() {
            Duration::from_millis(1)
        } else {
            timeout
        };
        self.stream.set_read_timeout(Some(effective))?;
        self.read_one_event()
    }

    fn read_one_event(&mut self) -> Result<MembershipEvent, MembershipError> {
        match read_membership_frame(&mut self.stream) {
            Ok((_, MembershipMessage::Event(ev))) => Ok(ev),
            Ok((_, other)) => Err(MembershipError::InvalidRequest(format!(
                "unexpected non-event frame on SubscribeEvents stream: {other:?}"
            ))),
            Err(MembershipError::Io(e))
                if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
            {
                Err(MembershipError::Timeout)
            }
            Err(other) => Err(other),
        }
    }

    /// Close the underlying TCP subscription stream.
    pub fn close(self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}
