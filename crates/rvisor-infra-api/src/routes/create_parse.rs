use std::collections::BTreeSet;

use rvisor_blob::{
    MAX_SPEC_PATH_BYTES, MAX_SPEC_SECRET_HOST_BYTES, MAX_SPEC_SECRET_HOSTS,
    MAX_SPEC_SECRET_NAME_BYTES, MAX_SPEC_SECRET_REFS, MAX_SPEC_USER_BYTES, MAX_SPEC_VOLUME_MOUNTS,
    SecretRefSpec, VolumeMountSpec,
};
use rvisor_infra_log::{MAX_BATCH_WITHIN_MS, MIN_BATCH_WITHIN_MS};
use rvisor_protocol::constraints::{JobSchedulingConstraints, fields as constraint_fields};
use rvisor_protocol::{CreateMode, Digest, JobId, JobKind, JobRuntime, JobTier, PreemptionOutcome};

use crate::bucket_mounts::{
    ApiCloudBucketMount, parse::parse_bucket_mounts_from_create, validate_bucket_mounts,
};
use crate::constraints::parse_scheduling_constraints_json;
use crate::http::{HttpRequest, parse_bool_str};
use crate::idle_pause::IdlePausePolicy;
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::spec::{InlineSpec, parse_argv, parse_env};

use super::attach_query::runtime_resumable;
use super::parse_helpers::{
    parse_digest, parse_job_kind, parse_job_runtime, parse_job_tier, parse_preemption_outcome,
};
use super::{
    DEFAULT_CPU_MILLIS, DEFAULT_DEADLINE_OFFSET_MS, DEFAULT_EGRESS_KBPS, DEFAULT_MEMORY_MIB,
    DEFAULT_TENANT_ID, VIVID_NO_POLICY, VIVID_NO_PORTS, default_preemption,
};

pub(super) struct ParsedCreate {
    pub(super) kind: JobKind,
    pub(super) runtime: JobRuntime,
    pub(super) tenant_id: u64,
    pub(super) explicit_tenant_id: bool,
    pub(super) mode: CreateMode,
    pub(super) job_id: Option<JobId>,
    pub(super) spec_digest: Digest,
    pub(super) manifest_digest: Digest,
    /// `image` is always kept; it names what to run when `inline_given` (for `rvisor` when
    /// `command`, `env` or `tty` is present; for `vivid` whenever `image` is present).
    pub(super) inline: InlineSpec,
    /// Inline spec composition is requested (`command`/`env`/`tty`/`cwd`/`user`/`export_root`/
    /// `volume_mounts`/`secret_refs`/`bucket_mounts` with `image` on `rvisor`, or `image` on `vivid`).
    pub(super) inline_given: bool,
    /// `true` when the caller supplied `image_id` explicitly (must resolve or return 404).
    pub(super) image_id_explicit: bool,
    pub(super) tier: JobTier,
    pub(super) within_ms: Option<Result<u64, String>>,
    pub(super) preemption_outcome: PreemptionOutcome,
    pub(super) explicit_preemption_outcome: bool,
    pub(super) cpu_millis: u32,
    pub(super) memory_mib: u32,
    pub(super) egress_kbps: u32,
    pub(super) deadline_unix_ms: Option<u64>,
    pub(super) wait_ready: Option<bool>,
    pub(super) wait_timeout_ms: Option<u64>,
    pub(super) scheduling_constraints: Option<JobSchedulingConstraints>,
    pub(super) explicit_vcpus: bool,
    pub(super) explicit_ram_mib: bool,
    pub(super) idle_policy: Option<IdlePausePolicy>,
    pub(super) bucket_mounts: Vec<ApiCloudBucketMount>,
    /// Explicit opt-in to cross-driver-version GPU snapshot resume (default `false`, #1778).
    pub(super) allow_gpu_cross_driver_resume: bool,
    pub(super) regions: Vec<String>,
    pub(super) region_fallback: bool,
    pub(super) mesh_names: Vec<String>,
    pub(super) explicit_mesh_ids: Vec<u64>,
    /// Optional curated Vivid CPU generation tag (`#2156`).
    pub(super) vivid_cpu_tag: Option<String>,
}

impl Default for ParsedCreate {
    fn default() -> Self {
        Self {
            kind: JobKind::Sandbox,
            runtime: JobRuntime::Rvisor,
            tenant_id: DEFAULT_TENANT_ID,
            explicit_tenant_id: false,
            mode: CreateMode::Create,
            job_id: None,
            spec_digest: [0u8; 32],
            manifest_digest: [0u8; 32],
            inline: InlineSpec::default(),
            inline_given: false,
            image_id_explicit: false,
            tier: JobTier::OnDemand,
            within_ms: None,
            preemption_outcome: PreemptionOutcome::Move,
            explicit_preemption_outcome: false,
            cpu_millis: DEFAULT_CPU_MILLIS,
            memory_mib: DEFAULT_MEMORY_MIB,
            egress_kbps: DEFAULT_EGRESS_KBPS,
            deadline_unix_ms: None,
            wait_ready: None,
            wait_timeout_ms: None,
            scheduling_constraints: None,
            explicit_vcpus: false,
            explicit_ram_mib: false,
            idle_policy: None,
            bucket_mounts: Vec::new(),
            allow_gpu_cross_driver_resume: false,
            regions: Vec::new(),
            region_fallback: false,
            mesh_names: Vec::new(),
            explicit_mesh_ids: Vec::new(),
            vivid_cpu_tag: None,
        }
    }
}

