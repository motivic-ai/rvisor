use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, Digest, GpuClass, PlacementEpoch, WireError, WorkerId, format_worker_id,
};

use super::handler::{
    collect_pending_creates, effective_state_and_endpoint_with_readiness,
    snapshot_ready_status_with_readiness,
};
use super::shared::ReadinessEntry;
use super::{JobQueryStatus, MAX_LONG_POLL_WAIT_MS, MAX_POLL_PENDING_BATCH};
use crate::error::LogError;
use crate::log::{CreateOutcome, ShardLog};
use crate::raft::{CreateBatchItem, NodeId, RaftError, ReplicatedShardLog};
use crate::rpc::{ControlMessage, JobSummary, RpcError, WorkerSummary};
use crate::util::FastBuildHasher;

struct ReplicatedEphemeralState {
    readiness: HashMap<u64, ReadinessEntry, FastBuildHasher>,
    workers: HashMap<WorkerId, WorkerSummary, FastBuildHasher>,
    job_gpu_classes: HashMap<u64, GpuClass, FastBuildHasher>,
    snapshot_gpu_classes: HashMap<Digest, GpuClass, FastBuildHasher>,
    shutdown: bool,
}

struct ReplicatedLogServiceInner {
    replicated: Arc<ReplicatedShardLog>,
    peer_rpc_addrs: HashMap<NodeId, SocketAddr>,
    ephemeral: Mutex<ReplicatedEphemeralState>,
    pending_cv: Condvar,
    ready_cv: Condvar,
}

#[derive(Clone)]
pub(super) struct ReplicatedLogService {
    inner: Arc<ReplicatedLogServiceInner>,
}

impl ReplicatedLogService {
    pub(super) fn new(
        replicated: Arc<ReplicatedShardLog>,
        peer_rpc_addrs: HashMap<NodeId, SocketAddr>,
    ) -> Self {
        Self {
            inner: Arc::new(ReplicatedLogServiceInner {
                replicated,
                peer_rpc_addrs,
                ephemeral: Mutex::new(ReplicatedEphemeralState {
                    readiness: HashMap::with_hasher(FastBuildHasher::new()),
                    workers: HashMap::with_hasher(FastBuildHasher::new()),
                    job_gpu_classes: HashMap::with_hasher(FastBuildHasher::new()),
                    snapshot_gpu_classes: HashMap::with_hasher(FastBuildHasher::new()),
                    shutdown: false,
                }),
                pending_cv: Condvar::new(),
                ready_cv: Condvar::new(),
            }),
        }
    }

    pub(super) fn replicated(&self) -> &Arc<ReplicatedShardLog> {
        &self.inner.replicated
    }

    fn lock_ephemeral(&self) -> std::sync::MutexGuard<'_, ReplicatedEphemeralState> {
        self.inner
            .ephemeral
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn signal_shutdown(&self) {
        let mut guard = self.lock_ephemeral();
        guard.shutdown = true;
        self.inner.pending_cv.notify_all();
        self.inner.ready_cv.notify_all();
    }

    pub(super) fn reset_shutdown(&self) {
        self.lock_ephemeral().shutdown = false;
    }

    pub(super) fn is_shutdown(&self) -> bool {
        self.lock_ephemeral().shutdown
    }

    fn format_raft_error(&self, err: RaftError) -> String {
        match err {
            RaftError::NotLeader {
                leader_hint,
                current_term,
            } => {
                if let Some(hint_id) = leader_hint
                    && let Some(rpc_addr) = self.inner.peer_rpc_addrs.get(&hint_id)
                {
                    return format!(
                        "not leader (term={}, hint=Some({hint_id}), leader_rpc={rpc_addr})",
                        current_term.0
                    );
                }
                RaftError::NotLeader {
                    leader_hint,
                    current_term,
                }
                .to_string()
            }
            RaftError::StaleLeaderTerm { expected, actual } => LogError::StaleLeaderTerm {
                current: actual,
                got: expected,
            }
            .to_string(),
            other => other.to_string(),
        }
    }

