use std::collections::BTreeMap;
use std::time::Duration;

use rvisor_protocol::constraints::{
    GpuRequirement, GuestArch, GuestOs, JobSchedulingConstraints, ResourceRange,
    fields as constraint_fields, from_f32_score, vcpus_f32_to_millis,
};
use rvisor_protocol::{
    Attempt, Digest, ExitReason, JobId, JobRuntime, JobTier, PlacementEpoch, PreemptionOutcome,
    RequestId, ShapeClassId, WorkerId, format_worker_id,
};

use crate::error::{Error, Result};
use crate::json::{JsonNumber, JsonObject, JsonValue};
use crate::types::ids::{
    CreateMode, create_mode_str, encode_hex, exit_reason_str, job_runtime_str, job_tier_str,
    parse_digest, parse_exit_reason, parse_job_id, parse_job_runtime, parse_job_tier,
    parse_preemption_outcome, preemption_outcome_str, worker_id_from_json,
};

/// Request payload for `POST /v1/sandboxes` and `RVRP` `CreateSandbox` / `RestoreSandbox`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CreateSandboxRequest {
    pub request_id: Option<RequestId>,
    pub mode: CreateMode,
    /// Isolation runtime (`rvisor`, `bare`, or `vivid`). `vivid` runs a VM with no network in this
    /// slice and is refused by APIs that do not enable Vivid yet.
    pub runtime: Option<JobRuntime>,
    pub job_id: Option<JobId>,
    pub manifest_digest: Option<Digest>,
    pub spec_digest: Option<Digest>,
    pub image_digest: Option<Digest>,
    pub image: Option<String>,
    /// Inline-spec command argv (requires `image`; server composes `ColdBootSpec`, PR #409).
    pub argv: Option<Vec<String>>,
    /// Inline-spec environment variables (`KEY` -> `VALUE`, serialized as JSON object).
    pub env: Option<BTreeMap<String, String>>,
    /// Inline-spec guest terminal flag (`true` allocates a guest pty in the warden).
    pub tty: Option<bool>,
    pub tier: JobTier,
    pub within_ms: Option<u64>,
    pub preemption_outcome: Option<PreemptionOutcome>,
    pub cpu_millis: Option<u32>,
    pub memory_mib: Option<u32>,
    pub shape_class: Option<ShapeClassId>,
    pub deadline_unix_ms: Option<u64>,
    pub wait_ready: Option<bool>,
    pub name: Option<String>,
    /// Canonical `#794` scheduling constraints and resource bounds.
    pub constraints: Option<JobSchedulingConstraints>,
}

impl CreateSandboxRequest {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clone_from(manifest_digest: Digest) -> Self {
        Self {
            mode: CreateMode::Clone,
            manifest_digest: Some(manifest_digest),
            ..Self::default()
        }
    }

    pub fn resume(job_id: JobId) -> Self {
        Self {
            mode: CreateMode::Resume,
            job_id: Some(job_id),
            ..Self::default()
        }
    }

    pub fn resume_from(job_id: JobId, manifest_digest: Digest) -> Self {
        Self {
            mode: CreateMode::Resume,
            job_id: Some(job_id),
            manifest_digest: Some(manifest_digest),
            ..Self::default()
        }
    }

    pub fn with_request_id(mut self, request_id: RequestId) -> Self {
        self.request_id = Some(request_id);
        self
    }

    pub fn with_mode(mut self, mode: CreateMode) -> Self {
        self.mode = mode;
        self
    }

    /// Set the isolation runtime (`rvisor`, `bare`, or `vivid`).
    ///
    /// `JobRuntime::Vivid` runs a VM with no network in this slice and is refused by APIs that do
    /// not enable Vivid yet.
    pub fn with_runtime(mut self, runtime: JobRuntime) -> Self {
        self.runtime = Some(runtime);
        self
    }

    pub fn with_job_id(mut self, job_id: JobId) -> Self {
        self.job_id = Some(job_id);
        self
    }

    pub fn with_manifest_digest(mut self, digest: Digest) -> Self {
        self.manifest_digest = Some(digest);
        self
    }

    pub fn with_spec_digest(mut self, digest: Digest) -> Self {
        self.spec_digest = Some(digest);
        self
    }

    pub fn with_image_digest(mut self, digest: Digest) -> Self {
        self.image_digest = Some(digest);
        self
    }

    pub fn with_image(mut self, image: impl Into<String>) -> Self {
        self.image = Some(image.into());
        self
    }