#[derive(Debug)]
pub(super) enum CreateParseError {
    InvalidRequest(String),
    InvalidJobKind(String),
    UnsupportedJobKind(String),
}

impl From<String> for CreateParseError {
    fn from(msg: String) -> Self {
        Self::InvalidRequest(msg)
    }
}

pub(super) fn parse_create_request(req: &HttpRequest) -> Result<ParsedCreate, CreateParseError> {
    let mut out = ParsedCreate::default();

    if req.query_param("stream_shell").is_some() {
        return Err(CreateParseError::InvalidRequest(
            "`stream_shell` is not supported on POST /v1/sandboxes; use GET /v1/sandboxes/<id>/attach"
                .to_owned(),
        ));
    }

    let body_str = std::str::from_utf8(&req.body)
        .map_err(|_| {
            CreateParseError::InvalidRequest("request body must be valid UTF-8".to_owned())
        })?
        .trim();

    if !body_str.is_empty() {
        parse_create_json(body_str, &mut out)?;
    }

    if out.runtime == JobRuntime::Vivid {
        let mut seen = BTreeSet::new();
        for (key, _) in req.query_pairs() {
            if !matches!(key, "wait" | "wait_timeout_ms") {
                return Err(
                    format!("runtime `vivid` does not take the query parameter `{key}`").into(),
                );
            }
            if !seen.insert(key) {
                return Err(
                    format!("runtime `vivid` takes the query parameter `{key}` once").into(),
                );
            }
        }
        let policy = (out.egress_kbps != 0).then_some(("network_policy", None));
        validate_sandbox_create(
            out.runtime,
            false,
            out.explicit_preemption_outcome
                .then_some(out.preemption_outcome),
            policy.into_iter(),
        )?;
    }

    if let Some(wait_q) = req.query_param("wait") {
        set_wait_option(
            out.runtime,
            &mut out.wait_ready,
            parse_bool_str(wait_q, "wait")?,
            "wait",
        )?;
    }
    if let Some(timeout_q) = req.query_param("wait_timeout_ms") {
        let timeout = timeout_q.trim().parse::<u64>().map_err(|_| {
            CreateParseError::InvalidRequest(format!("invalid wait_timeout_ms `{timeout_q}`"))
        })?;
        set_wait_option(
            out.runtime,
            &mut out.wait_timeout_ms,
            timeout,
            "wait_timeout_ms",
        )?;
    }

    if out.inline_given && out.spec_digest != [0u8; 32] {
        return Err(CreateParseError::InvalidRequest(
            "`command`, `env` and `tty` cannot be combined with `spec_digest`".to_owned(),
        ));
    }

    Ok(out)
}

fn set_wait_option<T: PartialEq>(
    runtime: JobRuntime,
    slot: &mut Option<T>,
    value: T,
    key: &str,
) -> Result<(), String> {
    if runtime == JobRuntime::Vivid && slot.as_ref().is_some_and(|old| old != &value) {
        return Err(format!(
            "runtime `vivid` received conflicting values for `{key}`"
        ));
    }
    *slot = Some(value);
    Ok(())
}

pub(super) fn validate_runtime_create(parsed: &mut ParsedCreate) -> Result<(), String> {
    match parsed.runtime {
        JobRuntime::Rvisor | JobRuntime::Vivid => {}
        JobRuntime::Bare => {
            if parsed.mode == CreateMode::Resume || parsed.manifest_digest != [0u8; 32] {
                return Err(
                    "a `bare` job has no snapshot: it cannot be resumed or start from a manifest"
                        .to_owned(),
                );
            }
            if parsed.spec_digest == [0u8; 32] {
                return Err("a `bare` job needs `spec_digest` naming its cold-boot spec".to_owned());
            }
            if parsed.explicit_tenant_id {
                return Err("a `bare` job belongs to the operator: omit `tenant_id`".to_owned());
            }
            if parsed.explicit_preemption_outcome
                && parsed.preemption_outcome != PreemptionOutcome::Terminate
            {
                return Err(
                    "a `bare` job cannot be moved or stopped: `preemption_outcome` is `terminate`"
                        .to_owned(),
                );
            }
            if parsed.idle_policy.is_some() {
                return Err(
                    "a `bare` job has no snapshot: it cannot use `auto_pause` or `auto_resume`"
                        .to_owned(),
                );
            }
        }
    }

    if !parsed.explicit_preemption_outcome {
        parsed.preemption_outcome = default_preemption(parsed.runtime);
    }
    validate_bucket_mounts(&parsed.bucket_mounts, parsed.runtime)?;
    Ok(())
}

