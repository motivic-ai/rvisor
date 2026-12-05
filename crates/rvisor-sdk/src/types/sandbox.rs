use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use rvisor_protocol::constraints::{
    GpuRequirement, GuestArch, GuestOs, JobSchedulingConstraints, ResourceRange,
    fields as constraint_fields, from_f32_score, validate_region_name, vcpus_f32_to_millis,
};
use rvisor_protocol::{
    Attempt, Digest, ExitReason, JobId, JobRuntime, JobTier, PlacementEpoch, PreemptionOutcome,
    RequestId, WorkerId, format_worker_id,
};

use crate::buckets::CloudBucketMount;
use crate::error::{Error, Result};
use crate::json::{JsonNumber, JsonObject, JsonValue};
use crate::secrets::{SecretMount, validate_secret_name};
use crate::types::ids::{
    encode_hex, exit_reason_str, job_runtime_str, job_tier_str, parse_digest, parse_exit_reason,
    parse_job_id, parse_job_runtime, parse_job_tier, parse_preemption_outcome,
    preemption_outcome_str, validate_snapshot_id, worker_id_from_json,
};

/// Maximum number of ordered preference regions allowed in a multi-region fallback list (`#2902`).
pub const MAX_FALLBACK_REGIONS: usize = 16;

/// Validate an ordered multi-region preference list (`#2902`).
///
/// Enforces at most [`MAX_FALLBACK_REGIONS`] entries, no duplicates, and valid non-empty
/// region names without whitespace or control characters.
pub fn validate_regions(regions: &[String]) -> Result<()> {
    if regions.len() > MAX_FALLBACK_REGIONS {
        return Err(Error::InvalidInput(format!(
            "`regions` may contain at most {MAX_FALLBACK_REGIONS} entries, got {}",
            regions.len()
        )));
    }
    let mut seen = BTreeSet::new();
    for region in regions {
        if region.is_empty()
            || region
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(Error::InvalidInput(format!(
                "invalid region `{region}`: must be non-empty without whitespace or control characters"
            )));
        }
        validate_region_name(region)
            .map_err(|e| Error::InvalidInput(format!("invalid region `{region}`: {e}")))?;
        if !seen.insert(region.as_str()) {
            return Err(Error::InvalidInput(format!(
                "duplicate region `{region}` in `regions`"
            )));
        }
    }
    Ok(())
}

/// Request payload for `POST /v1/sandboxes` (cold create) and `POST /v1/snapshots/<snap_id>/clone`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CreateSandboxRequest {
    /// Optional 16-byte idempotency key sent in the `Idempotency-Key` HTTP header (never in JSON body).
    pub request_id: Option<RequestId>,
    /// Isolation runtime (`warden`, `bare`, or `vivid`).
    pub runtime: Option<JobRuntime>,
    /// Cold-boot spec digest (admin `bare` runtime only).
    pub spec_digest: Option<Digest>,
    pub image: Option<String>,
    /// Inline-spec command array (requires `image`).
    pub command: Option<Vec<String>>,
    /// Inline-spec environment variables (`KEY` -> `VALUE`, serialized as JSON object).
    pub env: Option<BTreeMap<String, String>>,
    /// Inline-spec guest terminal flag (`true` allocates a guest pty in the warden).
    pub tty: Option<bool>,
    pub tier: JobTier,
    pub within_ms: Option<u64>,
    pub preemption_outcome: Option<PreemptionOutcome>,
    pub egress_kbps: Option<u32>,
    pub deadline_unix_ms: Option<u64>,
    pub wait: Option<bool>,
    pub wait_timeout_ms: Option<u64>,
    /// Canonical `#794` scheduling constraints and resource bounds (`vcpus`, `ram_mib`, etc.).
    pub constraints: Option<JobSchedulingConstraints>,
    /// Ordered multi-region placement preference list (`#2902`).
    pub regions: Vec<String>,
    /// When `true`, allow automatic placement fallback across `regions` (`#2902`).
    pub region_fallback: Option<bool>,
    /// Per-sandbox idle timeout in milliseconds before auto-pause triggers (`#2891`).
    pub idle_timeout_ms: Option<u64>,
    /// Whether the sandbox automatically pauses when idle (`#2891`).
    pub auto_pause: Option<bool>,
    /// Whether the sandbox automatically resumes on demand when stopped/paused (`#2891`).
    pub auto_resume: Option<bool>,
    /// Secrets mounted via the egress proxy (`#2896`).
    pub egress_secrets: Option<Vec<SecretMount>>,
    /// Names of tenant secrets injected as environment variables (`#2896`).
    pub env_secrets: Option<Vec<String>>,
    /// Cloud object-storage bucket mounts (`#2898`).
    pub bucket_mounts: Option<Vec<CloudBucketMount>>,
}