    pub fn with_argv<I, S>(mut self, argv: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.argv = Some(argv.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_env(mut self, env: BTreeMap<String, String>) -> Self {
        self.env = Some(env);
        self
    }

    pub fn with_env_var(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env
            .get_or_insert_with(BTreeMap::new)
            .insert(key.into(), value.into());
        self
    }

    pub fn with_tty(mut self, tty: bool) -> Self {
        self.tty = Some(tty);
        self
    }

    pub fn with_tier(mut self, tier: JobTier) -> Self {
        self.tier = tier;
        self
    }

    pub fn with_within_ms(mut self, within_ms: u64) -> Self {
        self.within_ms = Some(within_ms);
        self
    }

    pub fn with_preemption_outcome(mut self, outcome: PreemptionOutcome) -> Self {
        self.preemption_outcome = Some(outcome);
        self
    }

    pub fn with_cpu_millis(mut self, cpu_millis: u32) -> Self {
        self.cpu_millis = Some(cpu_millis);
        self
    }

    pub fn with_memory_mib(mut self, memory_mib: u32) -> Self {
        self.memory_mib = Some(memory_mib);
        self
    }

    pub fn with_shape_class(mut self, shape_class: ShapeClassId) -> Self {
        self.shape_class = Some(shape_class);
        self
    }

    pub fn with_deadline_unix_ms(mut self, deadline_unix_ms: u64) -> Self {
        self.deadline_unix_ms = Some(deadline_unix_ms);
        self
    }

    pub fn with_wait_ready(mut self, wait_ready: bool) -> Self {
        self.wait_ready = Some(wait_ready);
        self
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn with_constraints(mut self, constraints: JobSchedulingConstraints) -> Self {
        self.constraints = Some(constraints);
        self
    }

    pub fn with_arch(mut self, arch: GuestArch) -> Self {
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .arch = Some(arch);
        self
    }

    pub fn with_os(mut self, os: GuestOs) -> Self {
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .os = os;
        self
    }

    pub fn with_cpu_caps<I, S>(mut self, caps: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .cpu_caps = caps.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_cpu_perf(mut self, score: f32) -> Self {
        let hundredths = from_f32_score(score).unwrap_or(0);
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .cpu_perf = Some(hundredths);
        self
    }

    pub fn with_cpu_class(mut self, cpu_class: impl Into<String>) -> Self {
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .cpu_class = Some(cpu_class.into());
        self
    }

    pub fn with_gpu(mut self, gpu: GpuRequirement) -> Self {
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .gpu = Some(gpu);
        self
    }

    pub fn with_region(mut self, region: impl Into<String>) -> Self {
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .region = Some(region.into());
        self
    }

    pub fn with_vcpus(mut self, vcpus: f32) -> Self {
        let millis = vcpus_f32_to_millis(vcpus).unwrap_or(0);
        let c = self
            .constraints
            .get_or_insert_with(JobSchedulingConstraints::default);
        if c.vcpus_millis.limit == c.vcpus_millis.requested {
            c.vcpus_millis = ResourceRange::fixed(millis);
        } else {
            c.vcpus_millis.requested = millis;
        }
        self
    }

    pub fn with_vcpus_limit(mut self, vcpus_limit: f32) -> Self {
        let millis = vcpus_f32_to_millis(vcpus_limit).unwrap_or(0);
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .vcpus_millis
            .limit = millis;
        self
    }

    pub fn with_ram_mib(mut self, ram_mib: u64) -> Self {
        let c = self
            .constraints
            .get_or_insert_with(JobSchedulingConstraints::default);
        if c.ram_mib.limit == c.ram_mib.requested {
            c.ram_mib = ResourceRange::fixed(ram_mib);
        } else {
            c.ram_mib.requested = ram_mib;
        }
        self
    }

    pub fn with_ram_mib_limit(mut self, ram_mib_limit: u64) -> Self {
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .ram_mib
            .limit = ram_mib_limit;
        self
    }

    pub fn with_disk_mib(mut self, disk_mib: u64) -> Self {
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .disk_mib = disk_mib;
        self
    }

    pub fn with_sensitive(mut self, sensitive: bool) -> Self {
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .sensitive = sensitive;
        self
    }

    pub fn validate(&self) -> Result<()> {
        if matches!(self.mode, CreateMode::Clone) && self.manifest_digest.is_none() {
            return Err(Error::InvalidInput(
                "manifest_digest is required when mode is `clone`".into(),
            ));
        }
        if matches!(self.mode, CreateMode::Resume) && self.job_id.is_none() {
            return Err(Error::InvalidInput(
                "job_id is required when mode is `resume`".into(),
            ));
        }
        if self.within_ms.is_some() && self.tier != JobTier::Batch {
            return Err(Error::InvalidInput(
                "`within_ms` is only valid when tier is `batch`".into(),
            ));
        }
        let inline = self.argv.is_some() || self.env.is_some() || self.tty.is_some();
        if inline {
            if self.image.as_deref().is_none_or(|s| s.trim().is_empty()) {
                return Err(Error::InvalidInput(
                    "`image` is required when `argv`, `env`, or `tty` is set".into(),
                ));
            }
            if self.spec_digest.is_some()
                || self.manifest_digest.is_some()
                || matches!(self.mode, CreateMode::Resume)
            {
                return Err(Error::InvalidInput(
                    "`argv`/`env`/`tty` cannot be combined with `spec_digest`, `manifest_digest`, or `mode=resume`".into(),
                ));
            }
        }
        if let Some(ref c) = self.constraints {
            if self.cpu_millis.is_some() || self.memory_mib.is_some() {
                return Err(Error::InvalidInput(
                    "cannot specify legacy `cpu_millis` or `memory_mib` together with `constraints`"
                        .into(),
                ));
            }
            c.validate()
                .map_err(|e| Error::InvalidInput(e.to_string()))?;
        }
        Ok(())
    }

    /// Validate and serialize this request to a JSON string.
    pub fn to_json_string(&self, request_id: RequestId) -> Result<String> {
        Ok(self.to_json_value(request_id)?.to_json_string())
    }

    pub(crate) fn to_json_value(&self, request_id: RequestId) -> Result<JsonValue> {
        self.validate()?;

        let mut obj = JsonObject::new();
        obj.insert(
            "request_id".into(),
            JsonValue::from(encode_hex(&request_id)),
        );
        obj.insert("mode".into(), JsonValue::from(create_mode_str(self.mode)));
        if let Some(rt) = self.runtime {
            obj.insert("runtime".into(), JsonValue::from(job_runtime_str(rt)));
        }
        if let Some(id) = self.job_id {
            obj.insert("job_id".into(), JsonValue::from(id.to_string()));
        }
        if let Some(d) = self.manifest_digest {
            obj.insert("manifest_digest".into(), JsonValue::from(encode_hex(&d)));
        }
        if let Some(d) = self.spec_digest {
            obj.insert("spec_digest".into(), JsonValue::from(encode_hex(&d)));
        }
        if let Some(d) = self.image_digest {
            obj.insert("image_digest".into(), JsonValue::from(encode_hex(&d)));
        }
        if let Some(ref img) = self.image {
            obj.insert("image".into(), JsonValue::from(img.as_str()));
        }
        if let Some(ref argv) = self.argv {
            obj.insert(
                "argv".into(),
                JsonValue::Array(argv.iter().map(|s| JsonValue::from(s.as_str())).collect()),
            );
        }
        if let Some(ref env) = self.env {
            let mut env_obj = JsonObject::new();
            for (k, v) in env {
                env_obj.insert(k.clone(), JsonValue::from(v.as_str()));
            }
            obj.insert("env".into(), JsonValue::Object(env_obj));
        }
        if let Some(tty) = self.tty {
            obj.insert("tty".into(), JsonValue::from(tty));
        }
        obj.insert("tier".into(), JsonValue::from(job_tier_str(self.tier)));
        if let Some(v) = self.within_ms {
            obj.insert("within_ms".into(), JsonValue::from(v));
        }
        if let Some(p) = self.preemption_outcome {
            obj.insert(
                "preemption_outcome".into(),
                JsonValue::from(preemption_outcome_str(p)),
            );
        }
        if let Some(v) = self.cpu_millis {
            obj.insert("cpu_millis".into(), JsonValue::from(v));
        }
        if let Some(v) = self.memory_mib {
            obj.insert("memory_mib".into(), JsonValue::from(v));
        }
        if let Some(v) = self.shape_class {
            obj.insert("shape_class".into(), JsonValue::from(v));
        }
        if let Some(v) = self.deadline_unix_ms {
            obj.insert("deadline_unix_ms".into(), JsonValue::from(v));
        }
        if let Some(v) = self.wait_ready {
            obj.insert("wait_ready".into(), JsonValue::from(v));
        }
        if let Some(ref name) = self.name {
            obj.insert("name".into(), JsonValue::from(name.as_str()));
        }
        if let Some(ref c) = self.constraints {
            if let Some(arch) = c.arch {
                obj.insert(
                    constraint_fields::ARCH.into(),
                    JsonValue::from(arch.as_str()),
                );
            }
            obj.insert(constraint_fields::OS.into(), JsonValue::from(c.os.as_str()));
            if !c.cpu_caps.is_empty() {
                obj.insert(
                    constraint_fields::CPU_CAPS.into(),
                    JsonValue::Array(
                        c.cpu_caps
                            .iter()
                            .map(|s| JsonValue::from(s.as_str()))
                            .collect(),
                    ),
                );
            }
            if let Some(perf) = c.cpu_perf {
                obj.insert(
                    constraint_fields::CPU_PERF.into(),
                    JsonValue::Number(JsonNumber::Float(f64::from(perf) / 100.0)),
                );
            }
            if let Some(ref cls) = c.cpu_class {
                obj.insert(
                    constraint_fields::CPU_CLASS.into(),
                    JsonValue::from(cls.as_str()),
                );
            }
            if let Some(ref gpu) = c.gpu {
                let mut gpu_obj = JsonObject::new();
                gpu_obj.insert(
                    constraint_fields::GPU_KIND.into(),
                    JsonValue::from(gpu.kind.as_str()),
                );
                gpu_obj.insert(
                    constraint_fields::GPU_COUNT.into(),
                    JsonValue::from(u64::from(gpu.count)),
                );
                obj.insert(constraint_fields::GPU.into(), JsonValue::Object(gpu_obj));
            }
            if let Some(ref region) = c.region {
                obj.insert(
                    constraint_fields::REGION.into(),
                    JsonValue::from(region.as_str()),
                );
            }
            obj.insert(
                constraint_fields::VCPUS.into(),
                JsonValue::Number(JsonNumber::Float(
                    f64::from(c.vcpus_millis.requested) / 1000.0,
                )),
            );
            if c.vcpus_millis.is_burstable() {
                obj.insert(
                    constraint_fields::VCPUS_LIMIT.into(),
                    JsonValue::Number(JsonNumber::Float(f64::from(c.vcpus_millis.limit) / 1000.0)),
                );
            }
            obj.insert(
                constraint_fields::RAM_MIB.into(),
                JsonValue::from(c.ram_mib.requested),
            );
            if c.ram_mib.is_burstable() {
                obj.insert(
                    constraint_fields::RAM_MIB_LIMIT.into(),
                    JsonValue::from(c.ram_mib.limit),
                );
            }
            obj.insert(
                constraint_fields::DISK_MIB.into(),
                JsonValue::from(c.disk_mib),
            );
            if c.sensitive {
                obj.insert(constraint_fields::SENSITIVE.into(), JsonValue::from(true));
            }
        }
        Ok(JsonValue::Object(obj))
    }
}

/// Terminal exit information for a sandbox.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SandboxExit {
    pub reason: ExitReason,
    pub exit_code: i32,
    pub exited_at_unix_ms: u64,
    pub exit_count: u64,
}

impl SandboxExit {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "reason".into(),
            JsonValue::from(exit_reason_str(self.reason)),
        );
        obj.insert("exit_code".into(), JsonValue::from(self.exit_code));
        obj.insert(
            "exited_at_unix_ms".into(),
            JsonValue::from(self.exited_at_unix_ms),
        );
        obj.insert("exit_count".into(), JsonValue::from(self.exit_count));
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for `exit`".into()))?;
        let reason = match obj.get("reason").and_then(JsonValue::as_str) {
            Some(s) => parse_exit_reason(s)?,
            None => ExitReason::Exited,
        };
        let exit_code = obj
            .get("exit_code")
            .and_then(JsonValue::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| Error::Protocol("missing or invalid `exit.exit_code`".into()))?;
        let exited_at_unix_ms = obj
            .get("exited_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let exit_count = obj
            .get("exit_count")
            .and_then(JsonValue::as_u64)
            .unwrap_or(1);
        Ok(Self {
            reason,
            exit_code,
            exited_at_unix_ms,
            exit_count,
        })
    }
}

/// Sandbox representation returned by create, get, list, and fork endpoints.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SandboxInfo {
    pub job_id: JobId,
    pub state: String,
    /// Isolation runtime (`rvisor`, `bare`, or `vivid`), if reported by the server.
    pub runtime: Option<JobRuntime>,
    pub worker_id: Option<WorkerId>,
    pub attempt: Option<Attempt>,
    pub epoch: Option<PlacementEpoch>,
    pub control_endpoint: Option<String>,
    pub tier: Option<JobTier>,
    pub batch_start_deadline_unix_ms: Option<u64>,
    pub preemption_outcome: Option<PreemptionOutcome>,
    pub image: Option<String>,
    pub region: Option<String>,
    pub spec_digest: Option<Digest>,
    /// Latest stop-snapshot 64-hex manifest digest recorded for this sandbox, if any.
    pub last_snapshot: Option<String>,
    pub exit: Option<SandboxExit>,
}

impl SandboxInfo {
    /// The job id in its text form (`job-` and 16 characters).
    pub fn id_string(&self) -> String {
        self.job_id.to_string()
    }

