use std::fmt::Write as _;

use rvisor_infra_log::rpc::{JobSummary, WorkerSummary};
use rvisor_infra_log::{JobQueryStatus, JobReadyStatus, JobState};
use rvisor_protocol::{
    Attempt, Digest, ExitReason, ExitRecord, JobId, JobRuntime, JobTier, PlacementEpoch,
    PlacementRecord, PreemptionOutcome, WorkerId, format_worker_id,
};

use crate::backend::BackendError;
use crate::http::HttpResponse;
use crate::json::{JsonObject, JsonValue};
use crate::membership_bridge::{MembershipApiError, MembershipWorkerView};

use super::parse_helpers::{
    exit_reason_str, host_arch_str, job_runtime_str, job_tier_str, preemption_outcome_str,
};
use super::snapshot::sandbox_state_str;
use crate::tenancy::encode_hex;

pub(crate) fn backend_unavailable_response(err: &BackendError, wants_json: bool) -> HttpResponse {
    HttpResponse::error(
        wants_json,
        503,
        "Service Unavailable",
        "log_unavailable",
        &err.message,
    )
}

pub(crate) fn membership_unavailable_response(
    err: &MembershipApiError,
    wants_json: bool,
) -> HttpResponse {
    HttpResponse::error(
        wants_json,
        503,
        "Service Unavailable",
        "membership_unavailable",
        &err.to_string(),
    )
}

pub(crate) struct SandboxView {
    job_id: JobId,
    state: JobState,
    runtime: Option<JobRuntime>,
    worker_id: Option<WorkerId>,
    attempt: Option<Attempt>,
    epoch: Option<PlacementEpoch>,
    control_endpoint: Option<String>,
    tier: Option<JobTier>,
    preemption_outcome: Option<PreemptionOutcome>,
    /// All zero: the job has no spec.
    spec_digest: Digest,
    last_snapshot: Option<Digest>,
    exit: Option<ExitRecord>,
    exit_count: u64,
    batch_start_deadline_unix_ms: u64,
}

impl SandboxView {
    pub(super) fn with_spec_digest(mut self, spec_digest: Digest) -> Self {
        self.spec_digest = spec_digest;
        self
    }