/// `batch_start_deadline_unix_ms` for a create accepted at `now_ms`: `now_ms + within_ms` for
/// `JobTier::Batch`, `0` for every other tier.
pub(crate) fn batch_start_deadline(
    tier: JobTier,
    within_ms: Option<Result<u64, String>>,
    now_ms: u64,
) -> Result<u64, String> {
    match (tier, within_ms) {
        (JobTier::Batch, None) => Err("`within_ms` is required when tier is `batch`".to_owned()),
        (JobTier::Batch, Some(Err(msg))) => Err(msg),
        (JobTier::Batch, Some(Ok(ms)))
            if (MIN_BATCH_WITHIN_MS..=MAX_BATCH_WITHIN_MS).contains(&ms) =>
        {
            Ok(now_ms.saturating_add(ms))
        }
        (JobTier::Batch, Some(Ok(_))) => Err(format!(
            "`within_ms` must be between {MIN_BATCH_WITHIN_MS} and {MAX_BATCH_WITHIN_MS}"
        )),
        (JobTier::OnDemand | JobTier::Spot, Some(_)) => {
            Err("`within_ms` is only valid when tier is `batch`".to_owned())
        }
        (JobTier::OnDemand | JobTier::Spot, None) => Ok(0),
    }
}

/// `deadline_unix_ms` for a create accepted at `now_ms`.
///
/// Batch jobs may wait until `batch_start_deadline_unix_ms` before placement, so omitting
/// `deadline_unix_ms` gives them `DEFAULT_DEADLINE_OFFSET_MS` of start-up budget after that
/// start deadline rather than after `now_ms`. An explicit `deadline_unix_ms` earlier than
/// `batch_start_deadline_unix_ms` is rejected.
pub(crate) fn create_deadline(
    tier: JobTier,
    explicit_deadline_unix_ms: Option<u64>,
    batch_start_deadline_unix_ms: u64,
    now_ms: u64,
) -> Result<u64, String> {
    match tier {
        JobTier::Batch => match explicit_deadline_unix_ms {
            Some(d) if d < batch_start_deadline_unix_ms => {
                Err("`deadline_unix_ms` cannot precede `batch_start_deadline_unix_ms`".to_owned())
            }
            Some(d) => Ok(d),
            None => Ok(batch_start_deadline_unix_ms.saturating_add(DEFAULT_DEADLINE_OFFSET_MS)),
        },
        JobTier::OnDemand | JobTier::Spot => Ok(explicit_deadline_unix_ms
            .unwrap_or_else(|| now_ms.saturating_add(DEFAULT_DEADLINE_OFFSET_MS))),
    }
}

impl ParsedCreate {
    fn parse_constraints(&mut self, obj: &JsonObject) -> Result<(), String> {
        if let Some(constraints) = parse_scheduling_constraints_json(obj)? {
            self.explicit_vcpus = get_non_null(obj, constraint_fields::VCPUS).is_some()
                || get_non_null(obj, constraint_fields::VCPUS_LIMIT).is_some();
            self.explicit_ram_mib = get_non_null(obj, constraint_fields::RAM_MIB).is_some()
                || get_non_null(obj, constraint_fields::RAM_MIB_LIMIT).is_some();
            self.scheduling_constraints = Some(constraints);
        }
        Ok(())
    }
}

pub(crate) fn validate_sandbox_create<'a>(
    runtime: JobRuntime,
    from_checkpoint: bool,
    preemption: Option<PreemptionOutcome>,
    fields: impl Iterator<Item = (&'a str, Option<&'a JsonObject>)>,
) -> Result<(), String> {
    if from_checkpoint {
        runtime_resumable(runtime)?;
    }
    if runtime == JobRuntime::Vivid {
        if matches!(
            preemption,
            Some(PreemptionOutcome::Stop | PreemptionOutcome::Move)
        ) {
            return Err(
                "runtime `vivid` cannot use preemption outcomes `stop` or `move`".to_owned(),
            );
        }
        for (key, object) in fields {
            let refusal = match key {
                "port" | "ports" | "exposed_ports" | "encrypted_ports" | "unencrypted_ports"
                | "h2_ports" | "tunnel" | "tunnels" | "ingress" | "ingress_routes" | "alias"
                | "name" | "hostname" => VIVID_NO_PORTS,
                "network_policy" | "net_policy" | "egress_policy" | "network_id" => VIVID_NO_POLICY,
                "mesh" | "meshes" | "mesh_ids" | "mesh_memberships" => {
                    "runtime `vivid` does not support mesh memberships"
                }
                "gpu" | "gpus" => "runtime `vivid` does not support gpu requests",
                "volumes" | "volume_mounts" => "runtime `vivid` does not support volumes",
                "mounts" | "bucket_mounts" => {
                    "runtime `vivid` does not support cloud bucket mounts"
                }
                "spec" | "spec_digest" | "image_digest" | "command" | "argv" | "env" | "tty"
                | "stream_shell" => {
                    return Err(format!(
                        "runtime `vivid` selects its root only with `image` in this slice and does not take `{key}`"
                    ));
                }
                "manifest" | "snapshot_digest" | "preemption" => {
                    let canonical = if key == "preemption" {
                        "preemption_outcome"
                    } else {
                        "manifest_digest"
                    };
                    return Err(format!(
                        "runtime `vivid` does not take `{key}`; use `{canonical}`"
                    ));
                }
                "vcpus" | "ram_mib" => {
                    if let Some((member, _)) = object
                        .and_then(|obj| obj.iter().find(|(k, v)| *k != "requested" && !v.is_null()))
                    {
                        return Err(format!("runtime `vivid` does not take `{key}.{member}`"));
                    }
                    continue;
                }
                "runtime" | "kind" | "tenant_id" | "image" | "tier" | "within_ms"
                | "deadline_unix_ms" | "preemption_outcome" | "wait" | "wait_timeout_ms"
                | "sensitive" | "egress_kbps" | "cpu_tag" | "manifest_digest" | "mode" => continue,
                _ => return Err(format!("runtime `vivid` does not take `{key}`")),
            };
            return Err(refusal.to_owned());
        }
    }
    Ok(())
}