    /// Returns `true` if this sandbox is in the `stopped` (resumable) state.
    pub fn is_stopped(&self) -> bool {
        self.state.eq_ignore_ascii_case("stopped")
    }

    /// Returns `true` if this sandbox has reached an actual exit state (`exited` or `failed`).
    pub fn is_exited(&self) -> bool {
        self.exit.is_some()
            || self.state.eq_ignore_ascii_case("exited")
            || self.state.eq_ignore_ascii_case("failed")
    }

    /// Returns `true` if the sandbox's region is in confirmed blackout (`region_blackout`).
    pub fn is_region_blackout(&self) -> bool {
        self.state.eq_ignore_ascii_case("region_blackout")
    }

    /// Returns `true` if the sandbox is reported as `missing`.
    pub fn is_missing(&self) -> bool {
        self.state.eq_ignore_ascii_case("missing")
    }

    /// Returns `true` if the sandbox is unavailable due to `region_blackout` or `missing` state.
    pub fn is_unavailable(&self) -> bool {
        self.is_region_blackout() || self.is_missing()
    }

    /// Returns `true` if the sandbox has reached a terminal state (`exited`, `failed`, or `missing`).
    pub fn is_terminal(&self) -> bool {
        self.is_exited() || self.is_missing()
    }

    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("job_id".into(), JsonValue::from(self.id_string()));
        obj.insert("state".into(), JsonValue::from(self.state.as_str()));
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
        if let Some(ms) = self.batch_start_deadline_unix_ms {
            obj.insert("batch_start_deadline_unix_ms".into(), JsonValue::from(ms));
        }
        if let Some(p) = self.preemption_outcome {
            obj.insert(
                "preemption_outcome".into(),
                JsonValue::from(preemption_outcome_str(p)),
            );
        }
        if let Some(ref img) = self.image {
            obj.insert("image".into(), JsonValue::from(img.as_str()));
        }
        if let Some(ref region) = self.region {
            obj.insert("region".into(), JsonValue::from(region.as_str()));
        }
        if let Some(d) = self.spec_digest {
            obj.insert("spec_digest".into(), JsonValue::from(encode_hex(&d)));
        }
        if let Some(ref snap) = self.last_snapshot {
            obj.insert("last_snapshot".into(), JsonValue::from(snap.as_str()));
        }
        if let Some(ref exit) = self.exit {
            obj.insert("exit".into(), exit.to_json_value());
        }
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for sandbox".into()))?;
        let id_str = obj
            .get("job_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `job_id` in sandbox response".into()))?;
        let job_id = parse_job_id(id_str)
            .map_err(|e| Error::Protocol(format!("invalid job_id `{id_str}`: {e}")))?;
        let state = obj
            .get("state")
            .and_then(JsonValue::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let runtime = match obj.get("runtime") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) => {
                Some(parse_job_runtime(s).map_err(|e| Error::Protocol(e.to_string()))?)
            }
            Some(_) => {
                return Err(Error::Protocol(
                    "invalid `runtime` in sandbox response: expected string".into(),
                ));
            }
        };
        let worker_id = match obj.get("worker_id") {
            None | Some(JsonValue::Null) => None,
            Some(v) => Some(worker_id_from_json(v)?),
        };
        let attempt = obj
            .get("attempt")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .map(Attempt);
        let epoch = obj
            .get("epoch")
            .and_then(JsonValue::as_u64)
            .map(PlacementEpoch);
        let control_endpoint = obj
            .get("control_endpoint")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let tier = match obj.get("tier").and_then(JsonValue::as_str) {
            Some(s) => Some(parse_job_tier(s).map_err(|e| Error::Protocol(e.to_string()))?),
            None => None,
        };
        let batch_start_deadline_unix_ms = obj
            .get("batch_start_deadline_unix_ms")
            .and_then(JsonValue::as_u64);
        let preemption_outcome = match obj.get("preemption_outcome").and_then(JsonValue::as_str) {
            Some(s) => {
                Some(parse_preemption_outcome(s).map_err(|e| Error::Protocol(e.to_string()))?)
            }
            None => None,
        };
        let image = obj
            .get("image")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let region = obj
            .get("region")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let spec_digest = match obj.get("spec_digest").and_then(JsonValue::as_str) {
            Some(s) if !s.is_empty() => {
                Some(parse_digest(s).map_err(|e| Error::Protocol(e.to_string()))?)
            }
            _ => None,
        };
        let last_snapshot = match obj.get("last_snapshot") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) if s.trim().is_empty() => None,
            Some(JsonValue::String(s)) => {
                let d = parse_digest(s).map_err(|e| Error::Protocol(e.to_string()))?;
                Some(encode_hex(&d))
            }
            Some(_) => {
                return Err(Error::Protocol(
                    "invalid `last_snapshot` in sandbox response: expected 64-hex string".into(),
                ));
            }
        };
        let exit = match obj.get("exit") {
            Some(v) if !v.is_null() => Some(SandboxExit::from_json_value(v)?),
            _ => None,
        };
        Ok(Self {
            job_id,
            state,
            runtime,
            worker_id,
            attempt,
            epoch,
            control_endpoint,
            tier,
            batch_start_deadline_unix_ms,
            preemption_outcome,
            image,
            region,
            spec_digest,
            last_snapshot,
            exit,
        })
    }
}