impl CreateSandboxRequest {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_request_id(mut self, request_id: RequestId) -> Self {
        self.request_id = Some(request_id);
        self
    }

    /// Set the isolation runtime (`warden`, `bare`, or `vivid`).
    pub fn with_runtime(mut self, runtime: JobRuntime) -> Self {
        self.runtime = Some(runtime);
        self
    }

    pub fn with_spec_digest(mut self, digest: Digest) -> Self {
        self.spec_digest = Some(digest);
        self
    }

    pub fn with_image(mut self, image: impl Into<String>) -> Self {
        self.image = Some(image.into());
        self
    }

    pub fn with_command<I, S>(mut self, command: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.command = Some(command.into_iter().map(Into::into).collect());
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

    pub fn with_egress_kbps(mut self, egress_kbps: u32) -> Self {
        self.egress_kbps = Some(egress_kbps);
        self
    }

    pub fn with_deadline_unix_ms(mut self, deadline_unix_ms: u64) -> Self {
        self.deadline_unix_ms = Some(deadline_unix_ms);
        self
    }

    pub fn with_wait(mut self, wait: bool) -> Self {
        self.wait = Some(wait);
        self
    }

    pub fn with_wait_timeout_ms(mut self, wait_timeout_ms: u64) -> Self {
        self.wait_timeout_ms = Some(wait_timeout_ms);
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

    /// Set ordered multi-region placement preferences (`#2902`).
    pub fn with_regions<I, S>(mut self, regions: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.regions = regions.into_iter().map(Into::into).collect();
        self
    }

    /// Enable or disable multi-region placement fallback (`#2902`).
    pub fn with_region_fallback(mut self, fallback: bool) -> Self {
        self.region_fallback = Some(fallback);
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

    pub fn with_idle_timeout_ms(mut self, idle_timeout_ms: u64) -> Self {
        self.idle_timeout_ms = Some(idle_timeout_ms);
        self
    }

    pub fn with_auto_pause(mut self, auto_pause: bool) -> Self {
        self.auto_pause = Some(auto_pause);
        self
    }

    pub fn with_auto_resume(mut self, auto_resume: bool) -> Self {
        self.auto_resume = Some(auto_resume);
        self
    }

    pub fn with_egress_secrets(mut self, secrets: Vec<SecretMount>) -> Self {
        self.egress_secrets = Some(secrets);
        self
    }

    pub fn with_egress_secret(mut self, secret: SecretMount) -> Self {
        self.egress_secrets
            .get_or_insert_with(Vec::new)
            .push(secret);
        self
    }

    pub fn with_env_secrets<I, S>(mut self, secret_names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.env_secrets = Some(secret_names.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_env_secret(mut self, secret_name: impl Into<String>) -> Self {
        self.env_secrets
            .get_or_insert_with(Vec::new)
            .push(secret_name.into());
        self
    }

    pub fn with_bucket_mounts(mut self, mounts: Vec<CloudBucketMount>) -> Self {
        self.bucket_mounts = Some(mounts);
        self
    }

    pub fn with_bucket_mount(mut self, mount: CloudBucketMount) -> Self {
        self.bucket_mounts.get_or_insert_with(Vec::new).push(mount);
        self
    }

    pub fn validate(&self) -> Result<()> {
        if self.within_ms.is_some() && self.tier != JobTier::Batch {
            return Err(Error::InvalidInput(
                "`within_ms` is only valid when tier is `batch`".into(),
            ));
        }
        let inline = self.command.is_some() || self.env.is_some() || self.tty.is_some();
        if inline {
            if self.image.as_deref().is_none_or(|s| s.trim().is_empty()) {
                return Err(Error::InvalidInput(
                    "`image` is required when `command`, `env`, or `tty` is set".into(),
                ));
            }
            if self.spec_digest.is_some() {
                return Err(Error::InvalidInput(
                    "`command`/`env`/`tty` cannot be combined with `spec_digest`".into(),
                ));
            }
        }
        if let Some(ref c) = self.constraints {
            c.validate()
                .map_err(|e| Error::InvalidInput(e.to_string()))?;
        }
        if !self.regions.is_empty() {
            validate_regions(&self.regions)?;
        }
        if let Some(ref secrets) = self.egress_secrets {
            for mount in secrets {
                mount.validate()?;
            }
        }
        if let Some(ref env_secrets) = self.env_secrets {
            for name in env_secrets {
                validate_secret_name(name)?;
            }
        }
        if let Some(ref mounts) = self.bucket_mounts {
            for mount in mounts {
                mount.validate()?;
            }
        }
        Ok(())
    }

    /// Validate and serialize this request to a JSON string.
    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        self.validate()?;

        let mut obj = JsonObject::new();
        if let Some(rt) = self.runtime {
            obj.insert("runtime".into(), JsonValue::from(job_runtime_str(rt)));
        }
        if let Some(d) = self.spec_digest {
            obj.insert("spec_digest".into(), JsonValue::from(encode_hex(&d)));
        }
        if let Some(ref img) = self.image {
            obj.insert("image".into(), JsonValue::from(img.as_str()));
        }
        if let Some(ref command) = self.command {
            obj.insert(
                "command".into(),
                JsonValue::Array(
                    command
                        .iter()
                        .map(|s| JsonValue::from(s.as_str()))
                        .collect(),
                ),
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
        if let Some(v) = self.egress_kbps {
            obj.insert("egress_kbps".into(), JsonValue::from(v));
        }
        if let Some(v) = self.deadline_unix_ms {
            obj.insert("deadline_unix_ms".into(), JsonValue::from(v));
        }
        if let Some(v) = self.wait {
            obj.insert("wait".into(), JsonValue::from(v));
        }
        if let Some(v) = self.wait_timeout_ms {
            obj.insert("wait_timeout_ms".into(), JsonValue::from(v));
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
        if !self.regions.is_empty() {
            obj.insert(
                "regions".into(),
                JsonValue::Array(
                    self.regions
                        .iter()
                        .map(|s| JsonValue::from(s.as_str()))
                        .collect(),
                ),
            );
        }
        if let Some(fallback) = self.region_fallback {
            obj.insert("region_fallback".into(), JsonValue::from(fallback));
        }
        if let Some(ms) = self.idle_timeout_ms {
            obj.insert("idle_timeout_ms".into(), JsonValue::from(ms));
        }
        if let Some(v) = self.auto_pause {
            obj.insert("auto_pause".into(), JsonValue::from(v));
        }
        if let Some(v) = self.auto_resume {
            obj.insert("auto_resume".into(), JsonValue::from(v));
        }
        if let Some(ref secrets) = self.egress_secrets {
            let mut arr = Vec::with_capacity(secrets.len());
            for mount in secrets {
                arr.push(mount.to_json_value()?);
            }
            obj.insert("egress_secrets".into(), JsonValue::Array(arr));
        }
        if let Some(ref env_secrets) = self.env_secrets {
            obj.insert(
                "env_secrets".into(),
                JsonValue::Array(
                    env_secrets
                        .iter()
                        .map(|s| JsonValue::from(s.as_str()))
                        .collect(),
                ),
            );
        }
        if let Some(ref mounts) = self.bucket_mounts {
            let mut arr = Vec::with_capacity(mounts.len());
            for mount in mounts {
                arr.push(mount.to_json_value()?);
            }
            obj.insert("bucket_mounts".into(), JsonValue::Array(arr));
        }
        Ok(JsonValue::Object(obj))
    }
}

/// Request payload for `POST /v1/sandboxes/<id>/resume`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ResumeSandboxRequest {
    /// Optional 16-byte idempotency key sent in the `Idempotency-Key` HTTP header.
    pub request_id: Option<RequestId>,
    /// Optional opaque `snap-*` snapshot ID; when omitted, resumes from `last_snapshot_id`.
    pub snapshot_id: Option<String>,
    pub wait: Option<bool>,
    pub wait_timeout_ms: Option<u64>,
}

impl ResumeSandboxRequest {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_request_id(mut self, request_id: RequestId) -> Self {
        self.request_id = Some(request_id);
        self
    }

    pub fn with_snapshot_id(mut self, snapshot_id: impl Into<String>) -> Self {
        self.snapshot_id = Some(snapshot_id.into());
        self
    }

    pub fn with_wait(mut self, wait: bool) -> Self {
        self.wait = Some(wait);
        self
    }

    pub fn with_wait_timeout_ms(mut self, wait_timeout_ms: u64) -> Self {
        self.wait_timeout_ms = Some(wait_timeout_ms);
        self
    }

    /// Validate and serialize this request to a JSON string.
    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        let mut obj = JsonObject::new();
        if let Some(ref snap) = self.snapshot_id {
            let valid = validate_snapshot_id(snap)?;
            obj.insert("snapshot_id".into(), JsonValue::from(valid));
        }
        if let Some(w) = self.wait {
            obj.insert("wait".into(), JsonValue::from(w));
        }
        if let Some(ms) = self.wait_timeout_ms {
            obj.insert("wait_timeout_ms".into(), JsonValue::from(ms));
        }
        Ok(JsonValue::Object(obj))
    }
}

/// Summary counters returned by unpaginated `GET /v1/sandboxes`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SandboxesSummary {
    pub total: u64,
    pub pending: u64,
    pub placed: u64,
    pub running: u64,
    pub stopped: u64,
    pub exited: u64,
}

impl SandboxesSummary {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("total".into(), JsonValue::from(self.total));
        obj.insert("pending".into(), JsonValue::from(self.pending));
        obj.insert("placed".into(), JsonValue::from(self.placed));
        obj.insert("running".into(), JsonValue::from(self.running));
        obj.insert("stopped".into(), JsonValue::from(self.stopped));
        obj.insert("exited".into(), JsonValue::from(self.exited));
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
            .ok_or_else(|| Error::Protocol("expected JSON object for sandboxes summary".into()))?;
        Ok(Self {
            total: obj.get("total").and_then(JsonValue::as_u64).unwrap_or(0),
            pending: obj.get("pending").and_then(JsonValue::as_u64).unwrap_or(0),
            placed: obj.get("placed").and_then(JsonValue::as_u64).unwrap_or(0),
            running: obj.get("running").and_then(JsonValue::as_u64).unwrap_or(0),
            stopped: obj.get("stopped").and_then(JsonValue::as_u64).unwrap_or(0),
            exited: obj.get("exited").and_then(JsonValue::as_u64).unwrap_or(0),
        })
    }
}

/// Query parameters for `GET /v1/sandboxes`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ListSandboxesQuery {
    pub state: Option<String>,
    pub limit: Option<u32>,
    pub cursor: Option<String>,
    pub after: Option<String>,
}

impl ListSandboxesQuery {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_state(mut self, state: impl Into<String>) -> Self {
        self.state = Some(state.into());
        self
    }

    pub fn with_limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }

    pub fn with_cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }

    pub fn with_after(mut self, after: impl Into<String>) -> Self {
        self.after = Some(after.into());
        self
    }

    pub(crate) fn to_path(&self) -> Result<String> {
        if self.cursor.is_some() && self.after.is_some() {
            return Err(Error::InvalidInput(
                "cannot specify both `cursor` and `after`".into(),
            ));
        }
        let mut params: Vec<String> = Vec::new();
        if let Some(ref state) = self.state {
            params.push(format!("state={state}"));
        }
        if let Some(limit) = self.limit {
            params.push(format!("limit={limit}"));
        }
        if let Some(ref cursor) = self.cursor {
            params.push(format!("cursor={cursor}"));
        }
        if let Some(ref after) = self.after {
            params.push(format!("after={after}"));
        }
        if params.is_empty() {
            Ok("/v1/sandboxes".to_owned())
        } else {
            Ok(format!("/v1/sandboxes?{}", params.join("&")))
        }
    }
}

/// Response from `GET /v1/sandboxes` (both unpaginated with `summary` and cursor-paginated).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SandboxListResponse {
    pub sandboxes: Vec<SandboxInfo>,
    pub summary: Option<SandboxesSummary>,
    pub limit: Option<u32>,
    pub next_cursor: Option<String>,
    pub watermark: Option<String>,
}