fn is_allowed_create_field(key: &str, runtime: JobRuntime) -> bool {
    matches!(
        key,
        "runtime"
            | "kind"
            | "tenant_id"
            | "image"
            | "image_id"
            | "command"
            | "env"
            | "tty"
            | "cwd"
            | "user"
            | "export_root"
            | "volume_mounts"
            | "secret_refs"
            | "egress_secrets"
            | "env_secrets"
            | "tier"
            | "within_ms"
            | "preemption_outcome"
            | "egress_kbps"
            | "deadline_unix_ms"
            | "wait"
            | "wait_timeout_ms"
            | "idle_timeout_ms"
            | "auto_pause"
            | "auto_resume"
            | "mounts"
            | "bucket_mounts"
            | "regions"
            | "fallback_regions"
            | "region_fallback"
            | "region_policy"
            | "meshes"
            | "mesh_ids"
            | "scheduling_constraints"
            | constraint_fields::ARCH
            | constraint_fields::OS
            | constraint_fields::CPU_CAPS
            | constraint_fields::CPU_PERF
            | constraint_fields::CPU_CLASS
            | constraint_fields::GPU
            | constraint_fields::REGION
            | constraint_fields::VCPUS
            | constraint_fields::VCPUS_LIMIT
            | constraint_fields::RAM_MIB
            | constraint_fields::RAM_MIB_LIMIT
            | constraint_fields::DISK_MIB
            | constraint_fields::SENSITIVE
    ) || (key == "spec_digest" && runtime == JobRuntime::Bare)
        || (key == "cpu_tag" && runtime == JobRuntime::Vivid)
}