/// Outcome returned by `POST /v1/sandboxes/<id>/terminate`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminateOutcome {
    Delivered,
    AlreadyExited,
    Other(String),
}

impl TerminateOutcome {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Delivered => "delivered",
            Self::AlreadyExited => "already_exited",
            Self::Other(s) => s.as_str(),
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "delivered" => Self::Delivered,
            "already_exited" => Self::AlreadyExited,
            _ => Self::Other(s.trim().to_owned()),
        }
    }
}

/// Response from `POST /v1/sandboxes/<id>/terminate`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminateResponse {
    pub job_id: JobId,
    pub status: TerminateOutcome,
}

impl TerminateResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("job_id".into(), JsonValue::from(self.job_id.to_string()));
        obj.insert("status".into(), JsonValue::from(self.status.as_str()));
        JsonValue::Object(obj)
    }

    /// Parse a terminate response from a JSON string.
    pub fn from_json_str(s: &str, fallback_id: JobId) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val, fallback_id)
    }

    pub(crate) fn from_json_value(val: &JsonValue, fallback_id: JobId) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for terminate response".into()))?;
        let job_id = match obj.get("job_id").and_then(JsonValue::as_str) {
            Some(s) => parse_job_id(s).map_err(|e| Error::Protocol(e.to_string()))?,
            None => fallback_id,
        };
        let status = match obj.get("status").and_then(JsonValue::as_str) {
            Some(s) => TerminateOutcome::parse(s),
            None => TerminateOutcome::Delivered,
        };
        Ok(Self { job_id, status })
    }
}

