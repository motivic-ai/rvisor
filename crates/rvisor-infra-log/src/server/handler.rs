use std::collections::HashMap;

use rvisor_protocol::{JobId, WireError};

use super::shared::{LogState, ReadinessEntry, SharedShardLog};
use super::{JobReadyStatus, ReadyReport};
use crate::log::{JobState, ShardLog};
use crate::rpc::{ControlMessage, PendingCreate, RpcError};
use crate::util::FastBuildHasher;

impl SharedShardLog {
    /// Dispatch one incoming [`ControlMessage`] request and construct its reply.
    pub fn handle_control_message(&self, msg: ControlMessage) -> Result<ControlMessage, RpcError> {
        let reply = match msg {
            ControlMessage::Ping => {
                let (shard_id, leader_term, log_index) = self.ping();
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
            } => match self.append_create(leader_term, request, now_unix_ms) {
                Ok(outcome) => ControlMessage::AppendCreateReply {
                    outcome: Some(outcome),
                    error: None,
                },
                Err(err) => ControlMessage::AppendCreateReply {
                    outcome: None,
                    error: Some(err.to_string()),
                },
            },
            ControlMessage::AppendPlacement {
                leader_term,
                record,
            } => match self.append_placement(leader_term, record) {
                Ok(outcome) => ControlMessage::AppendPlacementReply {
                    outcome: Some(outcome),
                    error: None,
                },
                Err(err) => ControlMessage::AppendPlacementReply {
                    outcome: None,
                    error: Some(err.to_string()),
                },
            },
            ControlMessage::AppendExit {
                leader_term,
                record,
                result,
            } => match self.append_exit_with_result(leader_term, record, result) {
                Ok(outcome) => ControlMessage::AppendExitReply {
                    outcome: Some(outcome),
                    error: None,
                },
                Err(err) => ControlMessage::AppendExitReply {
                    outcome: None,
                    error: Some(err.to_string()),
                },
            },
            ControlMessage::PollPendingCreates {
                after_log_index,
                wait_ms,
            } => {
                let batch = self.poll_pending_creates(after_log_index, wait_ms);
                ControlMessage::PollPendingCreatesReply {
                    log_index: batch.log_index,
                    leader_term: batch.leader_term,
                    items: batch.items,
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
                self.report_ready(ReadyReport {
                    job_id,
                    attempt,
                    epoch,
                    ready,
                    control_endpoint,
                    error_code,
                    error_message,
                });
                ControlMessage::Ack
            }
            ControlMessage::WaitReady { job_id, wait_ms } => {
                let st = self.wait_ready(job_id, wait_ms);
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
                let st = self.query_job(job_id);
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
            ControlMessage::ListJobs => ControlMessage::ListJobsReply {
                jobs: self.list_jobs(),
            },
            ControlMessage::RegisterWorker { worker } => {
                self.register_worker(worker);
                ControlMessage::Ack
            }
            ControlMessage::UnregisterWorker { worker_id } => {
                self.unregister_worker(worker_id);
                ControlMessage::Ack
            }
            ControlMessage::ListWorkers => ControlMessage::ListWorkersReply {
                workers: self.list_workers(),
            },
            ControlMessage::LiveJobRoots => ControlMessage::LiveJobRootsReply {
                roots: self.live_job_roots(),
            },
            ControlMessage::RecordManifestOwner {
                job_id,
                manifest,
                capture_incarnation,
            } => ControlMessage::RecordManifestOwnerReply {
                error: self
                    .record_manifest_owner(job_id, manifest, capture_incarnation)
                    .err()
                    .map(|e| e.to_string()),
            },
            ControlMessage::ManifestOwned {
                tenant_id,
                manifest,
            } => ControlMessage::ManifestOwnedReply {
                owned: self.manifest_owned(tenant_id, &manifest),
            },
            ControlMessage::GetShardCapabilities => {
                let caps = self.capabilities();
                ControlMessage::ShardCapabilitiesReply {
                    supported_version: caps.supported_version,
                    effective_version: caps.effective_version,
                }
            }
            ControlMessage::RemoveManifestOwner {
                tenant_id,
                manifest,
            } => match self.remove_manifest_owner(tenant_id, manifest) {
                Ok(removed) => ControlMessage::RemoveManifestOwnerReply {
                    removed,
                    error: None,
                },
                Err(err) => ControlMessage::RemoveManifestOwnerReply {
                    removed: false,
                    error: Some(err.to_string()),
                },
            },
            ControlMessage::QueryJobLocation { job_id } => {
                let loc = self.query_job_location(job_id);
                ControlMessage::QueryJobLocationReply {
                    shard_id: loc.shard_id,
                    found: loc.found,
                    job_id: loc.job_id,
                    incarnation: loc.incarnation,
                    create_request: loc.create_request,
                    placement: loc.placement,
                    worker: loc.worker,
                }
            }
            ControlMessage::RecordJobGpuClass { job_id, gpu_class } => {
                self.record_job_gpu_class(job_id, gpu_class);
                ControlMessage::Ack
            }
            ControlMessage::RecordSnapshotGpuClass {
                manifest,
                gpu_class,
            } => {
                self.record_snapshot_gpu_class(manifest, gpu_class);
                ControlMessage::Ack
            }
            ControlMessage::QuerySnapshotGpuClass { manifest } => {
                ControlMessage::QuerySnapshotGpuClassReply {
                    gpu_class: self.query_snapshot_gpu_class(&manifest),
                }
            }
            ControlMessage::QueryWorkerNetworks { worker_identity } => {
                let nets = self.query_worker_networks(&worker_identity);
                ControlMessage::QueryWorkerNetworksReply {
                    network_ids: nets.network_ids,
                    mesh_ids: nets.mesh_ids,
                }
            }
            ControlMessage::RegisterGroup {
                spec,
                member_job_ids,
                created_unix_ms,
            } => match self.register_group_at(spec, member_job_ids, created_unix_ms) {
                Ok(()) => ControlMessage::RegisterGroupReply { error: None },
                Err(err) => ControlMessage::RegisterGroupReply {
                    error: Some(err.to_string()),
                },
            },
            ControlMessage::GetGroup { group_id } => ControlMessage::GetGroupReply {
                group: self.group_members(group_id),
            },
            ControlMessage::ListGroups { tenant_id } => ControlMessage::ListGroupsReply {
                groups: self.list_groups(tenant_id),
            },
            ControlMessage::RemoveGroup { group_id } => match self.remove_group(group_id) {
                Ok(removed) => ControlMessage::RemoveGroupReply {
                    removed,
                    error: None,
                },
                Err(err) => ControlMessage::RemoveGroupReply {
                    removed: false,
                    error: Some(err.to_string()),
                },
            },
            ControlMessage::RecordSnapshotVividView {
                manifest,
                cpu_tag,
                machine_view_digest,
            } => match self.record_snapshot_vivid_view(
                manifest,
                super::VividSnapshotView {
                    cpu_tag,
                    machine_view_digest,
                },
            ) {
                Ok(()) => ControlMessage::Ack,
                Err(err) => ControlMessage::Error {
                    message: err.to_string(),
                },
            },
            ControlMessage::QuerySnapshotVividView { manifest } => {
                match self.query_snapshot_vivid_view(&manifest) {
                    Some(view) => ControlMessage::QuerySnapshotVividViewReply {
                        found: true,
                        cpu_tag: view.cpu_tag,
                        machine_view_digest: view.machine_view_digest,
                    },
                    None => ControlMessage::QuerySnapshotVividViewReply {
                        found: false,
                        cpu_tag: None,
                        machine_view_digest: [0; 32],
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

pub(super) fn collect_pending_creates(
    log: &ShardLog,
    after_log_index: u64,
    max_items: usize,
) -> (Vec<PendingCreate>, u64) {
    let mut items = Vec::new();
    for entry in log.jobs() {
        if entry.state == JobState::Pending && entry.updated_log_index > after_log_index {
            items.push(PendingCreate {
                job_id: entry.job_id,
                log_index: entry.updated_log_index,
                request: entry.create_request,
                next_epoch: entry.next_epoch,
            });
        }
    }
    items.sort_unstable_by_key(|item| (item.log_index, item.job_id));
    if items.len() > max_items && max_items > 0 {
        items.truncate(max_items);
        let cursor = items.last().map_or(log.log_index(), |item| item.log_index);
        (items, cursor)
    } else {
        (items, log.log_index())
    }
}

pub(super) fn effective_state_and_endpoint(
    guard: &LogState,
    entry: &crate::log::JobEntry,
) -> (JobState, String) {
    effective_state_and_endpoint_with_readiness(&guard.readiness, entry)
}

pub(super) fn effective_state_and_endpoint_with_readiness(
    readiness: &HashMap<u64, ReadinessEntry, FastBuildHasher>,
    entry: &crate::log::JobEntry,
) -> (JobState, String) {
    match entry.state {
        JobState::Placed => {
            if let Some(cur) = entry.current_placement
                && let Some(r) = readiness.get(&entry.job_id.sequence)
                && r.attempt == cur.attempt
                && r.epoch == cur.epoch
            {
                let state = if r.ready {
                    JobState::Running
                } else {
                    JobState::Placed
                };
                return (state, r.control_endpoint.clone());
            }
            (JobState::Placed, String::new())
        }
        JobState::Exited => {
            if let Some(exit) = entry.last_exit
                && let Some(r) = readiness.get(&entry.job_id.sequence)
                && r.attempt == exit.attempt
                && r.epoch == exit.epoch
            {
                return (JobState::Exited, r.control_endpoint.clone());
            }
            (JobState::Exited, String::new())
        }
        other => (other, String::new()),
    }
}

pub(super) fn snapshot_ready_status(guard: &LogState, job_id: JobId) -> (JobReadyStatus, bool) {
    snapshot_ready_status_with_readiness(&guard.log, &guard.readiness, job_id)
}

pub(super) fn snapshot_ready_status_with_readiness(
    log: &ShardLog,
    readiness: &HashMap<u64, ReadinessEntry, FastBuildHasher>,
    job_id: JobId,
) -> (JobReadyStatus, bool) {
    let Some(entry) = log.job(job_id) else {
        return (
            JobReadyStatus {
                found: false,
                job_id,
                state: JobState::Pending,
                placement: None,
                ready: false,
                control_endpoint: String::new(),
                failed_code: 0,
                failed_message: String::new(),
                exit: None,
                exit_count: 0,
            },
            true,
        );
    };

    let mut state = entry.state;
    let mut ready = false;
    let mut control_endpoint = String::new();
    let mut failed_code = 0i32;
    let mut failed_message = String::new();
    let mut done = false;

    match entry.state {
        JobState::Placed => {
            if let Some(cur) = entry.current_placement
                && let Some(r) = readiness.get(&entry.job_id.sequence)
                && r.attempt == cur.attempt
                && r.epoch == cur.epoch
            {
                control_endpoint = r.control_endpoint.clone();
                if r.ready {
                    state = JobState::Running;
                    ready = true;
                } else {
                    failed_code = r.error_code;
                    failed_message = r.error_message.clone();
                }
                done = true;
            }
        }
        JobState::Running => {
            ready = true;
            done = true;
        }
        JobState::Exited => {
            if let Some(exit) = entry.last_exit
                && let Some(r) = readiness.get(&entry.job_id.sequence)
                && r.attempt == exit.attempt
                && r.epoch == exit.epoch
            {
                control_endpoint = r.control_endpoint.clone();
                if !r.ready {
                    failed_code = r.error_code;
                    failed_message = r.error_message.clone();
                }
            }
            done = true;
        }
        JobState::Pending => {}
    }

    (
        JobReadyStatus {
            found: true,
            job_id: entry.job_id,
            state,
            placement: entry.current_placement,
            ready,
            control_endpoint,
            failed_code,
            failed_message,
            exit: entry.last_exit,
            exit_count: entry.exit_count,
        },
        done,
    )
}