impl SandboxListResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "sandboxes".into(),
            JsonValue::Array(
                self.sandboxes
                    .iter()
                    .map(SandboxInfo::to_json_value)
                    .collect(),
            ),
        );
        if let Some(ref summary) = self.summary {
            obj.insert("summary".into(), summary.to_json_value());
        }
        if let Some(limit) = self.limit {
            obj.insert("limit".into(), JsonValue::from(limit));
        }
        if let Some(ref next_cursor) = self.next_cursor {
            obj.insert("next_cursor".into(), JsonValue::from(next_cursor.as_str()));
        }
        if let Some(ref watermark) = self.watermark {
            obj.insert("watermark".into(), JsonValue::from(watermark.as_str()));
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
            .ok_or_else(|| Error::Protocol("expected JSON object for /v1/sandboxes".into()))?;
        let sandboxes = obj
            .get("sandboxes")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `sandboxes` array in list response".into()))?
            .iter()
            .map(SandboxInfo::from_json_value)
            .collect::<Result<Vec<_>>>()?;
        let summary = obj
            .get("summary")
            .filter(|v| !v.is_null())
            .map(SandboxesSummary::from_json_value)
            .transpose()?;
        let limit = obj
            .get("limit")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let next_cursor = obj
            .get("next_cursor")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let watermark = obj
            .get("watermark")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        Ok(Self {
            sandboxes,
            summary,
            limit,
            next_cursor,
            watermark,
        })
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

/// Sandbox representation returned by create, resume, clone, get, list, and fork endpoints.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SandboxInfo {
    pub job_id: JobId,
    pub state: String,
    /// Isolation runtime (`warden`, `bare`, or `vivid`), if reported by the server.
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
    /// Region where the sandbox was actually placed after multi-region fallback (`#2902`).
    pub placed_region: Option<String>,
    pub spec_digest: Option<Digest>,
    /// Latest opaque `snap-*` snapshot ID recorded for this sandbox, if any.
    pub last_snapshot_id: Option<String>,
    pub exit: Option<SandboxExit>,
    pub idle_timeout_ms: Option<u64>,
    pub auto_pause: Option<bool>,
    pub auto_resume: Option<bool>,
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
        if let Some(ref placed_region) = self.placed_region {
            obj.insert(
                "placed_region".into(),
                JsonValue::from(placed_region.as_str()),
            );
        }
        if let Some(d) = self.spec_digest {
            obj.insert("spec_digest".into(), JsonValue::from(encode_hex(&d)));
        }
        if let Some(ref snap) = self.last_snapshot_id {
            obj.insert("last_snapshot_id".into(), JsonValue::from(snap.as_str()));
        }
        if let Some(ref exit) = self.exit {
            obj.insert("exit".into(), exit.to_json_value());
        }
        if let Some(ms) = self.idle_timeout_ms {
            obj.insert("idle_timeout_ms".into(), JsonValue::from(ms));
        }
        if let Some(v) = self.auto_pause {
            obj.insert("auto_pause".into(), JsonValue::from(v));
        }
        if let Some(v) = self.auto_resume {
            obj.insert("auto_resume".into(), JsonValue::from(v));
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
        let placed_region = obj
            .get("placed_region")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let spec_digest = match obj.get("spec_digest").and_then(JsonValue::as_str) {
            Some(s) if !s.is_empty() => {
                Some(parse_digest(s).map_err(|e| Error::Protocol(e.to_string()))?)
            }
            _ => None,
        };
        let last_snapshot_id = match obj.get("last_snapshot_id") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) if s.trim().is_empty() => None,
            Some(JsonValue::String(s)) => {
                validate_snapshot_id(s).map_err(|e| Error::Protocol(e.to_string()))?;
                Some(s.clone())
            }
            Some(_) => {
                return Err(Error::Protocol(
                    "invalid `last_snapshot_id` in sandbox response: expected string".into(),
                ));
            }
        };
        let exit = match obj.get("exit") {
            Some(v) if !v.is_null() => Some(SandboxExit::from_json_value(v)?),
            _ => None,
        };
        let idle_timeout_ms = obj.get("idle_timeout_ms").and_then(JsonValue::as_u64);
        let auto_pause = obj.get("auto_pause").and_then(JsonValue::as_bool);
        let auto_resume = obj.get("auto_resume").and_then(JsonValue::as_bool);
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
            placed_region,
            spec_digest,
            last_snapshot_id,
            exit,
            idle_timeout_ms,
            auto_pause,
            auto_resume,
        })
    }
}