pub(super) fn parse_create_json(
    body: &str,
    out: &mut ParsedCreate,
) -> Result<(), CreateParseError> {
    let val = parse_json(body).map_err(|e| format!("invalid JSON: {e}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "create body must be a JSON object".to_owned())?;

    if let Some(v) = get_non_null(obj, "runtime") {
        let s = v.as_str().ok_or_else(|| {
            "`runtime` must be a string (`rvisor`, `vivid`, or `bare`)".to_owned()
        })?;
        out.runtime = parse_job_runtime(s)?;
    }

    // Reject unknown, removed, or no-op fields strictly.
    if let Some(key) = obj
        .keys()
        .find(|k| !is_allowed_create_field(k.as_str(), out.runtime))
    {
        return Err(CreateParseError::InvalidRequest(format!(
            "unknown or unsupported create field `{key}`"
        )));
    }

    if get_non_null(obj, constraint_fields::GPU).is_some() {
        if out.runtime == JobRuntime::Vivid {
            return Err("runtime `vivid` does not support gpu requests"
                .to_owned()
                .into());
        }
        for (field, allowed) in [
            ("runtime", &["rvisor"][..]),
            ("kind", &["sandbox", "function"][..]),
        ] {
            if let Some(value) = get_non_null(obj, field).and_then(JsonValue::as_str)
                && !allowed.iter().any(|s| s.eq_ignore_ascii_case(value.trim()))
            {
                return Err(format!("gpu requires {field} to be {}", allowed.join(" or ")).into());
            }
        }
    }
    if let Some(v) = get_non_null(obj, "kind") {
        let Some(s) = v.as_str() else {
            return Err(CreateParseError::InvalidJobKind(
                "`kind` must be a string (`sandbox`)".to_owned(),
            ));
        };
        out.kind = parse_job_kind(s, out.runtime)?;
    }
    validate_sandbox_create(
        out.runtime,
        false,
        None,
        obj.iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, v)| (k.as_str(), v.as_object())),
    )?;
    if let Some(v) = get_non_null(obj, "tenant_id") {
        out.tenant_id = v
            .as_u64()
            .ok_or_else(|| "`tenant_id` must be an unsigned integer".to_owned())?;
        out.explicit_tenant_id = true;
    }
    if out.runtime == JobRuntime::Bare
        && let Some(v) = get_non_null(obj, "spec_digest")
    {
        let s = v
            .as_str()
            .ok_or_else(|| "`spec_digest` must be a 64-char hex string".to_owned())?;
        out.spec_digest = parse_digest(s, "spec_digest")?;
    }
    if out.runtime == JobRuntime::Vivid
        && let Some(v) = get_non_null(obj, "cpu_tag")
    {
        let s = v
            .as_str()
            .ok_or_else(|| "`cpu_tag` must be a string".to_owned())?;
        rvisor_protocol::validate_vivid_cpu_tag(s).map_err(|_| {
            "invalid `cpu_tag`: expected 1..=64 ASCII `[a-z0-9._-]` characters".to_owned()
        })?;
        out.vivid_cpu_tag = Some(s.to_owned());
    }
    if let Some(v) = get_non_null(obj, "image") {
        let s = v
            .as_str()
            .ok_or_else(|| "`image` must be a string".to_owned())?;
        out.inline.image = Some(s.to_owned());
        if out.runtime == JobRuntime::Vivid {
            out.inline_given = true;
        }
    }
    if let Some(v) = get_non_null(obj, "image_id") {
        if out.inline.image.is_some() {
            return Err("cannot specify both `image` and `image_id`"
                .to_owned()
                .into());
        }
        let s = v
            .as_str()
            .ok_or_else(|| "`image_id` must be a string".to_owned())?;
        if s.is_empty() {
            return Err("`image_id` must not be empty".to_owned().into());
        }
        out.inline.image = Some(s.to_owned());
        out.image_id_explicit = true;
        if out.runtime == JobRuntime::Vivid {
            out.inline_given = true;
        }
    }
    if let Some(v) = get_non_null(obj, "command") {
        out.inline.argv = parse_argv(v)?;
        out.inline_given = true;
    }
    if let Some(v) = get_non_null(obj, "env") {
        out.inline.env = parse_env(v)?;
        out.inline_given = true;
    }
    if let Some(v) = get_non_null(obj, "tty") {
        out.inline.tty = v
            .as_bool()
            .ok_or_else(|| "`tty` must be a boolean".to_owned())?;
        out.inline_given = true;
    }
    if let Some(v) = get_non_null(obj, "cwd") {
        let cwd = parse_spec_path_field(v, "cwd", false)?;
        out.inline.cwd = Some(cwd);
        out.inline_given = true;
    }
    if let Some(v) = get_non_null(obj, "user") {
        let user = parse_spec_user_field(v)?;
        out.inline.user = Some(user);
        out.inline_given = true;
    }
    if let Some(v) = get_non_null(obj, "export_root") {
        out.inline.export_root = v
            .as_bool()
            .ok_or_else(|| "`export_root` must be a boolean".to_owned())?;
        out.inline_given = true;
    }
    if let Some(v) = get_non_null(obj, "volume_mounts") {
        let mounts = parse_volume_mounts_field(v)?;
        if !mounts.is_empty() {
            out.inline.volume_mounts = mounts;
            out.inline_given = true;
        }
    }
    let mut secret_refs = Vec::new();
    if let Some(v) = get_non_null(obj, "secret_refs") {
        secret_refs.extend(parse_secret_refs_field(v)?);
    }
    if let Some(v) = get_non_null(obj, "egress_secrets") {
        secret_refs.extend(parse_egress_secrets_field(v)?);
    }
    if let Some(v) = get_non_null(obj, "env_secrets") {
        secret_refs.extend(parse_env_secrets_field(v)?);
    }
    if secret_refs.len() > MAX_SPEC_SECRET_REFS {
        return Err(format!(
            "total secret references {} exceeds maximum {MAX_SPEC_SECRET_REFS}",
            secret_refs.len()
        )
        .into());
    }
    if !secret_refs.is_empty() {
        out.inline.secret_refs = secret_refs;
        if out.inline.image.is_some() {
            out.inline_given = true;
        }
    }
    if let Some(v) = get_non_null(obj, "tier") {
        let s = v
            .as_str()
            .ok_or_else(|| "`tier` must be a string".to_owned())?;
        out.tier = parse_job_tier(s)?;
    }
    if let Some(v) = get_non_null(obj, "within_ms") {
        out.within_ms = Some(
            v.as_u64()
                .ok_or_else(|| "`within_ms` must be an unsigned integer".to_owned()),
        );
    }
    if let Some(v) = get_non_null(obj, "preemption_outcome") {
        let s = v
            .as_str()
            .ok_or_else(|| "`preemption_outcome` must be a string".to_owned())?;
        out.preemption_outcome = parse_preemption_outcome(s)?;
        out.explicit_preemption_outcome = true;
    }
    if let Some(v) = get_non_null(obj, "egress_kbps") {
        out.egress_kbps = parse_json_u32(v, "egress_kbps")?;
    }
    if let Some(v) = get_non_null(obj, "deadline_unix_ms") {
        out.deadline_unix_ms = Some(
            v.as_u64()
                .ok_or_else(|| "`deadline_unix_ms` must be an unsigned integer".to_owned())?,
        );
    }
    if let Some(v) = get_non_null(obj, "wait") {
        let wait = v
            .as_bool()
            .ok_or_else(|| "`wait` must be a boolean".to_owned())?;
        set_wait_option(out.runtime, &mut out.wait_ready, wait, "wait")?;
    }
    if let Some(v) = get_non_null(obj, "wait_timeout_ms") {
        out.wait_timeout_ms = Some(
            v.as_u64()
                .ok_or_else(|| "`wait_timeout_ms` must be an unsigned integer".to_owned())?,
        );
    }
    if let Some(v) = get_non_null(obj, "allow_gpu_cross_driver_resume") {
        out.allow_gpu_cross_driver_resume = v
            .as_bool()
            .ok_or_else(|| "`allow_gpu_cross_driver_resume` must be a boolean".to_owned())?;
    }
    let idle_timeout_ms = match get_non_null(obj, "idle_timeout_ms") {
        Some(v) => Some(
            v.as_u64()
                .ok_or_else(|| "`idle_timeout_ms` must be an unsigned integer".to_owned())?,
        ),
        None => None,
    };
    let auto_pause = match get_non_null(obj, "auto_pause") {
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| "`auto_pause` must be a boolean".to_owned())?,
        ),
        None => None,
    };
    let auto_resume = match get_non_null(obj, "auto_resume") {
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| "`auto_resume` must be a boolean".to_owned())?,
        ),
        None => None,
    };
    out.idle_policy =
        IdlePausePolicy::from_create_fields(idle_timeout_ms, auto_pause, auto_resume)?;
    if let Some(sc_val) = get_non_null(obj, "scheduling_constraints") {
        let sc_obj = sc_val
            .as_object()
            .ok_or_else(|| "`scheduling_constraints` must be a JSON object".to_owned())?;
        out.parse_constraints(sc_obj)?;
    } else {
        out.parse_constraints(obj)?;
    }
    out.bucket_mounts = parse_bucket_mounts_from_create(obj)?;
    validate_bucket_mounts(&out.bucket_mounts, out.runtime)?;
    if !out.bucket_mounts.is_empty() {
        out.inline.bucket_mounts = out
            .bucket_mounts
            .iter()
            .map(ApiCloudBucketMount::to_spec)
            .collect();
        if out.inline.image.is_some() {
            out.inline_given = true;
        }
    }

    if let Some(v) = get_non_null(obj, "regions") {
        let arr = v
            .as_array()
            .ok_or_else(|| "`regions` must be an array of region strings".to_owned())?;
        for item in arr {
            let s = item
                .as_str()
                .ok_or_else(|| "`regions` elements must be strings".to_owned())?;
            if s.is_empty() {
                return Err("`regions` elements must be non-empty".to_owned().into());
            }
            if !out.regions.iter().any(|r| r == s) {
                out.regions.push(s.to_owned());
            }
        }
    }
    if let Some(v) = get_non_null(obj, "fallback_regions") {
        let arr = v
            .as_array()
            .ok_or_else(|| "`fallback_regions` must be an array of region strings".to_owned())?;
        for item in arr {
            let s = item
                .as_str()
                .ok_or_else(|| "`fallback_regions` elements must be strings".to_owned())?;
            if s.is_empty() {
                return Err("`fallback_regions` elements must be non-empty"
                    .to_owned()
                    .into());
            }
            if !out.regions.iter().any(|r| r == s) {
                out.regions.push(s.to_owned());
            }
        }
        if !arr.is_empty() {
            out.region_fallback = true;
        }
    }
    if let Some(v) = get_non_null(obj, "region_fallback") {
        out.region_fallback = v
            .as_bool()
            .ok_or_else(|| "`region_fallback` must be a boolean".to_owned())?;
    }
    if let Some(v) = get_non_null(obj, "region_policy") {
        let policy = v
            .as_str()
            .ok_or_else(|| "`region_policy` must be `pinned` or `fallback`".to_owned())?;
        match policy {
            "fallback" => out.region_fallback = true,
            "pinned" => out.region_fallback = false,
            _ => {
                return Err("`region_policy` must be `pinned` or `fallback`"
                    .to_owned()
                    .into());
            }
        }
    }
    if out.regions.len() > crate::region_fallback::MAX_FALLBACK_REGIONS {
        return Err(format!(
            "`regions` may contain at most {} entries",
            crate::region_fallback::MAX_FALLBACK_REGIONS
        )
        .into());
    }

    if let Some(v) = get_non_null(obj, "meshes") {
        let arr = v
            .as_array()
            .ok_or_else(|| "`meshes` must be an array of mesh names".to_owned())?;
        for item in arr {
            let s = item
                .as_str()
                .ok_or_else(|| "`meshes` elements must be strings".to_owned())?;
            out.mesh_names.push(s.to_owned());
        }
    }
    if let Some(v) = get_non_null(obj, "mesh_ids") {
        let arr = v
            .as_array()
            .ok_or_else(|| "`mesh_ids` must be an array of unsigned integers".to_owned())?;
        for item in arr {
            let id = item
                .as_u64()
                .ok_or_else(|| "`mesh_ids` elements must be unsigned 64-bit integers".to_owned())?;
            out.explicit_mesh_ids.push(id);
        }
    }
    Ok(())
}

