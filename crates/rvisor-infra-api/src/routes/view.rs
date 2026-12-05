use rvisor_infra_log::rpc::{JobSummary, WorkerSummary};
use rvisor_infra_log::{JobQueryStatus, JobReadyStatus, JobState};
use rvisor_protocol::{
    Attempt, Digest, ExitReason, ExitRecord, JobId, JobRuntime, JobTier, PlacementEpoch,
    PlacementRecord, PreemptionOutcome, WorkerId, format_worker_id,
};

use crate::backend::BackendError;
use crate::bucket_mounts::ApiCloudBucketMount;
use crate::http::HttpResponse;
use crate::idle_pause::IdlePausePolicy;
use crate::json::{JsonObject, JsonValue};
use crate::membership_bridge::{MembershipApiError, MembershipWorkerView};

use super::parse_helpers::{
    exit_reason_str, host_arch_str, job_runtime_str, job_tier_str, preemption_outcome_str,
};
use super::snapshot::{format_snapshot_id, sandbox_state_str};

pub(crate) fn backend_unavailable_response(_err: &BackendError, _wants_json: bool) -> HttpResponse {
    HttpResponse::error(
        true,
        503,
        "Service Unavailable",
        "service_unavailable",
        "control plane backend is temporarily unavailable",
    )
}

pub(crate) fn membership_unavailable_response(
    _err: &MembershipApiError,
    _wants_json: bool,
) -> HttpResponse {
    HttpResponse::error(
        true,
        503,
        "Service Unavailable",
        "service_unavailable",
        "membership service is temporarily unavailable",
    )
}

pub(crate) struct SandboxView {
    job_id: JobId,
    state: JobState,
    runtime: Option<JobRuntime>,
    tier: Option<JobTier>,
    preemption_outcome: Option<PreemptionOutcome>,
    last_snapshot: Option<Digest>,
    exit: Option<ExitRecord>,
    exit_count: u64,
    batch_start_deadline_unix_ms: u64,
    idle_policy: Option<IdlePausePolicy>,
    bucket_mounts: Vec<ApiCloudBucketMount>,
    placed_region: Option<String>,
    mesh_ids: [u64; rvisor_protocol::MAX_MESH_MEMBERSHIPS],
}

impl SandboxView {
    pub(super) fn with_batch_start_deadline(mut self, batch_start_deadline_unix_ms: u64) -> Self {
        self.batch_start_deadline_unix_ms = batch_start_deadline_unix_ms;
        self
    }

    pub(super) fn with_idle_policy(mut self, idle_policy: Option<IdlePausePolicy>) -> Self {
        self.idle_policy = idle_policy;
        self
    }

    pub(super) fn with_bucket_mounts(mut self, mounts: Vec<ApiCloudBucketMount>) -> Self {
        self.bucket_mounts = mounts;
        self
    }

    pub(super) fn with_placed_region(mut self, placed_region: Option<String>) -> Self {
        self.placed_region = placed_region;
        self
    }

    pub(super) fn with_mesh_ids(
        mut self,
        mesh_ids: [u64; rvisor_protocol::MAX_MESH_MEMBERSHIPS],
    ) -> Self {
        self.mesh_ids = mesh_ids;
        self
    }

    pub(super) fn pending(
        job_id: JobId,
        runtime: JobRuntime,
        tier: JobTier,
        preemption_outcome: PreemptionOutcome,
    ) -> Self {
        Self {
            job_id,
            state: JobState::Pending,
            runtime: Some(runtime),
            tier: Some(tier),
            preemption_outcome: Some(preemption_outcome),
            last_snapshot: None,
            exit: None,
            exit_count: 0,
            batch_start_deadline_unix_ms: 0,
            idle_policy: None,
            bucket_mounts: Vec::new(),
            placed_region: None,
            mesh_ids: [0; rvisor_protocol::MAX_MESH_MEMBERSHIPS],
        }
    }

    pub(super) fn from_ready_status(
        st: &JobReadyStatus,
        runtime: Option<JobRuntime>,
        tier: Option<JobTier>,
        preemption_outcome: Option<PreemptionOutcome>,
    ) -> Self {
        Self {
            job_id: st.job_id,
            state: st.state,
            runtime,
            tier,
            preemption_outcome,
            last_snapshot: None,
            exit: st.exit,
            exit_count: st.exit_count,
            batch_start_deadline_unix_ms: 0,
            idle_policy: None,
            bucket_mounts: Vec::new(),
            placed_region: None,
            mesh_ids: [0; rvisor_protocol::MAX_MESH_MEMBERSHIPS],
        }
    }