/// Uniform response returned by `DELETE` endpoints (`{"deleted": true, "id": "..."}`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeleteResponse {
    pub deleted: bool,
    pub id: String,
}

impl DeleteResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("deleted".into(), JsonValue::from(self.deleted));
        obj.insert("id".into(), JsonValue::from(self.id.as_str()));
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
            .ok_or_else(|| Error::Protocol("expected JSON object for delete response".into()))?;
        let deleted = obj
            .get("deleted")
            .and_then(JsonValue::as_bool)
            .ok_or_else(|| Error::Protocol("missing `deleted` in delete response".into()))?;
        let id = obj
            .get("id")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Protocol("missing `id` in delete response".into()))?
            .to_owned();
        Ok(Self { deleted, id })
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
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub workdir: Option<String>,
    pub timeout_ms: Option<u64>,
    pub snapshot: bool,
}

impl ExecRequest {
    pub fn new(command: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            command: command.into_iter().map(Into::into).collect(),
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
        if self.command.is_empty() {
            return Err(Error::InvalidInput(
                "exec `command` must not be empty".into(),
            ));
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
            "command".into(),
            JsonValue::Array(
                self.command
                    .iter()
                    .cloned()
                    .map(JsonValue::String)
                    .collect(),
            ),
        );
        if !self.env.is_empty() {
            let mut env_obj = JsonObject::new();
            for (k, v) in &self.env {
                env_obj.insert(k.clone(), JsonValue::String(v.clone()));
            }
            obj.insert("env".into(), JsonValue::Object(env_obj));
        }
        if let Some(ref w) = self.workdir {
            obj.insert("workdir".into(), JsonValue::String(w.clone()));
        }
        if let Some(ms) = self.timeout_ms {
            obj.insert("timeout_ms".into(), JsonValue::from(ms));
        }
        if self.snapshot {
            obj.insert("snapshot".into(), JsonValue::Bool(true));
        }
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
        let snapshot_id = obj
            .get("snapshot_id")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Protocol("missing `snapshot_id` in snapshot response".into()))?
            .to_owned();
        Ok(Self {
            job_id,
            mode,
            snapshot_id,
        })
    }
}

