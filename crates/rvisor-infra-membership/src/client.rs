//! Framed `"RVMB"` TCP RPC client and push-event stream consumer for
//! `rvisor-infra-membership`, with strict stream-poisoning guards against
//! mid-frame timeouts, I/O failures, framing errors, and correlation mismatches.

use std::io::{self, ErrorKind, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::time::Duration;

use rvisor_infra_log::raft::NodeId;
use rvisor_protocol::{JoinRequest, LeaderTerm, LeaseTerm, WireError, WorkerId};

use crate::error::MembershipError;
use crate::mtls::MembershipMtlsConnector;
use crate::server::DEFAULT_FRAME_READ_TIMEOUT;
use crate::types::{
    GroupId, JoinOutcome, Locality, MembershipEvent, RegionState, RegionStatusRecord,
    RenewLeaseOutcome, ReplicaEndpoint, WorkerRecord,
};
use crate::wire::{
    MembershipIo, MembershipMessage, TcpFrameReadError, read_tcp_frame_with_deadlines,
};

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
    stream: MembershipIo,
    next_corr_id: u64,
    io_timeout: Option<Duration>,
    poisoned: bool,
}

impl MembershipClient {
    /// Connect to a [`crate::MembershipServer`] at `addr` with default timeout.
    pub fn connect(addr: SocketAddr) -> Result<Self, MembershipError> {
        Self::connect_timeout(addr, DEFAULT_CLIENT_TIMEOUT)
    }

    /// Connect to `addr` with an explicit connect and I/O timeout.
    pub fn connect_timeout(addr: SocketAddr, timeout: Duration) -> Result<Self, MembershipError> {
        let tcp = TcpStream::connect_timeout(&addr, timeout)?;
        let stream = MembershipIo::Plain(tcp);
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        Ok(Self {
            stream,
            next_corr_id: 1,
            io_timeout: Some(timeout),
            poisoned: false,
        })
    }

    /// Connect to a [`crate::MembershipServer`] at `addr` over SPIFFE X.509-SVID mTLS 1.3
    /// using `connector` and TLS SNI `server_name`.
    pub fn connect_with_mtls(
        addr: SocketAddr,
        timeout: Duration,
        connector: &MembershipMtlsConnector,
        server_name: &str,
    ) -> Result<Self, MembershipError> {
        let (tls_stream, _peer) =
            connector.connect_timeout_with_server_name(addr, timeout, server_name)?;
        let stream = MembershipIo::MtlsClient(Box::new(tls_stream));
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        Ok(Self {
            stream,
            next_corr_id: 1,
            io_timeout: Some(timeout),
            poisoned: false,
        })
    }