    pub(crate) fn from_query_status(st: &JobQueryStatus) -> Self {
        let runtime = st.create_request.map(|r| r.runtime);
        let tier = st.create_request.and_then(|r| r.flags.tier().ok());
        let preemption_outcome = st
            .create_request
            .and_then(|r| r.flags.preemption_outcome().ok());
        Self {
            job_id: st.job_id,
            state: st.state,
            runtime,
            tier,
            preemption_outcome,
            last_snapshot: st.current_snapshot(),
            exit: st.exit,
            exit_count: st.exit_count,
            batch_start_deadline_unix_ms: st
                .create_request
                .map_or(0, |r| r.batch_start_deadline_unix_ms),
            idle_policy: None,
            bucket_mounts: Vec::new(),
            placed_region: None,
            mesh_ids: st
                .create_request
                .map_or([0; rvisor_protocol::MAX_MESH_MEMBERSHIPS], |r| r.mesh_ids),
        }
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("job_id".into(), JsonValue::from(self.job_id.to_string()));
        obj.insert(
            "state".into(),
            JsonValue::from(sandbox_state_str(self.state, self.exit.map(|e| e.reason))),
        );
        if let Some(rt) = self.runtime {
            obj.insert("runtime".into(), JsonValue::from(job_runtime_str(rt)));
        }
        if let Some(t) = self.tier {
            obj.insert("tier".into(), JsonValue::from(job_tier_str(t)));
        }
        if self.batch_start_deadline_unix_ms != 0 {
            obj.insert(
                "batch_start_deadline_unix_ms".into(),
                JsonValue::from(self.batch_start_deadline_unix_ms),
            );
        }
        if let Some(p) = self.preemption_outcome {
            obj.insert(
                "preemption_outcome".into(),
                JsonValue::from(preemption_outcome_str(p)),
            );
        }
        if let Some(snap) = self.last_snapshot {
            obj.insert(
                "last_snapshot_id".into(),
                JsonValue::from(format_snapshot_id(&snap)),
            );
        }
        if let Some(policy) = self.idle_policy {
            obj.insert("auto_pause".into(), JsonValue::from(policy.auto_pause));
            obj.insert("auto_resume".into(), JsonValue::from(policy.auto_resume));
            if policy.auto_pause {
                obj.insert(
                    "idle_timeout_ms".into(),
                    JsonValue::from(policy.idle_timeout_ms),
                );
            }
        }
        if let Some(exit) = self.exit {
            let mut exit_obj = JsonObject::new();
            exit_obj.insert(
                "reason".into(),
                JsonValue::from(exit_reason_str(exit.reason)),
            );
            exit_obj.insert("exit_code".into(), JsonValue::from(exit.exit_code));
            exit_obj.insert(
                "exited_at_unix_ms".into(),
                JsonValue::from(exit.exited_at_unix_ms),
            );
            exit_obj.insert("exit_count".into(), JsonValue::from(self.exit_count));
            obj.insert("exit".into(), JsonValue::Object(exit_obj));
        }
        if !self.bucket_mounts.is_empty() {
            obj.insert(
                "bucket_mounts".into(),
                JsonValue::Array(
                    self.bucket_mounts
                        .iter()
                        .map(ApiCloudBucketMount::to_json_value)
                        .collect(),
                ),
            );
        }
        if let Some(ref region) = self.placed_region {
            obj.insert("placed_region".into(), JsonValue::from(region.clone()));
        }
        let non_zero_meshes: Vec<JsonValue> = self
            .mesh_ids
            .into_iter()
            .filter(|&id| id != 0)
            .map(JsonValue::from)
            .collect();
        if !non_zero_meshes.is_empty() {
            obj.insert("mesh_ids".into(), JsonValue::Array(non_zero_meshes));
        }
        JsonValue::Object(obj)
    }
}

pub(crate) fn extract_placement_ids(
    placement: Option<PlacementRecord>,
    exit: Option<ExitRecord>,
) -> (Option<WorkerId>, Option<Attempt>, Option<PlacementEpoch>) {
    if let Some(p) = placement {
        (Some(p.worker_id), Some(p.attempt), Some(p.epoch))
    } else if let Some(e) = exit {
        (Some(e.worker_id), Some(e.attempt), Some(e.epoch))
    } else {
        (None, None, None)
    }
}

pub(super) fn format_sandbox_response(
    view: &SandboxView,
    status: u16,
    reason: &'static str,
) -> HttpResponse {
    HttpResponse::json(status, reason, &view.to_json_value())
}