/// Request payload for `POST /v1/sandboxes/<id>/fork`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ForkRequest {
    /// Optional 16-byte idempotency key sent in the `Idempotency-Key` HTTP header (never in JSON body).
    pub request_id: Option<RequestId>,
    pub tier: Option<JobTier>,
    pub preemption_outcome: Option<PreemptionOutcome>,
    pub wait: Option<bool>,
    pub wait_timeout_ms: Option<u64>,
    pub vcpus: Option<f32>,
    pub vcpus_limit: Option<f32>,
    pub ram_mib: Option<u32>,
    pub ram_mib_limit: Option<u32>,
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

    pub fn with_wait(mut self, wait: bool) -> Self {
        self.wait = Some(wait);
        self
    }

    pub fn with_wait_timeout_ms(mut self, wait_timeout_ms: u64) -> Self {
        self.wait_timeout_ms = Some(wait_timeout_ms);
        self
    }

    pub fn with_vcpus(mut self, vcpus: f32) -> Self {
        self.vcpus = Some(vcpus);
        self
    }

    pub fn with_vcpus_limit(mut self, vcpus_limit: f32) -> Self {
        self.vcpus_limit = Some(vcpus_limit);
        self
    }

    pub fn with_ram_mib(mut self, ram_mib: u32) -> Self {
        self.ram_mib = Some(ram_mib);
        self
    }

    pub fn with_ram_mib_limit(mut self, ram_mib_limit: u32) -> Self {
        self.ram_mib_limit = Some(ram_mib_limit);
        self
    }

    /// Serialize this fork request to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        if let Some(t) = self.tier {
            obj.insert("tier".into(), JsonValue::from(job_tier_str(t)));
        }
        if let Some(p) = self.preemption_outcome {
            obj.insert(
                "preemption_outcome".into(),
                JsonValue::from(preemption_outcome_str(p)),
            );
        }
        if let Some(w) = self.wait {
            obj.insert("wait".into(), JsonValue::from(w));
        }
        if let Some(ms) = self.wait_timeout_ms {
            obj.insert("wait_timeout_ms".into(), JsonValue::from(ms));
        }
        if let Some(v) = self.vcpus {
            obj.insert(
                "vcpus".into(),
                JsonValue::Number(JsonNumber::Float(f64::from(v))),
            );
        }
        if let Some(v) = self.vcpus_limit {
            obj.insert(
                "vcpus_limit".into(),
                JsonValue::Number(JsonNumber::Float(f64::from(v))),
            );
        }
        if let Some(v) = self.ram_mib {
            obj.insert("ram_mib".into(), JsonValue::from(v));
        }
        if let Some(v) = self.ram_mib_limit {
            obj.insert("ram_mib_limit".into(), JsonValue::from(v));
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