    pub fn set_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.io_timeout = timeout;
        self.stream.set_read_timeout(timeout)?;
        self.stream.set_write_timeout(timeout)
    }

    /// Returns `true` if the underlying TCP stream has been poisoned by a prior
    /// I/O error, timeout, framing error, or correlation mismatch.
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    fn poison(&mut self) {
        self.poisoned = true;
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    fn call(&mut self, req: &MembershipMessage) -> Result<MembershipMessage, MembershipError> {
        if self.poisoned {
            return Err(MembershipError::ConnectionPoisoned);
        }
        let cid = self.next_corr_id;
        self.next_corr_id += 1;

        // Encode before touching the socket so local encoding errors never poison the stream.
        let frame = req.encode_frame(cid)?;
        let _ = self.stream.set_write_timeout(self.io_timeout);
        if let Err(e) = self
            .stream
            .write_all(&frame)
            .and_then(|()| self.stream.flush())
        {
            self.poison();
            if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
                return Err(MembershipError::Timeout);
            }
            return Err(e.into());
        }

        let frame_timeout = self.io_timeout.unwrap_or(DEFAULT_FRAME_READ_TIMEOUT);
        let (hdr, resp) = match read_tcp_frame_with_deadlines(
            &mut self.stream,
            self.io_timeout,
            frame_timeout,
            None,
        ) {
            Ok(pair) => pair,
            Err(TcpFrameReadError::IdleTimeout) => {
                // Request was already sent; a delayed reply would desynchronize future calls.
                self.poison();
                return Err(MembershipError::Timeout);
            }
            Err(TcpFrameReadError::Stopped) => {
                self.poison();
                return Err(MembershipError::Stopped);
            }
            Err(TcpFrameReadError::Fatal(err)) => {
                self.poison();
                return Err(err);
            }
        };

        if hdr.correlation_id != cid {
            self.poison();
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
            other => {
                self.poison();
                Err(MembershipError::InvalidRequest(format!(
                    "unexpected reply to Ping: {other:?}"
                )))
            }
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
            other => {
                self.poison();
                Err(MembershipError::InvalidRequest(format!(
                    "unexpected reply to Join: {other:?}"
                )))
            }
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
            other => {
                self.poison();
                Err(MembershipError::InvalidRequest(format!(
                    "unexpected reply to RenewLease: {other:?}"
                )))
            }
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
            other => {
                self.poison();
                Err(MembershipError::InvalidRequest(format!(
                    "unexpected reply to MarkDraining: {other:?}"
                )))
            }
        }
    }

    /// Ops-cordon a worker (`Active -> Cordoned`): stops new placements without
    /// evacuating running jobs or triggering host termination.
    pub fn mark_cordoned(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> Result<WorkerRecord, MembershipError> {
        match self.call(&MembershipMessage::MarkCordoned {
            worker_id,
            lease_term,
        })? {
            MembershipMessage::MarkCordonedReply {
                record: Some(rec),
                error: None,
            } => Ok(rec),
            MembershipMessage::MarkCordonedReply {
                error: Some(err), ..
            } => Err(err.into_error()),
            other => {
                self.poison();
                Err(MembershipError::InvalidRequest(format!(
                    "unexpected reply to MarkCordoned: {other:?}"
                )))
            }
        }
    }

    /// Uncordon an ops-cordoned worker (`Cordoned -> Active`) without rejoining.
    pub fn uncordon_worker(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> Result<WorkerRecord, MembershipError> {
        match self.call(&MembershipMessage::UncordonWorker {
            worker_id,
            lease_term,
        })? {
            MembershipMessage::UncordonWorkerReply {
                record: Some(rec),
                error: None,
            } => Ok(rec),
            MembershipMessage::UncordonWorkerReply {
                error: Some(err), ..
            } => Err(err.into_error()),
            other => {
                self.poison();
                Err(MembershipError::InvalidRequest(format!(
                    "unexpected reply to UncordonWorker: {other:?}"
                )))
            }
        }
    }

    /// Fast-path cloud-confirmed termination bypassing monotonic lease expiration.
    pub fn mark_cloud_terminated(
        &mut self,
        worker_id: WorkerId,
    ) -> Result<WorkerRecord, MembershipError> {
        self.mark_cloud_terminated_inner(worker_id, None)
    }

    /// Atomically fence fast-path cloud-confirmed termination on exact
    /// `expected_lease_term` inside the Raft state machine.
    pub fn mark_cloud_terminated_fenced(
        &mut self,
        worker_id: WorkerId,
        expected_lease_term: LeaseTerm,
    ) -> Result<WorkerRecord, MembershipError> {
        self.mark_cloud_terminated_inner(worker_id, Some(expected_lease_term))
    }

    fn mark_cloud_terminated_inner(
        &mut self,
        worker_id: WorkerId,
        expected_lease_term: Option<LeaseTerm>,
    ) -> Result<WorkerRecord, MembershipError> {
        match self.call(&MembershipMessage::MarkCloudTerminated {
            worker_id,
            expected_lease_term,
        })? {
            MembershipMessage::MarkCloudTerminatedReply {
                record: Some(rec),
                error: None,
            } => Ok(rec),
            MembershipMessage::MarkCloudTerminatedReply {
                error: Some(err), ..
            } => Err(err.into_error()),
            other => {
                self.poison();
                Err(MembershipError::InvalidRequest(format!(
                    "unexpected reply to MarkCloudTerminated: {other:?}"
                )))
            }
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
            other => {
                self.poison();
                Err(MembershipError::InvalidRequest(format!(
                    "unexpected reply to MarkDrainCompleted: {other:?}"
                )))
            }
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
            other => {
                self.poison();
                Err(MembershipError::InvalidRequest(format!(
                    "unexpected reply to ListWorkers: {other:?}"
                )))
            }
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
            other => {
                self.poison();
                Err(MembershipError::InvalidRequest(format!(
                    "unexpected reply to GetGroupReplicas: {other:?}"
                )))
            }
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
            other => {
                self.poison();
                Err(MembershipError::InvalidRequest(format!(
                    "unexpected reply to SetGroupReplicas: {other:?}"
                )))
            }
        }
    }

    /// Replicate a regional health / blackout status transition through the Raft leader.
    pub fn update_region_status(
        &mut self,
        region_id: impl Into<String>,
        state: RegionState,
        expected_epoch: Option<u64>,
        updated_at_unix_ms: u64,
        reason: impl Into<String>,
    ) -> Result<RegionStatusRecord, MembershipError> {
        match self.call(&MembershipMessage::UpdateRegionStatus {
            region_id: region_id.into(),
            state,
            expected_epoch,
            updated_at_unix_ms,
            reason: reason.into(),
        })? {
            MembershipMessage::UpdateRegionStatusReply {
                record: Some(rec),
                error: None,
            } => Ok(rec),
            MembershipMessage::UpdateRegionStatusReply {
                error: Some(err), ..
            } => Err(err.into_error()),
            other => {
                self.poison();
                Err(MembershipError::InvalidRequest(format!(
                    "unexpected reply to UpdateRegionStatus: {other:?}"
                )))
            }
        }
    }

    /// List all replicated region health / blackout status records via linearizable leader read.
    pub fn list_region_statuses(&mut self) -> Result<Vec<RegionStatusRecord>, MembershipError> {
        match self.call(&MembershipMessage::ListRegionStatuses)? {
            MembershipMessage::ListRegionStatusesReply {
                regions,
                error: None,
            } => Ok(regions),
            MembershipMessage::ListRegionStatusesReply {
                error: Some(err), ..
            } => Err(err.into_error()),
            other => {
                self.poison();
                Err(MembershipError::InvalidRequest(format!(
                    "unexpected reply to ListRegionStatuses: {other:?}"
                )))
            }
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
                frame_read_timeout: self.io_timeout.unwrap_or(DEFAULT_FRAME_READ_TIMEOUT),
                poisoned: false,
            }),
            MembershipMessage::SubscribeEventsAck {
                error: Some(err), ..
            } => Err(err.into_error()),
            other => {
                self.poison();
                Err(MembershipError::InvalidRequest(format!(
                    "unexpected reply to SubscribeEvents: {other:?}"
                )))
            }
        }
    }
}

