use std::io::{self, ErrorKind};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

use rvisor_protocol::{
    BlobId, Digest, ExitRecord, GpuClass, JobCreateRequest, JobId, LeaderTerm, PlacementRecord,
    ProjectId, ShardId, WireError, WorkerId,
};

use super::listener::{LogClientIo, mtls_error_to_io};
use super::{
    JobLocation, JobQueryStatus, JobReadyStatus, MAX_LONG_POLL_WAIT_MS, PendingCreatesBatch,
    ReadyReport, WorkerNetworks,
};
use crate::log::{CreateOutcome, ExitOutcome, LiveJobRoot, PlacementOutcome, ShardCapabilities};
use crate::mtls::{LogMtlsConnector, VerifiedLogPeer};
use crate::rpc::{
    ControlMessage, JobSummary, RpcError, WorkerSummary, read_control_frame, write_control_frame,
};

/// Typed synchronous TCP client speaking the `"RVSC"` log client protocol (plaintext or mTLS 1.3).
pub struct LogClient {
    stream: LogClientIo,
    peer: Option<Box<VerifiedLogPeer>>,
    timeout: Duration,
    next_correlation_id: u64,
}

impl LogClient {
    /// Connect to a [`LogServer`] (or multiplexed `rvisor-infra-scheduler`) with `timeout`.
    pub fn connect(addr: impl ToSocketAddrs, timeout: Duration) -> Result<Self, RpcError> {
        let mut last_err = None;
        for sa in addr.to_socket_addrs()? {
            match TcpStream::connect_timeout(&sa, timeout) {
                Ok(stream) => {
                    let _ = stream.set_nodelay(true);
                    stream.set_read_timeout(Some(timeout))?;
                    stream.set_write_timeout(Some(timeout))?;
                    return Ok(Self {
                        stream: LogClientIo::Plain(stream),
                        peer: None,
                        timeout,
                        next_correlation_id: 1,
                    });
                }
                Err(err) => last_err = Some(err),
            }
        }
        Err(RpcError::Io(last_err.unwrap_or_else(|| {
            std::io::Error::new(ErrorKind::InvalidInput, "no socket addresses resolved")
        })))
    }

    /// Connect to an mTLS-enabled [`LogServer`] using `connector` and TLS SNI `server_name`
    /// (for example [`crate::DEFAULT_LOG_TLS_SERVER_NAME`]), applying `timeout` to connect,
    /// TLS handshake, and subsequent RPC read/write operations.
    pub fn connect_with_mtls(
        addr: SocketAddr,
        timeout: Duration,
        connector: &LogMtlsConnector,
        server_name: &str,
    ) -> Result<Self, RpcError> {
        let (stream, peer) = connector
            .clone()
            .with_connect_timeout(timeout)
            .with_handshake_timeout(timeout)
            .connect_with_server_name(addr, server_name)
            .map_err(|err| RpcError::Io(mtls_error_to_io(err)))?;
        let _ = stream.get_ref().set_nodelay(true);
        stream.get_ref().set_read_timeout(Some(timeout))?;
        stream.get_ref().set_write_timeout(Some(timeout))?;
        Ok(Self {
            stream: LogClientIo::Mtls(Box::new(stream)),
            peer: Some(Box::new(peer)),
            timeout,
            next_correlation_id: 1,
        })
    }

    /// Returns the authenticated server peer metadata when connected via [`Self::connect_with_mtls`].
    pub fn verified_peer(&self) -> Option<&VerifiedLogPeer> {
        self.peer.as_deref()
    }

    /// Send a raw [`ControlMessage`] and read the correlated reply.
    pub fn round_trip(&mut self, msg: &ControlMessage) -> Result<ControlMessage, RpcError> {
        let corr = self.next_correlation_id;
        self.next_correlation_id = self.next_correlation_id.wrapping_add(1).max(1);
        write_control_frame(&mut self.stream, corr, msg)?;
        let (hdr, reply) = read_control_frame(&mut self.stream)?;
        if hdr.correlation_id != corr {
            return Err(RpcError::Wire(WireError::InvalidField("correlation_id")));
        }
        Ok(reply)
    }