/// Request payload for `POST /v1/sandboxes/<id>/exec`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExecRequest {
    pub cmd: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub workdir: Option<String>,
    pub timeout_ms: Option<u64>,
    pub snapshot: bool,
}

impl ExecRequest {
    pub fn new(cmd: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            cmd: cmd.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    pub fn with_workdir(mut self, workdir: impl Into<String>) -> Self {
        self.workdir = Some(workdir.into());
        self
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    pub fn with_snapshot(mut self, snapshot: bool) -> Self {
        self.snapshot = snapshot;
        self
    }

    /// Validate and serialize this request to a JSON string.
    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        if self.cmd.is_empty() {
            return Err(Error::InvalidInput("exec `cmd` must not be empty".into()));
        }
        if let Some(ms) = self.timeout_ms
            && !(1..=rvisor_protocol::MAX_EXEC_TIMEOUT_MS).contains(&ms)
        {
            return Err(Error::InvalidInput(format!(
                "exec `timeout_ms` must be between 1 and {}, got {ms}",
                rvisor_protocol::MAX_EXEC_TIMEOUT_MS
            )));
        }
        let mut obj = JsonObject::new();
        obj.insert(
            "cmd".into(),
            JsonValue::Array(self.cmd.iter().cloned().map(JsonValue::String).collect()),
        );
        let mut env_obj = JsonObject::new();
        for (k, v) in &self.env {
            env_obj.insert(k.clone(), JsonValue::String(v.clone()));
        }
        obj.insert("env".into(), JsonValue::Object(env_obj));
        obj.insert(
            "workdir".into(),
            match &self.workdir {
                Some(w) => JsonValue::String(w.clone()),
                None => JsonValue::Null,
            },
        );
        obj.insert(
            "timeout_ms".into(),
            match self.timeout_ms {
                Some(ms) => JsonValue::from(ms),
                None => JsonValue::Null,
            },
        );
        obj.insert("snapshot".into(), JsonValue::Bool(self.snapshot));
        Ok(JsonValue::Object(obj))
    }
}

/// Response from `POST /v1/sandboxes/<id>/exec`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub snapshot_id: Option<String>,
    pub timeout_ms: Option<u64>,
}