fn parse_spec_path_field(
    val: &JsonValue,
    field: &str,
    reject_root: bool,
) -> Result<String, String> {
    let s = val
        .as_str()
        .ok_or_else(|| format!("`{field}` must be a string"))?;
    if s.is_empty() {
        return Err(format!("`{field}` must not be empty"));
    }
    if !s.starts_with('/') {
        return Err(format!(
            "`{field}` must be an absolute path starting with `/`"
        ));
    }
    if reject_root && s == "/" {
        return Err(format!("`{field}` must not be `/`"));
    }
    if s.len() > MAX_SPEC_PATH_BYTES {
        return Err(format!(
            "`{field}` length {} exceeds maximum {MAX_SPEC_PATH_BYTES} bytes",
            s.len()
        ));
    }
    if s.contains('\0') {
        return Err(format!("`{field}` must not contain NUL bytes"));
    }
    Ok(s.to_owned())
}

fn parse_spec_user_field(val: &JsonValue) -> Result<String, String> {
    let s = val
        .as_str()
        .ok_or_else(|| "`user` must be a string".to_owned())?;
    if s.is_empty() {
        return Err("`user` must not be empty".to_owned());
    }
    if s.len() > MAX_SPEC_USER_BYTES {
        return Err(format!(
            "`user` length {} exceeds maximum {MAX_SPEC_USER_BYTES} bytes",
            s.len()
        ));
    }
    if s.contains('\0') {
        return Err("`user` must not contain NUL bytes".to_owned());
    }
    Ok(s.to_owned())
}