    pub(super) fn with_batch_start_deadline(mut self, batch_start_deadline_unix_ms: u64) -> Self {
        self.batch_start_deadline_unix_ms = batch_start_deadline_unix_ms;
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
            worker_id: None,
            attempt: None,
            epoch: None,
            control_endpoint: None,
            tier: Some(tier),
            preemption_outcome: Some(preemption_outcome),
            spec_digest: [0u8; 32],
            last_snapshot: None,
            exit: None,
            exit_count: 0,
            batch_start_deadline_unix_ms: 0,
        }
    }

    pub(super) fn from_ready_status(
        st: &JobReadyStatus,
        runtime: Option<JobRuntime>,
        tier: Option<JobTier>,
        preemption_outcome: Option<PreemptionOutcome>,
    ) -> Self {
        let (worker_id, attempt, epoch) = extract_placement_ids(st.placement, st.exit);
        let control_endpoint =
            (!st.control_endpoint.is_empty()).then(|| st.control_endpoint.clone());
        Self {
            job_id: st.job_id,
            state: st.state,
            runtime,
            worker_id,
            attempt,
            epoch,
            control_endpoint,
            tier,
            preemption_outcome,
            spec_digest: [0u8; 32],
            last_snapshot: None,
            exit: st.exit,
            exit_count: st.exit_count,
            batch_start_deadline_unix_ms: 0,
        }
    }

    pub(crate) fn from_query_status(st: &JobQueryStatus) -> Self {
        let (worker_id, attempt, epoch) = extract_placement_ids(st.placement, st.exit);
        let control_endpoint =
            (!st.control_endpoint.is_empty()).then(|| st.control_endpoint.clone());
        let runtime = st.create_request.map(|r| r.runtime);
        let tier = st.create_request.and_then(|r| r.flags.tier().ok());
        let preemption_outcome = st
            .create_request
            .and_then(|r| r.flags.preemption_outcome().ok());
        Self {
            job_id: st.job_id,
            state: st.state,
            runtime,
            worker_id,
            attempt,
            epoch,
            control_endpoint,
            tier,
            preemption_outcome,
            spec_digest: st.create_request.map_or([0u8; 32], |r| r.spec_digest),
            last_snapshot: st.current_snapshot(),
            exit: st.exit,
            exit_count: st.exit_count,
            batch_start_deadline_unix_ms: st
                .create_request
                .map_or(0, |r| r.batch_start_deadline_unix_ms),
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
        if let Some(w) = self.worker_id {
            obj.insert(
                "worker_id".into(),
                JsonValue::from(format_worker_id(w).to_string()),
            );
        }
        if let Some(a) = self.attempt {
            obj.insert("attempt".into(), JsonValue::from(a.0));
        }
        if let Some(e) = self.epoch {
            obj.insert("epoch".into(), JsonValue::from(e.0));
        }
        if let Some(ref ep) = self.control_endpoint {
            obj.insert("control_endpoint".into(), JsonValue::from(ep.as_str()));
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
        if self.spec_digest != [0u8; 32] {
            obj.insert(
                "spec_digest".into(),
                JsonValue::from(encode_hex(&self.spec_digest)),
            );
        }
        if let Some(snap) = self.last_snapshot {
            obj.insert("last_snapshot".into(), JsonValue::from(encode_hex(&snap)));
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
        JsonValue::Object(obj)
    }

    pub(super) fn to_kv_text(&self, always_include_exit_count: bool) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "job_id={}", self.job_id);
        let _ = writeln!(
            out,
            "state={}",
            sandbox_state_str(self.state, self.exit.map(|e| e.reason))
        );
        if let Some(rt) = self.runtime {
            let _ = writeln!(out, "runtime={}", job_runtime_str(rt));
        }
        if let Some(w) = self.worker_id {
            let _ = writeln!(out, "worker_id={}", format_worker_id(w));
        }
        if let Some(a) = self.attempt {
            let _ = writeln!(out, "attempt={}", a.0);
        }
        if let Some(e) = self.epoch {
            let _ = writeln!(out, "epoch={}", e.0);
        }
        if let Some(ref ep) = self.control_endpoint {
            let _ = writeln!(out, "control_endpoint={ep}");
        }
        if let Some(t) = self.tier {
            let _ = writeln!(out, "tier={}", job_tier_str(t));
        }
        if self.batch_start_deadline_unix_ms != 0 {
            let _ = writeln!(
                out,
                "batch_start_deadline_unix_ms={}",
                self.batch_start_deadline_unix_ms
            );
        }
        if let Some(p) = self.preemption_outcome {
            let _ = writeln!(out, "preemption_outcome={}", preemption_outcome_str(p));
        }
        if self.spec_digest != [0u8; 32] {
            let _ = writeln!(out, "spec_digest={}", encode_hex(&self.spec_digest));
        }
        if let Some(snap) = self.last_snapshot {
            let _ = writeln!(out, "last_snapshot={}", encode_hex(&snap));
        }
        if let Some(exit) = self.exit {
            let _ = writeln!(out, "exit_reason={}", exit_reason_str(exit.reason));
            let _ = writeln!(out, "exit_code={}", exit.exit_code);
            let _ = writeln!(out, "exited_at_unix_ms={}", exit.exited_at_unix_ms);
            let _ = writeln!(out, "exit_count={}", self.exit_count);
        } else if always_include_exit_count {
            let _ = writeln!(out, "exit_count={}", self.exit_count);
        }
        out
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
    wants_json: bool,
    always_include_exit_count: bool,
) -> HttpResponse {
    if wants_json {
        HttpResponse::json(status, reason, &view.to_json_value())
    } else {
        HttpResponse::text(status, reason, view.to_kv_text(always_include_exit_count))
    }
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
    if job.worker_id != 0 {
        obj.insert(
            "worker_id".into(),
            JsonValue::from(format_worker_id(job.worker_id).to_string()),
        );
    }
    if job.attempt.0 != 0 {
        obj.insert("attempt".into(), JsonValue::from(job.attempt.0));
    }
    if job.epoch.0 != 0 {
        obj.insert("epoch".into(), JsonValue::from(job.epoch.0));
    }
    if !job.control_endpoint.is_empty() {
        obj.insert(
            "control_endpoint".into(),
            JsonValue::from(job.control_endpoint.as_str()),
        );
    }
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
    JsonValue::Object(obj)
}