/// Compatibility alias for [`ExecResult`].
pub type ExecResponse = ExecResult;

impl ExecResult {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("exit_code".into(), JsonValue::from(self.exit_code));
        obj.insert("stdout".into(), JsonValue::from(self.stdout.as_str()));
        obj.insert("stderr".into(), JsonValue::from(self.stderr.as_str()));
        obj.insert(
            "snapshot_id".into(),
            match &self.snapshot_id {
                Some(id) => JsonValue::String(id.clone()),
                None => JsonValue::Null,
            },
        );
        if let Some(ms) = self.timeout_ms {
            obj.insert("timeout_ms".into(), JsonValue::from(ms));
        }
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for exec response".into()))?;
        let exit_code = obj
            .get("exit_code")
            .and_then(JsonValue::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| {
                Error::Protocol("missing or invalid `exit_code` in exec response".into())
            })?;
        let stdout = obj
            .get("stdout")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let stderr = obj
            .get("stderr")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let snapshot_id = obj
            .get("snapshot_id")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let timeout_ms = obj.get("timeout_ms").and_then(JsonValue::as_u64);
        Ok(Self {
            exit_code,
            stdout,
            stderr,
            snapshot_id,
            timeout_ms,
        })
    }
}

/// Snapshot mode for `POST /v1/sandboxes/<id>/snapshot`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum SnapshotMode {
    #[default]
    Stop,
    Fork,
    Template,
    Pass,
}