fn parse_volume_mounts_field(val: &JsonValue) -> Result<Vec<VolumeMountSpec>, String> {
    let items = val
        .as_array()
        .ok_or_else(|| "`volume_mounts` must be a JSON array".to_owned())?;
    if items.len() > MAX_SPEC_VOLUME_MOUNTS {
        return Err(format!(
            "`volume_mounts` has {} entries, exceeding maximum {MAX_SPEC_VOLUME_MOUNTS}",
            items.len()
        ));
    }
    let mut seen_paths = BTreeSet::new();
    let mut mounts = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("`volume_mounts[{idx}]` must be a JSON object"))?;
        for key in obj.keys() {
            if !matches!(key.as_str(), "volume_id" | "path" | "read_only") {
                return Err(format!("unknown field `{key}` in `volume_mounts[{idx}]`"));
            }
        }
        let volume_id = get_non_null(obj, "volume_id")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| {
                format!("`volume_mounts[{idx}].volume_id` must be an unsigned integer")
            })?;
        let path_val = get_non_null(obj, "path")
            .ok_or_else(|| format!("`volume_mounts[{idx}].path` is required"))?;
        let path = parse_spec_path_field(path_val, &format!("volume_mounts[{idx}].path"), true)?;
        if !seen_paths.insert(path.clone()) {
            return Err(format!("duplicate volume mount path `{path}`"));
        }
        let read_only = match get_non_null(obj, "read_only") {
            None => false,
            Some(v) => v
                .as_bool()
                .ok_or_else(|| format!("`volume_mounts[{idx}].read_only` must be a boolean"))?,
        };
        mounts.push(VolumeMountSpec {
            volume_id,
            path,
            read_only,
        });
    }
    Ok(mounts)
}

fn validate_secret_ref_name(raw: &str, field: &str) -> Result<String, String> {
    if raw.is_empty() || raw.len() > MAX_SPEC_SECRET_NAME_BYTES || raw.contains('\0') {
        return Err(format!(
            "`{field}` must be 1..={MAX_SPEC_SECRET_NAME_BYTES} bytes without NUL"
        ));
    }
    Ok(raw.to_owned())
}

fn validate_secret_ref_env_var(raw: &str, field: &str) -> Result<String, String> {
    if raw.is_empty() || raw.len() > MAX_SPEC_SECRET_NAME_BYTES || raw.contains(['=', '\0']) {
        return Err(format!(
            "`{field}` must be 1..={MAX_SPEC_SECRET_NAME_BYTES} bytes without `=` or NUL"
        ));
    }
    Ok(raw.to_owned())
}

fn parse_allowed_hosts_list(val: &JsonValue, field: &str) -> Result<Vec<String>, String> {
    let items = val
        .as_array()
        .ok_or_else(|| format!("`{field}` must be an array of strings"))?;
    if items.len() > MAX_SPEC_SECRET_HOSTS {
        return Err(format!(
            "`{field}` has {} entries, exceeding maximum {MAX_SPEC_SECRET_HOSTS}",
            items.len()
        ));
    }
    let mut hosts = Vec::with_capacity(items.len());
    for item in items {
        let host = item
            .as_str()
            .ok_or_else(|| format!("`{field}` must contain only strings"))?;
        if host.is_empty()
            || host.len() > MAX_SPEC_SECRET_HOST_BYTES
            || host.bytes().any(|b| b <= 0x20 || b == 0x7F)
        {
            return Err(format!("invalid host pattern `{host}` in `{field}`"));
        }
        hosts.push(host.to_owned());
    }
    Ok(hosts)
}