    fn read_shard_log<T: Send + 'static>(
        &self,
        f: impl FnOnce(&ShardLog) -> T + Send + 'static,
    ) -> Result<T, RaftError> {
        self.inner
            .replicated
            .node()
            .linearizable_query(move |sm| f(sm.shard_log()))
    }

    pub(super) fn handle_control_message(
        &self,
        msg: ControlMessage,
    ) -> Result<ControlMessage, RpcError> {
        let reply = match msg {
            ControlMessage::Ping => {
                let shard_id = self.inner.replicated.shard_id();
                let leader_term = self.inner.replicated.leader_term();
                let log_index = self
                    .inner
                    .replicated
                    .node()
                    .query_state(|sm| sm.shard_log().log_index())
                    .unwrap_or_else(|_| self.inner.replicated.applied_index());
                ControlMessage::Pong {
                    shard_id,
                    leader_term,
                    log_index,
                }
            }
            ControlMessage::AppendCreate {
                leader_term,
                request,
                now_unix_ms,
            } => {
                match self.inner.replicated.append_creates_in_term(
                    leader_term,
                    now_unix_ms,
                    vec![request],
                ) {
                    Ok(batch) => match batch.items.into_iter().next() {
                        Some(CreateBatchItem::Created(job_id)) => {
                            let log_index = self
                                .inner
                                .replicated
                                .node()
                                .query_state(move |sm| {
                                    sm.shard_log()
                                        .job(job_id)
                                        .map_or(batch.log_index, |e| e.updated_log_index)
                                })
                                .unwrap_or(batch.log_index);
                            self.inner.pending_cv.notify_all();
                            ControlMessage::AppendCreateReply {
                                outcome: Some(CreateOutcome {
                                    job_id,
                                    deduplicated: false,
                                    log_index,
                                }),
                                error: None,
                            }
                        }
                        Some(CreateBatchItem::Deduplicated(job_id)) => {
                            let log_index = self
                                .inner
                                .replicated
                                .node()
                                .query_state(move |sm| {
                                    sm.shard_log()
                                        .job(job_id)
                                        .map_or(batch.log_index, |e| e.updated_log_index)
                                })
                                .unwrap_or(batch.log_index);
                            ControlMessage::AppendCreateReply {
                                outcome: Some(CreateOutcome {
                                    job_id,
                                    deduplicated: true,
                                    log_index,
                                }),
                                error: None,
                            }
                        }
                        Some(CreateBatchItem::Error(err)) => ControlMessage::AppendCreateReply {
                            outcome: None,
                            error: Some(err),
                        },
                        None => ControlMessage::AppendCreateReply {
                            outcome: None,
                            error: Some("empty create batch reply".into()),
                        },
                    },
                    Err(err) => ControlMessage::AppendCreateReply {
                        outcome: None,
                        error: Some(self.format_raft_error(err)),
                    },
                }
            }
            ControlMessage::AppendPlacement {
                leader_term,
                record,
            } => match self
                .inner
                .replicated
                .append_placement_in_term(Some(leader_term), record)
            {
                Ok(outcome) => ControlMessage::AppendPlacementReply {
                    outcome: Some(outcome),
                    error: None,
                },
                Err(err) => ControlMessage::AppendPlacementReply {
                    outcome: None,
                    error: Some(self.format_raft_error(err)),
                },
            },
            ControlMessage::AppendExit {
                leader_term,
                record,
                result,
            } => match self.inner.replicated.append_exit_with_result_in_term(
                Some(leader_term),
                record,
                result,
            ) {
                Ok(outcome) => {
                    self.inner.ready_cv.notify_all();
                    ControlMessage::AppendExitReply {
                        outcome: Some(outcome),
                        error: None,
                    }
                }
                Err(err) => ControlMessage::AppendExitReply {
                    outcome: None,
                    error: Some(self.format_raft_error(err)),
                },
            },
            ControlMessage::PollPendingCreates {
                after_log_index,
                wait_ms,
            } => {
                let clamped_wait_ms = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
                let deadline = if clamped_wait_ms == 0 {
                    None
                } else {
                    Instant::now().checked_add(Duration::from_millis(clamped_wait_ms))
                };
                loop {
                    let (items, cursor) = match self.read_shard_log(move |log| {
                        collect_pending_creates(log, after_log_index, MAX_POLL_PENDING_BATCH)
                    }) {
                        Ok(v) => v,
                        Err(err) => {
                            return Ok(ControlMessage::Error {
                                message: self.format_raft_error(err),
                            });
                        }
                    };
                    if !items.is_empty() || self.is_shutdown() {
                        break ControlMessage::PollPendingCreatesReply {
                            log_index: cursor,
                            leader_term: self.inner.replicated.leader_term(),
                            items,
                        };
                    }
                    let Some(dl) = deadline else {
                        break ControlMessage::PollPendingCreatesReply {
                            log_index: cursor,
                            leader_term: self.inner.replicated.leader_term(),
                            items,
                        };
                    };
                    let now = Instant::now();
                    if now >= dl {
                        break ControlMessage::PollPendingCreatesReply {
                            log_index: cursor,
                            leader_term: self.inner.replicated.leader_term(),
                            items,
                        };
                    }
                    let wait_slice = dl
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(25));
                    let guard = self.lock_ephemeral();
                    if guard.shutdown {
                        break ControlMessage::PollPendingCreatesReply {
                            log_index: cursor,
                            leader_term: self.inner.replicated.leader_term(),
                            items,
                        };
                    }
                    let _ = self
                        .inner
                        .pending_cv
                        .wait_timeout(guard, wait_slice)
                        .unwrap_or_else(|p| p.into_inner());
                }
            }
            ControlMessage::ReportReady {
                job_id,
                attempt,
                epoch,
                ready,
                control_endpoint,
                error_code,
                error_message,
            } => {
                let matches_current = self
                    .inner
                    .replicated
                    .node()
                    .query_state(move |sm| {
                        sm.shard_log()
                            .job(job_id)
                            .and_then(|e| e.current_placement)
                            .is_some_and(|p| p.attempt == attempt && p.epoch == epoch)
                    })
                    .unwrap_or(false);
                if matches_current {
                    let mut guard = self.lock_ephemeral();
                    guard.readiness.insert(
                        job_id.sequence,
                        ReadinessEntry {
                            attempt,
                            epoch,
                            ready,
                            control_endpoint,
                            error_code,
                            error_message,
                        },
                    );
                    self.inner.ready_cv.notify_all();
                }
                ControlMessage::Ack
            }
            ControlMessage::WaitReady { job_id, wait_ms } => {
                let clamped_wait_ms = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
                let deadline = if clamped_wait_ms == 0 {
                    None
                } else {
                    Instant::now().checked_add(Duration::from_millis(clamped_wait_ms))
                };
                let st = loop {
                    let readiness_snapshot = self.lock_ephemeral().readiness.clone();
                    let (status, done) = match self.read_shard_log(move |log| {
                        snapshot_ready_status_with_readiness(log, &readiness_snapshot, job_id)
                    }) {
                        Ok(v) => v,
                        Err(err) => {
                            return Ok(ControlMessage::Error {
                                message: self.format_raft_error(err),
                            });
                        }
                    };
                    if done || self.is_shutdown() {
                        break status;
                    }
                    let Some(dl) = deadline else {
                        break status;
                    };
                    let now = Instant::now();
                    if now >= dl {
                        break status;
                    }
                    let wait_slice = dl
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(25));
                    let guard = self.lock_ephemeral();
                    if guard.shutdown {
                        break status;
                    }
                    let _ = self
                        .inner
                        .ready_cv
                        .wait_timeout(guard, wait_slice)
                        .unwrap_or_else(|p| p.into_inner());
                };
                ControlMessage::WaitReadyReply {
                    found: st.found,
                    job_id: st.job_id,
                    state: st.state,
                    placement: st.placement,
                    ready: st.ready,
                    control_endpoint: st.control_endpoint,
                    failed_code: st.failed_code,
                    failed_message: st.failed_message,
                    exit: st.exit,
                    exit_count: st.exit_count,
                }
            }
            ControlMessage::QueryJob { job_id } => {
                let readiness_snapshot = self.lock_ephemeral().readiness.clone();
                let st = match self.read_shard_log(move |log| {
                    let (status, _) =
                        snapshot_ready_status_with_readiness(log, &readiness_snapshot, job_id);
                    let (
                        create_request,
                        last_snapshot,
                        last_snapshot_incarnation,
                        incarnation,
                        result,
                    ) = match log.job(job_id) {
                        Some(e) => (
                            Some(e.create_request),
                            e.last_snapshot,
                            e.last_snapshot_incarnation,
                            e.incarnation,
                            e.result,
                        ),
                        None => (None, None, 0, 0, None),
                    };
                    JobQueryStatus {
                        found: status.found,
                        job_id: status.job_id,
                        state: status.state,
                        create_request,
                        placement: status.placement,
                        ready: status.ready,
                        control_endpoint: status.control_endpoint,
                        failed_code: status.failed_code,
                        failed_message: status.failed_message,
                        exit: status.exit,
                        exit_count: status.exit_count,
                        last_snapshot,
                        last_snapshot_incarnation,
                        incarnation,
                        result,
                    }
                }) {
                    Ok(st) => st,
                    Err(err) => {
                        return Ok(ControlMessage::Error {
                            message: self.format_raft_error(err),
                        });
                    }
                };
                ControlMessage::QueryJobReply {
                    found: st.found,
                    job_id: st.job_id,
                    state: st.state,
                    create_request: st.create_request,
                    placement: st.placement,
                    ready: st.ready,
                    control_endpoint: st.control_endpoint,
                    failed_code: st.failed_code,
                    failed_message: st.failed_message,
                    exit: st.exit,
                    exit_count: st.exit_count,
                    last_snapshot: st.last_snapshot,
                    last_snapshot_incarnation: st.last_snapshot_incarnation,
                    incarnation: st.incarnation,
                    result: st.result,
                }
            }
            ControlMessage::ListJobs => {
                let readiness_snapshot = self.lock_ephemeral().readiness.clone();
                let jobs = match self.read_shard_log(move |log| {
                    let mut summaries = Vec::with_capacity(log.job_count());
                    for entry in log.jobs() {
                        let (state, control_endpoint) =
                            effective_state_and_endpoint_with_readiness(&readiness_snapshot, entry);
                        let (worker_id, attempt, epoch) = if let Some(p) = entry.current_placement {
                            (p.worker_id, p.attempt, p.epoch)
                        } else if let Some(e) = entry.last_exit {
                            (e.worker_id, e.attempt, e.epoch)
                        } else {
                            (0, Attempt(0), PlacementEpoch(0))
                        };
                        summaries.push(JobSummary {
                            job_id: entry.job_id,
                            tenant_id: entry.create_request.tenant_id,
                            runtime: entry.create_request.runtime,
                            tier: entry
                                .create_request
                                .flags
                                .tier()
                                .unwrap_or(rvisor_protocol::JobTier::OnDemand),
                            preemption_outcome: entry
                                .create_request
                                .flags
                                .preemption_outcome()
                                .unwrap_or(rvisor_protocol::PreemptionOutcome::Move),
                            cpu_millis: entry.create_request.cpu_millis,
                            memory_mib: entry.create_request.memory_mib,
                            state,
                            worker_id,
                            attempt,
                            epoch,
                            control_endpoint,
                            exit_code: entry.last_exit.map(|e| e.exit_code),
                            exit_reason: entry.last_exit.map(|e| e.reason),
                        });
                    }
                    summaries.sort_unstable_by_key(|s| s.job_id);
                    summaries
                }) {
                    Ok(jobs) => jobs,
                    Err(err) => {
                        return Ok(ControlMessage::Error {
                            message: self.format_raft_error(err),
                        });
                    }
                };
                ControlMessage::ListJobsReply { jobs }
            }
            ControlMessage::RegisterWorker { worker } => {
                self.lock_ephemeral()
                    .workers
                    .insert(worker.worker_id, worker);
                ControlMessage::Ack
            }
            ControlMessage::UnregisterWorker { worker_id } => {
                self.lock_ephemeral().workers.remove(&worker_id);
                ControlMessage::Ack
            }
            ControlMessage::ListWorkers => {
                let mut workers: Vec<WorkerSummary> =
                    self.lock_ephemeral().workers.values().cloned().collect();
                workers.sort_unstable_by_key(|w| w.worker_id);
                ControlMessage::ListWorkersReply { workers }
            }
            ControlMessage::LiveJobRoots => {
                let roots = match self.read_shard_log(|log| {
                    let mut roots = log.live_job_roots();
                    roots.sort_unstable_by_key(|r| {
                        (r.job_id, r.manifest_blob, r.spec_blob, r.result_blob)
                    });
                    roots
                }) {
                    Ok(roots) => roots,
                    Err(err) => {
                        return Ok(ControlMessage::Error {
                            message: self.format_raft_error(err),
                        });
                    }
                };
                ControlMessage::LiveJobRootsReply { roots }
            }
            ControlMessage::RecordManifestOwner {
                job_id,
                manifest,
                capture_incarnation,
            } => {
                let res = self.inner.replicated.record_manifest_owner(
                    job_id,
                    manifest,
                    capture_incarnation,
                );
                if res.is_ok() {
                    let mut eph = self.lock_ephemeral();
                    if let Some(gc) = eph.job_gpu_classes.get(&job_id.sequence).cloned() {
                        eph.snapshot_gpu_classes.insert(manifest, gc);
                    }
                }
                ControlMessage::RecordManifestOwnerReply {
                    error: res.err().map(|e| self.format_raft_error(e)),
                }
            }
            ControlMessage::ManifestOwned {
                tenant_id,
                manifest,
            } => {
                let owned = match self
                    .read_shard_log(move |log| log.manifest_owned(tenant_id, &manifest))
                {
                    Ok(owned) => owned,
                    Err(err) => {
                        return Ok(ControlMessage::Error {
                            message: self.format_raft_error(err),
                        });
                    }
                };
                ControlMessage::ManifestOwnedReply { owned }
            }
            ControlMessage::GetShardCapabilities => {
                let caps = self.inner.replicated.capabilities();
                ControlMessage::ShardCapabilitiesReply {
                    supported_version: caps.supported_version,
                    effective_version: caps.effective_version,
                }
            }
            ControlMessage::RemoveManifestOwner {
                tenant_id,
                manifest,
            } => match self
                .inner
                .replicated
                .remove_manifest_owner(tenant_id, manifest)
            {
                Ok(removed) => ControlMessage::RemoveManifestOwnerReply {
                    removed,
                    error: None,
                },
                Err(err) => ControlMessage::RemoveManifestOwnerReply {
                    removed: false,
                    error: Some(self.format_raft_error(err)),
                },
            },
            ControlMessage::QueryJobLocation { job_id } => {
                let (shard_id, found, incarnation, create_request, placement) = match self
                    .read_shard_log(move |log| {
                        let shard_id = log.shard_id();
                        match log.job(job_id) {
                            Some(e) => (
                                shard_id,
                                true,
                                e.incarnation,
                                Some(e.create_request),
                                e.current_placement,
                            ),
                            None => (shard_id, false, 0, None, None),
                        }
                    }) {
                    Ok(res) => res,
                    Err(err) => {
                        return Ok(ControlMessage::Error {
                            message: self.format_raft_error(err),
                        });
                    }
                };
                let worker = placement
                    .and_then(|p| self.lock_ephemeral().workers.get(&p.worker_id).cloned());
                ControlMessage::QueryJobLocationReply {
                    shard_id,
                    found,
                    job_id,
                    incarnation,
                    create_request,
                    placement,
                    worker,
                }
            }
            ControlMessage::RecordJobGpuClass { job_id, gpu_class } => {
                self.lock_ephemeral()
                    .job_gpu_classes
                    .insert(job_id.sequence, gpu_class);
                ControlMessage::Ack
            }
            ControlMessage::RecordSnapshotGpuClass {
                manifest,
                gpu_class,
            } => {
                self.lock_ephemeral()
                    .snapshot_gpu_classes
                    .insert(manifest, gpu_class);
                ControlMessage::Ack
            }
            ControlMessage::QuerySnapshotGpuClass { manifest } => {
                let gpu_class = self
                    .lock_ephemeral()
                    .snapshot_gpu_classes
                    .get(&manifest)
                    .cloned();
                ControlMessage::QuerySnapshotGpuClassReply { gpu_class }
            }
            ControlMessage::RecordSnapshotVividView {
                manifest,
                cpu_tag,
                machine_view_digest,
            } => match self.inner.replicated.record_snapshot_vivid_view(
                manifest,
                super::VividSnapshotView {
                    cpu_tag,
                    machine_view_digest,
                },
            ) {
                Ok(()) => ControlMessage::Ack,
                Err(err) => ControlMessage::Error {
                    message: self.format_raft_error(err),
                },
            },
            ControlMessage::QuerySnapshotVividView { manifest } => {
                match self.inner.replicated.query_snapshot_vivid_view(manifest) {
                    Ok(Some(view)) => ControlMessage::QuerySnapshotVividViewReply {
                        found: true,
                        cpu_tag: view.cpu_tag,
                        machine_view_digest: view.machine_view_digest,
                    },
                    Ok(None) => ControlMessage::QuerySnapshotVividViewReply {
                        found: false,
                        cpu_tag: None,
                        machine_view_digest: [0; 32],
                    },
                    Err(err) => ControlMessage::Error {
                        message: self.format_raft_error(err),
                    },
                }
            }
            ControlMessage::QueryWorkerNetworks { worker_identity } => {
                let matching_workers: Vec<WorkerId> = self
                    .lock_ephemeral()
                    .workers
                    .values()
                    .filter(|w| {
                        w.identity == worker_identity
                            || format_worker_id(w.worker_id).as_str() == worker_identity
                    })
                    .map(|w| w.worker_id)
                    .collect();
                if matching_workers.is_empty() {
                    ControlMessage::QueryWorkerNetworksReply {
                        network_ids: Vec::new(),
                        mesh_ids: Vec::new(),
                    }
                } else {
                    match self.read_shard_log(move |log| {
                        let mut network_ids = Vec::new();
                        let mut mesh_ids = Vec::new();
                        for entry in log.jobs() {
                            let Some(placement) = entry.current_placement else {
                                continue;
                            };
                            if !matching_workers.contains(&placement.worker_id) {
                                continue;
                            }
                            if placement.network_id != 0 {
                                network_ids.push(placement.network_id);
                            }
                            for &mid in &entry.create_request.mesh_ids {
                                if mid != 0 {
                                    mesh_ids.push(mid);
                                }
                            }
                        }
                        network_ids.sort_unstable();
                        network_ids.dedup();
                        mesh_ids.sort_unstable();
                        mesh_ids.dedup();
                        (network_ids, mesh_ids)
                    }) {
                        Ok((network_ids, mesh_ids)) => ControlMessage::QueryWorkerNetworksReply {
                            network_ids,
                            mesh_ids,
                        },
                        Err(err) => {
                            return Ok(ControlMessage::Error {
                                message: self.format_raft_error(err),
                            });
                        }
                    }
                }
            }
            ControlMessage::RegisterGroup {
                spec,
                member_job_ids,
                created_unix_ms,
            } => match self
                .replicated()
                .register_group(spec, member_job_ids, created_unix_ms)
            {
                Ok(()) => ControlMessage::RegisterGroupReply { error: None },
                Err(err) => ControlMessage::RegisterGroupReply {
                    error: Some(self.format_raft_error(err)),
                },
            },
            ControlMessage::GetGroup { group_id } => {
                match self.read_shard_log(move |log| log.group_members(group_id)) {
                    Ok(group) => ControlMessage::GetGroupReply { group },
                    Err(err) => ControlMessage::Error {
                        message: self.format_raft_error(err),
                    },
                }
            }
            ControlMessage::ListGroups { tenant_id } => {
                match self.read_shard_log(move |log| log.list_groups(tenant_id)) {
                    Ok(groups) => ControlMessage::ListGroupsReply { groups },
                    Err(err) => ControlMessage::Error {
                        message: self.format_raft_error(err),
                    },
                }
            }
            ControlMessage::RemoveGroup { group_id } => {
                match self.replicated().remove_group(group_id) {
                    Ok(removed) => ControlMessage::RemoveGroupReply {
                        removed,
                        error: None,
                    },
                    Err(err) => ControlMessage::RemoveGroupReply {
                        removed: false,
                        error: Some(self.format_raft_error(err)),
                    },
                }
            }
            ControlMessage::Pong { .. }
            | ControlMessage::Ack
            | ControlMessage::AppendCreateReply { .. }
            | ControlMessage::AppendPlacementReply { .. }
            | ControlMessage::AppendExitReply { .. }
            | ControlMessage::PollPendingCreatesReply { .. }
            | ControlMessage::WaitReadyReply { .. }
            | ControlMessage::QueryJobReply { .. }
            | ControlMessage::ListJobsReply { .. }
            | ControlMessage::ListWorkersReply { .. }
            | ControlMessage::LiveJobRootsReply { .. }
            | ControlMessage::RecordManifestOwnerReply { .. }
            | ControlMessage::ManifestOwnedReply { .. }
            | ControlMessage::ShardCapabilitiesReply { .. }
            | ControlMessage::RemoveManifestOwnerReply { .. }
            | ControlMessage::QueryJobLocationReply { .. }
            | ControlMessage::QuerySnapshotGpuClassReply { .. }
            | ControlMessage::QueryWorkerNetworksReply { .. }
            | ControlMessage::RegisterGroupReply { .. }
            | ControlMessage::GetGroupReply { .. }
            | ControlMessage::ListGroupsReply { .. }
            | ControlMessage::RemoveGroupReply { .. }
            | ControlMessage::QuerySnapshotVividViewReply { .. }
            | ControlMessage::Error { .. } => {
                return Err(RpcError::Wire(WireError::InvalidField(
                    "unexpected_control_request",
                )));
            }
        };
        Ok(reply)
    }
}