impl SnapshotMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Fork => "fork",
            Self::Template => "template",
            Self::Pass => "pass",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "stop" => Ok(Self::Stop),
            "fork" => Ok(Self::Fork),
            "template" => Ok(Self::Template),
            "pass" => Ok(Self::Pass),
            other => Err(Error::InvalidInput(format!(
                "invalid snapshot mode `{other}`: expected `stop`, `fork`, `template`, or `pass`"
            ))),
        }
    }
}

/// Request payload for `POST /v1/sandboxes/<id>/snapshot`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SnapshotRequest {
    pub mode: SnapshotMode,
}

impl SnapshotRequest {
    pub fn new(mode: SnapshotMode) -> Self {
        Self { mode }
    }

    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("mode".into(), JsonValue::from(self.mode.as_str()));
        JsonValue::Object(obj)
    }
}

/// Response from `POST /v1/sandboxes/<id>/snapshot` or `RVRP` `SnapshotSandbox`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Snapshot {
    pub job_id: Option<JobId>,
    pub mode: Option<SnapshotMode>,
    pub snapshot_id: String,
    pub manifest_digest: String,
    pub captured_parts: Option<u8>,
}

/// Compatibility alias for [`Snapshot`].
pub type SnapshotResponse = Snapshot;

impl Snapshot {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        if let Some(id) = self.job_id {
            obj.insert("job_id".into(), JsonValue::from(id.to_string()));
        }
        if let Some(mode) = self.mode {
            obj.insert("mode".into(), JsonValue::from(mode.as_str()));
        }
        obj.insert(
            "snapshot_id".into(),
            JsonValue::from(self.snapshot_id.as_str()),
        );
        obj.insert(
            "manifest_digest".into(),
            JsonValue::from(self.manifest_digest.as_str()),
        );
        if let Some(parts) = self.captured_parts {
            obj.insert("captured_parts".into(), JsonValue::from(u64::from(parts)));
        }
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for snapshot response".into()))?;
        let job_id = match obj.get("job_id").and_then(JsonValue::as_str) {
            Some(s) => Some(parse_job_id(s).map_err(|e| Error::Protocol(e.to_string()))?),
            None => None,
        };
        let mode = match obj.get("mode").and_then(JsonValue::as_str) {
            Some(s) => Some(SnapshotMode::parse(s).map_err(|e| Error::Protocol(e.to_string()))?),
            None => None,
        };
        let manifest_digest = obj
            .get("manifest_digest")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| {
                Error::Protocol("missing `manifest_digest` in snapshot response".into())
            })?
            .to_owned();
        let snapshot_id = obj
            .get("snapshot_id")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| manifest_digest.clone());
        let captured_parts = match obj.get("captured_parts") {
            Some(v) if !v.is_null() => Some(
                v.as_u64()
                    .and_then(|n| u8::try_from(n).ok())
                    .ok_or_else(|| {
                        Error::Protocol("invalid `captured_parts` in snapshot response".into())
                    })?,
            ),
            _ => None,
        };
        Ok(Self {
            job_id,
            mode,
            snapshot_id,
            manifest_digest,
            captured_parts,
        })
    }
}