/// Active TCP/mTLS stream receiving server-pushed [`MembershipEvent`] frames.
pub struct RemoteEventStream {
    stream: MembershipIo,
    frame_read_timeout: Duration,
    poisoned: bool,
}

impl RemoteEventStream {
    /// Configure the maximum total monotonic duration allowed to finish reading
    /// an in-progress event frame once its first byte has arrived.
    pub fn set_frame_read_timeout(&mut self, timeout: Duration) {
        self.frame_read_timeout = timeout.max(Duration::from_millis(1));
    }

    /// Returns `true` if a mid-frame timeout, I/O failure, or wire error poisoned
    /// this stream (caller must reconnect with `send_initial_workers = true`).
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    fn poison(&mut self) {
        self.poisoned = true;
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    /// Block indefinitely until the next pushed [`MembershipEvent`] arrives.
    pub fn next_event(&mut self) -> Result<MembershipEvent, MembershipError> {
        self.read_one_event(None)
    }

    /// Wait up to `timeout` for the first byte of the next pushed [`MembershipEvent`].
    ///
    /// If `timeout` expires before byte 0 arrives, returns [`MembershipError::Timeout`]
    /// WITHOUT poisoning the stream. Once byte 0 arrives, switches to
    /// `frame_read_timeout` and poisons the stream on any mid-frame timeout or error.
    pub fn recv_timeout(&mut self, timeout: Duration) -> Result<MembershipEvent, MembershipError> {
        let effective = if timeout.is_zero() {
            Duration::from_millis(1)
        } else {
            timeout
        };
        self.read_one_event(Some(effective))
    }

    fn read_one_event(
        &mut self,
        idle_timeout: Option<Duration>,
    ) -> Result<MembershipEvent, MembershipError> {
        if self.poisoned {
            return Err(MembershipError::ConnectionPoisoned);
        }
        match read_tcp_frame_with_deadlines(
            &mut self.stream,
            idle_timeout,
            self.frame_read_timeout,
            None,
        ) {
            Ok((_, MembershipMessage::Event(ev))) => Ok(ev),
            Ok((_, other)) => {
                self.poison();
                Err(MembershipError::InvalidRequest(format!(
                    "unexpected non-event frame on SubscribeEvents stream: {other:?}"
                )))
            }
            Err(TcpFrameReadError::IdleTimeout) => Err(MembershipError::Timeout),
            Err(TcpFrameReadError::Stopped) => {
                self.poison();
                Err(MembershipError::Stopped)
            }
            Err(TcpFrameReadError::Fatal(err)) => {
                self.poison();
                Err(err)
            }
        }
    }

    /// Close the underlying TCP subscription stream.
    pub fn close(self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}