pub(crate) fn job_summary_to_json(job: &JobSummary) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("job_id".into(), JsonValue::from(job.job_id.to_string()));
    obj.insert(
        "state".into(),
        JsonValue::from(sandbox_state_str(job.state, job.exit_reason)),
    );
    obj.insert(
        "runtime".into(),
        JsonValue::from(job_runtime_str(job.runtime)),
    );
    if let Some(code) = job.exit_code {
        let reason = job.exit_reason.unwrap_or(ExitReason::Exited);
        let mut exit_obj = JsonObject::new();
        exit_obj.insert("reason".into(), JsonValue::from(exit_reason_str(reason)));
        exit_obj.insert("exit_code".into(), JsonValue::from(code));
        obj.insert("exit".into(), JsonValue::Object(exit_obj));
    }
    JsonValue::Object(obj)
}

pub(crate) fn membership_worker_to_json(w: &MembershipWorkerView) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert(
        "worker_id".into(),
        JsonValue::from(format_worker_id(w.worker_id).to_string()),
    );
    obj.insert(
        "state".into(),
        JsonValue::from(if w.draining { "draining" } else { "ready" }),
    );
    if !w.listen_addr.is_empty() {
        obj.insert("endpoint".into(), JsonValue::from(w.listen_addr.as_str()));
    }
    if !w.tunnel_addr.is_empty() {
        obj.insert(
            "tunnel_addr".into(),
            JsonValue::from(w.tunnel_addr.as_str()),
        );
    }
    obj.insert("arch".into(), JsonValue::from(host_arch_str(w.arch)));
    obj.insert("lease_term".into(), JsonValue::from(w.lease_term.0));
    obj.insert("draining".into(), JsonValue::from(w.draining));
    obj.insert("reclaimable".into(), JsonValue::from(w.reclaimable));
    obj.insert("region_id".into(), JsonValue::from(w.region_id.as_str()));
    obj.insert("az_id".into(), JsonValue::from(w.az_id.as_str()));
    obj.insert("vpc_id".into(), JsonValue::from(w.vpc_id.as_str()));
    obj.insert("cpus".into(), JsonValue::from(w.cpus));
    obj.insert("mem_mb".into(), JsonValue::from(w.mem_mb));
    obj.insert(
        "cpu_millis_total".into(),
        JsonValue::from(w.total_cpu_millis),
    );
    obj.insert(
        "cpu_millis_available".into(),
        JsonValue::from(w.free_cpu_millis),
    );
    obj.insert(
        "memory_mib_total".into(),
        JsonValue::from(w.total_memory_mib),
    );
    obj.insert(
        "memory_mib_available".into(),
        JsonValue::from(w.free_memory_mib),
    );
    obj.insert("active_jobs".into(), JsonValue::from(w.active_jobs));
    if !w.identity.is_empty() {
        obj.insert("identity".into(), JsonValue::from(w.identity.as_str()));
    }
    JsonValue::Object(obj)
}

pub(crate) fn worker_summary_to_json(w: &WorkerSummary) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert(
        "worker_id".into(),
        JsonValue::from(format_worker_id(w.worker_id).to_string()),
    );
    obj.insert(
        "state".into(),
        JsonValue::from(if w.draining { "draining" } else { "ready" }),
    );
    if !w.listen_addr.is_empty() {
        obj.insert("endpoint".into(), JsonValue::from(w.listen_addr.as_str()));
    }
    if !w.tunnel_addr.is_empty() {
        obj.insert(
            "tunnel_addr".into(),
            JsonValue::from(w.tunnel_addr.as_str()),
        );
    }
    obj.insert("arch".into(), JsonValue::from(host_arch_str(w.arch)));
    obj.insert("reclaimable".into(), JsonValue::from(w.reclaimable));
    obj.insert("draining".into(), JsonValue::from(w.draining));
    obj.insert(
        "cpu_millis_total".into(),
        JsonValue::from(w.total_cpu_millis),
    );
    obj.insert(
        "cpu_millis_available".into(),
        JsonValue::from(w.free_cpu_millis),
    );
    obj.insert(
        "memory_mib_total".into(),
        JsonValue::from(w.total_memory_mib),
    );
    obj.insert(
        "memory_mib_available".into(),
        JsonValue::from(w.free_memory_mib),
    );
    obj.insert("active_jobs".into(), JsonValue::from(w.active_jobs));
    obj.insert("lease_term".into(), JsonValue::from(w.lease_term.0));
    if !w.identity.is_empty() {
        obj.insert("identity".into(), JsonValue::from(w.identity.as_str()));
    }
    if !w.spiffe_uri.is_empty() {
        obj.insert("spiffe_uri".into(), JsonValue::from(w.spiffe_uri.as_str()));
    }
    JsonValue::Object(obj)
}