fn parse_secret_refs_field(val: &JsonValue) -> Result<Vec<SecretRefSpec>, String> {
    let items = val
        .as_array()
        .ok_or_else(|| "`secret_refs` must be a JSON array".to_owned())?;
    if items.len() > MAX_SPEC_SECRET_REFS {
        return Err(format!(
            "`secret_refs` has {} entries, exceeding maximum {MAX_SPEC_SECRET_REFS}",
            items.len()
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("`secret_refs[{idx}]` must be a JSON object"))?;
        for key in obj.keys() {
            if !matches!(key.as_str(), "name" | "env_var" | "allowed_hosts") {
                return Err(format!(
                    "unknown or forbidden field `{key}` in `secret_refs[{idx}]` (secret values must never be passed inline)"
                ));
            }
        }
        let name = get_non_null(obj, "name")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| format!("`secret_refs[{idx}].name` must be a string"))?;
        let name = validate_secret_ref_name(name, &format!("secret_refs[{idx}].name"))?;
        let env_var = match get_non_null(obj, "env_var") {
            None => None,
            Some(v) => {
                let s = v
                    .as_str()
                    .ok_or_else(|| format!("`secret_refs[{idx}].env_var` must be a string"))?;
                Some(validate_secret_ref_env_var(
                    s,
                    &format!("secret_refs[{idx}].env_var"),
                )?)
            }
        };
        let allowed_hosts = match get_non_null(obj, "allowed_hosts") {
            None => Vec::new(),
            Some(v) => parse_allowed_hosts_list(v, &format!("secret_refs[{idx}].allowed_hosts"))?,
        };
        out.push(SecretRefSpec {
            name,
            env_var,
            allowed_hosts,
        });
    }
    Ok(out)
}

fn parse_egress_secrets_field(val: &JsonValue) -> Result<Vec<SecretRefSpec>, String> {
    let items = val
        .as_array()
        .ok_or_else(|| "`egress_secrets` must be a JSON array".to_owned())?;
    if items.len() > MAX_SPEC_SECRET_REFS {
        return Err(format!(
            "`egress_secrets` has {} entries, exceeding maximum {MAX_SPEC_SECRET_REFS}",
            items.len()
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("`egress_secrets[{idx}]` must be a JSON object"))?;
        for key in obj.keys() {
            if !matches!(
                key.as_str(),
                "name" | "mode" | "allowed_hosts" | "placeholder" | "scope" | "env_var"
            ) {
                return Err(format!(
                    "unknown or forbidden field `{key}` in `egress_secrets[{idx}]`"
                ));
            }
        }
        let name = get_non_null(obj, "name")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| format!("`egress_secrets[{idx}].name` must be a string"))?;
        let name = validate_secret_ref_name(name, &format!("egress_secrets[{idx}].name"))?;
        let env_var = match get_non_null(obj, "env_var") {
            None => None,
            Some(v) => {
                let s = v
                    .as_str()
                    .ok_or_else(|| format!("`egress_secrets[{idx}].env_var` must be a string"))?;
                Some(validate_secret_ref_env_var(
                    s,
                    &format!("egress_secrets[{idx}].env_var"),
                )?)
            }
        };
        let allowed_hosts = match get_non_null(obj, "allowed_hosts") {
            None => Vec::new(),
            Some(v) => {
                parse_allowed_hosts_list(v, &format!("egress_secrets[{idx}].allowed_hosts"))?
            }
        };
        out.push(SecretRefSpec {
            name,
            env_var,
            allowed_hosts,
        });
    }
    Ok(out)
}

fn parse_env_secrets_field(val: &JsonValue) -> Result<Vec<SecretRefSpec>, String> {
    let items = val
        .as_array()
        .ok_or_else(|| "`env_secrets` must be an array of secret name strings".to_owned())?;
    if items.len() > MAX_SPEC_SECRET_REFS {
        return Err(format!(
            "`env_secrets` has {} entries, exceeding maximum {MAX_SPEC_SECRET_REFS}",
            items.len()
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let name = item
            .as_str()
            .ok_or_else(|| format!("`env_secrets[{idx}]` must be a string"))?;
        let name = validate_secret_ref_name(name, &format!("env_secrets[{idx}]"))?;
        let env_var = validate_secret_ref_env_var(&name, &format!("env_secrets[{idx}]"))?;
        out.push(SecretRefSpec {
            name,
            env_var: Some(env_var),
            allowed_hosts: Vec::new(),
        });
    }
    Ok(out)
}

pub(crate) fn get_non_null<'a>(obj: &'a JsonObject, key: &str) -> Option<&'a JsonValue> {
    obj.get(key).filter(|v| !v.is_null())
}

pub(crate) fn parse_json_u32(val: &JsonValue, field: &str) -> Result<u32, String> {
    val.as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| format!("`{field}` must be an unsigned 32-bit integer"))
}