    fn round_trip_with_extra_wait(
        &mut self,
        msg: &ControlMessage,
        wait_ms: u64,
    ) -> Result<ControlMessage, RpcError> {
        let clamped_wait_ms = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
        let extended = self
            .timeout
            .saturating_add(Duration::from_millis(clamped_wait_ms));
        self.stream.tcp_stream().set_read_timeout(Some(extended))?;
        let res = self.round_trip(msg);
        let _ = self
            .stream
            .tcp_stream()
            .set_read_timeout(Some(self.timeout));
        res
    }

    fn check_error_reply(reply: ControlMessage) -> Result<ControlMessage, RpcError> {
        match reply {
            ControlMessage::Error { message } => Err(RpcError::Io(io::Error::other(message))),
            other => Ok(other),
        }
    }

    /// Ping the log server and return `(shard_id, leader_term, log_index)`.
    pub fn ping(&mut self) -> Result<(ShardId, LeaderTerm, u64), RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::Ping)?)? {
            ControlMessage::Pong {
                shard_id,
                leader_term,
                log_index,
            } => Ok((shard_id, leader_term, log_index)),
            _ => Err(RpcError::Wire(WireError::InvalidField("unexpected_reply"))),
        }
    }

    /// Append a [`JobCreateRequest`]. Returns `Ok(Ok(outcome))` on commit or
    /// `Ok(Err(message))` when the shard log rejected the request.
    pub fn append_create(
        &mut self,
        leader_term: Option<LeaderTerm>,
        request: JobCreateRequest,
        now_unix_ms: u64,
    ) -> Result<Result<CreateOutcome, String>, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::AppendCreate {
            leader_term,
            request,
            now_unix_ms,
        })?)? {
            ControlMessage::AppendCreateReply {
                outcome: Some(out),
                error: None,
            } => Ok(Ok(out)),
            ControlMessage::AppendCreateReply {
                outcome: None,
                error: Some(err),
            } => Ok(Err(err)),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "append_create_reply",
            ))),
        }
    }

    /// Append a [`PlacementRecord`] under strict `leader_term` fencing.
    pub fn append_placement(
        &mut self,
        leader_term: LeaderTerm,
        record: PlacementRecord,
    ) -> Result<Result<PlacementOutcome, String>, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::AppendPlacement {
            leader_term,
            record,
        })?)? {
            ControlMessage::AppendPlacementReply {
                outcome: Some(out),
                error: None,
            } => Ok(Ok(out)),
            ControlMessage::AppendPlacementReply {
                outcome: None,
                error: Some(err),
            } => Ok(Err(err)),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "append_placement_reply",
            ))),
        }
    }

    /// Append an [`ExitRecord`] under strict `leader_term` fencing.
    pub fn append_exit(
        &mut self,
        leader_term: LeaderTerm,
        record: ExitRecord,
    ) -> Result<Result<ExitOutcome, String>, RpcError> {
        self.append_exit_with_result(leader_term, record, None)
    }

    /// Append an [`ExitRecord`] together with an optional result blob under strict `leader_term`
    /// fencing.
    pub fn append_exit_with_result(
        &mut self,
        leader_term: LeaderTerm,
        record: ExitRecord,
        result: Option<BlobId>,
    ) -> Result<Result<ExitOutcome, String>, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::AppendExit {
            leader_term,
            record,
            result,
        })?)? {
            ControlMessage::AppendExitReply {
                outcome: Some(out),
                error: None,
            } => Ok(Ok(out)),
            ControlMessage::AppendExitReply {
                outcome: None,
                error: Some(err),
            } => Ok(Err(err)),
            _ => Err(RpcError::Wire(WireError::InvalidField("append_exit_reply"))),
        }
    }

    /// Long-poll for pending creates committed after `after_log_index`.
    pub fn poll_pending_creates(
        &mut self,
        after_log_index: u64,
        wait_ms: u64,
    ) -> Result<PendingCreatesBatch, RpcError> {
        match Self::check_error_reply(self.round_trip_with_extra_wait(
            &ControlMessage::PollPendingCreates {
                after_log_index,
                wait_ms,
            },
            wait_ms,
        )?)? {
            ControlMessage::PollPendingCreatesReply {
                log_index,
                leader_term,
                items,
            } => Ok(PendingCreatesBatch {
                log_index,
                leader_term,
                items,
            }),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "poll_pending_creates_reply",
            ))),
        }
    }

    /// Report ephemeral readiness or spawn failure for a job placement.
    pub fn report_ready(&mut self, report: ReadyReport) -> Result<(), RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::ReportReady {
            job_id: report.job_id,
            attempt: report.attempt,
            epoch: report.epoch,
            ready: report.ready,
            control_endpoint: report.control_endpoint,
            error_code: report.error_code,
            error_message: report.error_message,
        })?)? {
            ControlMessage::Ack => Ok(()),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "report_ready_reply",
            ))),
        }
    }

    /// Wait up to `wait_ms` milliseconds for `job_id` to become ready, fail, or exit.
    pub fn wait_ready(&mut self, job_id: JobId, wait_ms: u64) -> Result<JobReadyStatus, RpcError> {
        match Self::check_error_reply(
            self.round_trip_with_extra_wait(
                &ControlMessage::WaitReady { job_id, wait_ms },
                wait_ms,
            )?,
        )? {
            ControlMessage::WaitReadyReply {
                found,
                job_id,
                state,
                placement,
                ready,
                control_endpoint,
                failed_code,
                failed_message,
                exit,
                exit_count,
            } => Ok(JobReadyStatus {
                found,
                job_id,
                state,
                placement,
                ready,
                control_endpoint,
                failed_code,
                failed_message,
                exit,
                exit_count,
            }),
            _ => Err(RpcError::Wire(WireError::InvalidField("wait_ready_reply"))),
        }
    }

    /// Query full status and create request for `job_id`.
    pub fn query_job(&mut self, job_id: JobId) -> Result<JobQueryStatus, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::QueryJob { job_id })?)? {
            ControlMessage::QueryJobReply {
                found,
                job_id,
                state,
                create_request,
                placement,
                ready,
                control_endpoint,
                failed_code,
                failed_message,
                exit,
                exit_count,
                last_snapshot,
                last_snapshot_incarnation,
                incarnation,
                result,
            } => Ok(JobQueryStatus {
                found,
                job_id,
                state,
                create_request,
                placement,
                ready,
                control_endpoint,
                failed_code,
                failed_message,
                exit,
                exit_count,
                last_snapshot,
                last_snapshot_incarnation,
                incarnation,
                result,
            }),
            _ => Err(RpcError::Wire(WireError::InvalidField("query_job_reply"))),
        }
    }

    /// Query the shard identity, create request, placement, and hosting worker of `job_id`
    /// in one round trip (Issue #2247).
    pub fn query_job_location(&mut self, job_id: JobId) -> Result<JobLocation, RpcError> {
        match Self::check_error_reply(
            self.round_trip(&ControlMessage::QueryJobLocation { job_id })?,
        )? {
            ControlMessage::QueryJobLocationReply {
                shard_id,
                found,
                job_id: reply_job_id,
                incarnation,
                create_request,
                placement,
                worker,
            } => {
                if reply_job_id != job_id {
                    return Err(RpcError::Wire(WireError::InvalidField(
                        "query_job_location_reply.job_id",
                    )));
                }
                Ok(JobLocation {
                    shard_id,
                    found,
                    job_id: reply_job_id,
                    incarnation,
                    create_request,
                    placement,
                    worker,
                })
            }
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "query_job_location_reply",
            ))),
        }
    }

    /// Record the exact [`GpuClass`] of a live GPU job once ready on a worker (#1778).
    pub fn record_job_gpu_class(
        &mut self,
        job_id: JobId,
        gpu_class: GpuClass,
    ) -> Result<(), RpcError> {
        match Self::check_error_reply(
            self.round_trip(&ControlMessage::RecordJobGpuClass { job_id, gpu_class })?,
        )? {
            ControlMessage::Ack => Ok(()),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "record_job_gpu_class_reply",
            ))),
        }
    }

    /// Record the exact [`GpuClass`] captured for a GPU snapshot manifest (#1778).
    pub fn record_snapshot_gpu_class(
        &mut self,
        manifest: Digest,
        gpu_class: GpuClass,
    ) -> Result<(), RpcError> {
        match Self::check_error_reply(self.round_trip(
            &ControlMessage::RecordSnapshotGpuClass {
                manifest,
                gpu_class,
            },
        )?)? {
            ControlMessage::Ack => Ok(()),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "record_snapshot_gpu_class_reply",
            ))),
        }
    }

    /// Query the exact [`GpuClass`] recorded for a GPU snapshot manifest (#1778).
    pub fn query_snapshot_gpu_class(
        &mut self,
        manifest: Digest,
    ) -> Result<Option<GpuClass>, RpcError> {
        match Self::check_error_reply(
            self.round_trip(&ControlMessage::QuerySnapshotGpuClass { manifest })?,
        )? {
            ControlMessage::QuerySnapshotGpuClassReply { gpu_class } => Ok(gpu_class),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "query_snapshot_gpu_class_reply",
            ))),
        }
    }

    /// Record the baked Vivid CPU generation tag and fail-closed `machine_view_digest`
    /// captured for a Vivid snapshot manifest (`#2156`).
    pub fn record_snapshot_vivid_view(
        &mut self,
        manifest: Digest,
        view: super::VividSnapshotView,
    ) -> Result<(), RpcError> {
        match Self::check_error_reply(self.round_trip(
            &ControlMessage::RecordSnapshotVividView {
                manifest,
                cpu_tag: view.cpu_tag,
                machine_view_digest: view.machine_view_digest,
            },
        )?)? {
            ControlMessage::Ack => Ok(()),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "record_snapshot_vivid_view_reply",
            ))),
        }
    }

    /// Query the baked Vivid compatibility metadata recorded for a Vivid snapshot manifest (`#2156`).
    pub fn query_snapshot_vivid_view(
        &mut self,
        manifest: Digest,
    ) -> Result<Option<super::VividSnapshotView>, RpcError> {
        match Self::check_error_reply(
            self.round_trip(&ControlMessage::QuerySnapshotVividView { manifest })?,
        )? {
            ControlMessage::QuerySnapshotVividViewReply {
                found,
                cpu_tag,
                machine_view_digest,
            } => Ok(found.then_some(super::VividSnapshotView {
                cpu_tag,
                machine_view_digest,
            })),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "query_snapshot_vivid_view_reply",
            ))),
        }
    }

    /// Query all home network IDs and mesh IDs hosted by live placements on `worker_identity` (#2352).
    pub fn query_worker_networks(
        &mut self,
        worker_identity: &str,
    ) -> Result<WorkerNetworks, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::QueryWorkerNetworks {
            worker_identity: worker_identity.to_owned(),
        })?)? {
            ControlMessage::QueryWorkerNetworksReply {
                network_ids,
                mesh_ids,
            } => Ok(WorkerNetworks {
                network_ids,
                mesh_ids,
            }),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "query_worker_networks_reply",
            ))),
        }
    }

    /// List all jobs tracked in this shard.
    pub fn list_jobs(&mut self) -> Result<Vec<JobSummary>, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::ListJobs)?)? {
            ControlMessage::ListJobsReply { jobs } => Ok(jobs),
            _ => Err(RpcError::Wire(WireError::InvalidField("list_jobs_reply"))),
        }
    }

    /// Register or update a worker in the server's ephemeral worker directory.
    pub fn register_worker(&mut self, worker: WorkerSummary) -> Result<(), RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::RegisterWorker { worker })?)?
        {
            ControlMessage::Ack => Ok(()),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "register_worker_reply",
            ))),
        }
    }

    /// Unregister a worker from the server's ephemeral worker directory.
    pub fn unregister_worker(&mut self, worker_id: WorkerId) -> Result<(), RpcError> {
        match Self::check_error_reply(
            self.round_trip(&ControlMessage::UnregisterWorker { worker_id })?,
        )? {
            ControlMessage::Ack => Ok(()),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "unregister_worker_reply",
            ))),
        }
    }

    /// List all workers currently registered in the server's worker directory.
    pub fn list_workers(&mut self) -> Result<Vec<WorkerSummary>, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::ListWorkers)?)? {
            ControlMessage::ListWorkersReply { workers } => Ok(workers),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "list_workers_reply",
            ))),
        }
    }

    /// Query manifest/spec blob roots for every live job (for registry GC mark).
    pub fn live_job_roots(&mut self) -> Result<Vec<LiveJobRoot>, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::LiveJobRoots)?)? {
            ControlMessage::LiveJobRootsReply { roots } => Ok(roots),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "live_job_roots_reply",
            ))),
        }
    }

    /// Record `manifest` as a snapshot of `job_id`, owned by the job's tenant.
    pub fn record_manifest_owner(
        &mut self,
        job_id: JobId,
        manifest: Digest,
        capture_incarnation: u64,
    ) -> Result<Result<(), String>, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::RecordManifestOwner {
            job_id,
            manifest,
            capture_incarnation,
        })?)? {
            ControlMessage::RecordManifestOwnerReply { error } => Ok(error.map_or(Ok(()), Err)),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "record_manifest_owner_reply",
            ))),
        }
    }

    /// Whether `manifest` is a recorded snapshot of one of `tenant_id`'s jobs.
    pub fn manifest_owned(
        &mut self,
        tenant_id: ProjectId,
        manifest: Digest,
    ) -> Result<bool, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::ManifestOwned {
            tenant_id,
            manifest,
        })?)? {
            ControlMessage::ManifestOwnedReply { owned } => Ok(owned),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "manifest_owned_reply",
            ))),
        }
    }

    /// Query the shard server's supported and effective state-machine versions.
    pub fn get_shard_capabilities(&mut self) -> Result<ShardCapabilities, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::GetShardCapabilities)?)? {
            ControlMessage::ShardCapabilitiesReply {
                supported_version,
                effective_version,
            } => Ok(ShardCapabilities {
                supported_version,
                effective_version,
            }),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "shard_capabilities_reply",
            ))),
        }
    }

    /// Remove `(tenant_id, manifest)` ownership and clear `last_snapshot` on matching jobs
    /// of `tenant_id`. Returns `Ok(Ok(true))` if removed, `Ok(Ok(false))` if already absent,
    /// or `Ok(Err(message))` if the shard log rejected the request.
    pub fn remove_manifest_owner(
        &mut self,
        tenant_id: ProjectId,
        manifest: Digest,
    ) -> Result<Result<bool, String>, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::RemoveManifestOwner {
            tenant_id,
            manifest,
        })?)? {
            ControlMessage::RemoveManifestOwnerReply {
                removed,
                error: None,
            } => Ok(Ok(removed)),
            ControlMessage::RemoveManifestOwnerReply {
                removed: false,
                error: Some(err),
            } => Ok(Err(err)),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "remove_manifest_owner_reply",
            ))),
        }
    }

    /// Durably register a `JobGroup` and its ordered member `JobId`s (`#2901`).
    pub fn register_group(
        &mut self,
        spec: rvisor_protocol::JobGroupSpec,
        member_job_ids: Vec<JobId>,
        created_unix_ms: u64,
    ) -> Result<Result<(), String>, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::RegisterGroup {
            spec,
            member_job_ids,
            created_unix_ms,
        })?)? {
            ControlMessage::RegisterGroupReply { error: None } => Ok(Ok(())),
            ControlMessage::RegisterGroupReply { error: Some(err) } => Ok(Err(err)),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "register_group_reply",
            ))),
        }
    }

    /// Query a registered `JobGroup` and its live member statuses (`#2901`).
    pub fn get_group(
        &mut self,
        group_id: u64,
    ) -> Result<Option<crate::log::JobGroupState>, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::GetGroup { group_id })?)? {
            ControlMessage::GetGroupReply { group } => Ok(group),
            _ => Err(RpcError::Wire(WireError::InvalidField("get_group_reply"))),
        }
    }

    /// List registered `JobGroup`s, optionally filtered by `tenant_id` (`#2901`).
    pub fn list_groups(
        &mut self,
        tenant_id: Option<ProjectId>,
    ) -> Result<Vec<crate::log::JobGroupState>, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::ListGroups { tenant_id })?)?
        {
            ControlMessage::ListGroupsReply { groups } => Ok(groups),
            _ => Err(RpcError::Wire(WireError::InvalidField("list_groups_reply"))),
        }
    }

    /// Durably remove a registered `JobGroup` (`#2901`).
    pub fn remove_group(&mut self, group_id: u64) -> Result<Result<bool, String>, RpcError> {
        match Self::check_error_reply(self.round_trip(&ControlMessage::RemoveGroup { group_id })?)?
        {
            ControlMessage::RemoveGroupReply {
                removed,
                error: None,
            } => Ok(Ok(removed)),
            ControlMessage::RemoveGroupReply {
                removed: false,
                error: Some(err),
            } => Ok(Err(err)),
            _ => Err(RpcError::Wire(WireError::InvalidField(
                "remove_group_reply",
            ))),
        }
    }
}

/// Probe a shard peer's `"RVSC"` endpoint for its [`ShardCapabilities`], returning `None`
/// if the peer is unreachable, closes the connection, or returns a wire error.
pub fn probe_shard_capabilities(
    addr: impl ToSocketAddrs,
    timeout: Duration,
) -> Option<ShardCapabilities> {
    let mut client = LogClient::connect(addr, timeout).ok()?;
    client.get_shard_capabilities().ok()
}