/// Response from control-plane `DELETE /v1/snapshots/<manifest_hex64>`.
///
/// Distinct from [`crate::registry::DeleteSnapshotResponse`], which models the registry's
/// `DELETE /v1/snapshots/<id>` payload (`{"deleted":true,"snapshot_id":"..."}`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiDeletedSnapshot {
    pub deleted: bool,
    pub manifest_digest: String,
}

impl ApiDeletedSnapshot {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("deleted".into(), JsonValue::from(self.deleted));
        obj.insert(
            "manifest_digest".into(),
            JsonValue::from(self.manifest_digest.as_str()),
        );
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for delete snapshot response".into())
        })?;
        let deleted = obj
            .get("deleted")
            .and_then(JsonValue::as_bool)
            .ok_or_else(|| {
                Error::Protocol("missing `deleted` in delete snapshot response".into())
            })?;
        let raw_digest = obj
            .get("manifest_digest")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| {
                Error::Protocol("missing `manifest_digest` in delete snapshot response".into())
            })?;
        let digest = parse_digest(raw_digest).map_err(|e| Error::Protocol(e.to_string()))?;
        Ok(Self {
            deleted,
            manifest_digest: encode_hex(&digest),
        })
    }

    /// Parse plain-text `deleted <manifest_hex64>\n` response returned when `Accept` is not JSON.
    pub fn from_text(text: &str) -> Result<Self> {
        let trimmed = text.trim();
        let rest = trimmed.strip_prefix("deleted ").ok_or_else(|| {
            Error::Protocol(format!(
                "unexpected plain-text delete snapshot response: `{trimmed}`"
            ))
        })?;
        let digest = parse_digest(rest.trim()).map_err(|e| Error::Protocol(e.to_string()))?;
        Ok(Self {
            deleted: true,
            manifest_digest: encode_hex(&digest),
        })
    }
}

/// Request payload for `POST /v1/sandboxes/<id>/fork`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ForkRequest {
    pub request_id: Option<RequestId>,
    pub tier: Option<JobTier>,
    pub preemption_outcome: Option<PreemptionOutcome>,
    pub wait_ready: Option<bool>,
}

impl ForkRequest {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_request_id(mut self, request_id: RequestId) -> Self {
        self.request_id = Some(request_id);
        self
    }

    pub fn with_tier(mut self, tier: JobTier) -> Self {
        self.tier = Some(tier);
        self
    }

    pub fn with_preemption_outcome(mut self, outcome: PreemptionOutcome) -> Self {
        self.preemption_outcome = Some(outcome);
        self
    }

    pub fn with_wait_ready(mut self, wait_ready: bool) -> Self {
        self.wait_ready = Some(wait_ready);
        self
    }

    /// Serialize this fork request to a JSON string.
    pub fn to_json_string(&self, request_id: RequestId) -> String {
        self.to_json_value(request_id).to_json_string()
    }

    pub(crate) fn to_json_value(&self, request_id: RequestId) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "request_id".into(),
            JsonValue::from(encode_hex(&request_id)),
        );
        if let Some(t) = self.tier {
            obj.insert("tier".into(), JsonValue::from(job_tier_str(t)));
        }
        if let Some(p) = self.preemption_outcome {
            obj.insert(
                "preemption_outcome".into(),
                JsonValue::from(preemption_outcome_str(p)),
            );
        }
        if let Some(w) = self.wait_ready {
            obj.insert("wait_ready".into(), JsonValue::from(w));
        }
        JsonValue::Object(obj)
    }
}

/// Polling options for [`Client::wait_for_exit`](crate::Client::wait_for_exit).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WaitOptions {
    pub poll_interval: Duration,
    pub timeout: Option<Duration>,
    /// When `false` (default), `wait_for_exit` returns immediately if the sandbox
    /// enters `region_blackout`. When `true`, polling continues until a terminal
    /// state (`exited`, `failed`, `missing`) or `timeout`.
    pub wait_through_blackout: bool,
}

impl Default for WaitOptions {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(50),
            timeout: None,
            wait_through_blackout: false,
        }
    }
}

impl WaitOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn wait_through_blackout(mut self, wait_through_blackout: bool) -> Self {
        self.wait_through_blackout = wait_through_blackout;
        self
    }
}
