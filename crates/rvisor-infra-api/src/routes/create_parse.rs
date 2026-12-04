use std::collections::{BTreeMap, BTreeSet};

use rvisor_infra_log::{MAX_BATCH_WITHIN_MS, MIN_BATCH_WITHIN_MS};
use rvisor_protocol::constraints::{JobSchedulingConstraints, fields as constraint_fields};
use rvisor_protocol::{
    CreateMode, Digest, JobId, JobKind, JobRuntime, JobTier, PreemptionOutcome, RequestId,
};

use crate::constraints::parse_scheduling_constraints_json;
use crate::http::{HttpRequest, parse_bool_str, trim_ascii_ows};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::spec::{InlineSpec, parse_argv, parse_env};

use super::attach_query::runtime_resumable;
use super::parse_helpers::{
    parse_create_mode, parse_digest, parse_job_id, parse_job_kind, parse_job_runtime,
    parse_job_tier, parse_kv_lines, parse_preemption_outcome, parse_request_id,
};
use super::{
    DEFAULT_CPU_MILLIS, DEFAULT_DEADLINE_OFFSET_MS, DEFAULT_EGRESS_KBPS, DEFAULT_MAX_OPEN_FDS,
    DEFAULT_MAX_PIDS, DEFAULT_MEMORY_MIB, DEFAULT_TENANT_ID, VIVID_NO_POLICY, VIVID_NO_PORTS,
    default_preemption,
};

pub(super) struct ParsedCreate {
    pub(super) kind: JobKind,
    pub(super) runtime: JobRuntime,
    pub(super) request_id: Option<RequestId>,
    pub(super) tenant_id: u64,
    pub(super) explicit_tenant_id: bool,
    pub(super) mode: CreateMode,
    pub(super) clone: bool,
    pub(super) job_id: Option<JobId>,
    pub(super) spec_digest: Digest,
    pub(super) manifest_digest: Digest,
    /// `image` is always kept; it names what to run when `inline_given` (for `rvisor` when
    /// `argv`, `env` or `tty` is present; for `vivid` whenever `image` is present).
    pub(super) inline: InlineSpec,
    /// Inline spec composition is requested (`argv`/`env`/`tty` on `rvisor`, or `image` on `vivid`).
    pub(super) inline_given: bool,
    pub(super) tier: JobTier,
    pub(super) within_ms: Option<Result<u64, String>>,
    pub(super) preemption_outcome: PreemptionOutcome,
    pub(super) explicit_preemption_outcome: bool,
    pub(super) cpu_millis: u32,
    pub(super) memory_mib: u32,
    pub(super) shape_class: u32,
    pub(super) policy_id: u32,
    pub(super) egress_kbps: u32,
    pub(super) deadline_unix_ms: Option<u64>,
    pub(super) wait_ready: Option<bool>,
    pub(super) wait_timeout_ms: Option<u64>,
    pub(super) scheduling_constraints: Option<JobSchedulingConstraints>,
    pub(super) explicit_vcpus: bool,
    pub(super) explicit_ram_mib: bool,
}

impl Default for ParsedCreate {
    fn default() -> Self {
        Self {
            kind: JobKind::Sandbox,
            runtime: JobRuntime::Rvisor,
            request_id: None,
            tenant_id: DEFAULT_TENANT_ID,
            explicit_tenant_id: false,
            mode: CreateMode::Create,
            clone: false,
            job_id: None,
            spec_digest: [0u8; 32],
            manifest_digest: [0u8; 32],
            inline: InlineSpec::default(),
            inline_given: false,
            tier: JobTier::OnDemand,
            within_ms: None,
            preemption_outcome: PreemptionOutcome::Move,
            explicit_preemption_outcome: false,
            cpu_millis: DEFAULT_CPU_MILLIS,
            memory_mib: DEFAULT_MEMORY_MIB,
            shape_class: 0,
            policy_id: 0,
            egress_kbps: DEFAULT_EGRESS_KBPS,
            deadline_unix_ms: None,
            wait_ready: None,
            wait_timeout_ms: None,
            scheduling_constraints: None,
            explicit_vcpus: false,
            explicit_ram_mib: false,
        }
    }
}

pub(super) enum CreateParseError {
    InvalidRequest(String),
    InvalidJobKind(String),
    UnsupportedJobKind(String),
    UnsupportedRuntime(String),
}

impl From<String> for CreateParseError {
    fn from(msg: String) -> Self {
        Self::InvalidRequest(msg)
    }
}

pub(super) fn parse_create_request(req: &HttpRequest) -> Result<ParsedCreate, CreateParseError> {
    let mut out = ParsedCreate::default();

    let body_str = std::str::from_utf8(&req.body)
        .map_err(|_| {
            CreateParseError::InvalidRequest("request body must be valid UTF-8".to_owned())
        })?
        .trim();

    let content_is_json = req
        .headers_named("content-type")
        .any(|ct| ct.to_ascii_lowercase().contains("application/json"));

    if !body_str.is_empty() {
        if body_str.starts_with('{') || content_is_json {
            parse_create_json(body_str, &mut out)?;
        } else {
            parse_create_kv(body_str, &mut out)?;
        }
    }

    if out.runtime == JobRuntime::Vivid {
        let mut seen = BTreeSet::new();
        for (key, _) in req.query_pairs() {
            if !matches!(key, "wait" | "wait_timeout_ms" | "stream_shell") {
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
        let policy =
            (out.policy_id != 0 || out.egress_kbps != 0).then_some(("network_policy", None));
        validate_sandbox_create(
            out.runtime,
            out.clone || out.mode == CreateMode::Resume || out.manifest_digest != [0; 32],
            out.explicit_preemption_outcome
                .then_some(out.preemption_outcome),
            policy.into_iter(),
        )?;
    }

    for hdr_key in req.headers_named("idempotency-key") {
        let trimmed = trim_ascii_ows(hdr_key);
        if !trimmed.is_empty() {
            let parsed_hdr = parse_request_id(trimmed)?;
            if let Some(existing) = out.request_id {
                if existing != parsed_hdr {
                    return Err(CreateParseError::InvalidRequest(
                        "conflicting `request_id` body field or duplicate `Idempotency-Key` headers"
                            .to_owned(),
                    ));
                }
            } else {
                out.request_id = Some(parsed_hdr);
            }
        }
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

    if out.inline_given
        && (out.spec_digest != [0u8; 32]
            || out.manifest_digest != [0u8; 32]
            || out.mode == CreateMode::Resume
            || out.clone)
    {
        return Err(CreateParseError::InvalidRequest(
            "`argv`, `env` and `tty` cannot be combined with `spec_digest`, `manifest_digest` or `mode=resume`"
                .to_owned(),
        ));
    }

    if out.clone && out.manifest_digest == [0u8; 32] {
        return Err(CreateParseError::InvalidRequest(
            "manifest_digest is required when mode is `clone`".to_owned(),
        ));
    }
    match out.mode {
        CreateMode::Create => {
            if let Some(id) = out.job_id
                && !id.is_zero()
            {
                return Err(CreateParseError::InvalidRequest(
                    "job_id must be omitted when mode is `create`".to_owned(),
                ));
            }
        }
        CreateMode::Resume => {
            let Some(id) = out.job_id else {
                return Err(CreateParseError::InvalidRequest(
                    "job_id is required when mode is `resume`".to_owned(),
                ));
            };
            if id.is_zero() {
                return Err(CreateParseError::InvalidRequest(
                    "job_id must be non-zero when mode is `resume`".to_owned(),
                ));
            }
        }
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
        }
    }

    if !parsed.explicit_preemption_outcome {
        parsed.preemption_outcome = default_preemption(parsed.runtime);
    }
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
                "runtime `vivid` cannot use preemption outcomes `stop` or `move`: a `vivid` sandbox cannot be checkpointed yet".to_owned(),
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
                "spec" | "spec_digest" | "image_digest" | "argv" | "env" | "tty"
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
                "runtime" | "kind" | "request_id" | "tenant_id" | "mode" | "job_id" | "image"
                | "manifest_digest" | "tier" | "within_ms" | "deadline_unix_ms"
                | "preemption_outcome" | "cpu_millis" | "memory_mib" | "shape_class"
                | "wait_ready" | "wait" | "wait_timeout_ms" | "sensitive" | "policy_id"
                | "egress_kbps" => continue,
                _ => return Err(format!("runtime `vivid` does not take `{key}`")),
            };
            return Err(refusal.to_owned());
        }
    }
    Ok(())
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
        let s = v
            .as_str()
            .ok_or_else(|| "`runtime` must be a string (`rvisor`, `bare` or `vivid`)".to_owned())?;
        out.runtime = parse_job_runtime(s)?;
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
    if let Some(v) = get_non_null(obj, "request_id") {
        let s = v
            .as_str()
            .ok_or_else(|| "`request_id` must be a hex string".to_owned())?;
        out.request_id = Some(parse_request_id(s)?);
    }
    if let Some(v) = get_non_null(obj, "tenant_id") {
        out.tenant_id = v
            .as_u64()
            .ok_or_else(|| "`tenant_id` must be an unsigned integer".to_owned())?;
        out.explicit_tenant_id = true;
    }
    if let Some(v) = get_non_null(obj, "mode") {
        let s = v
            .as_str()
            .ok_or_else(|| "`mode` must be a string".to_owned())?;
        (out.mode, out.clone) = parse_create_mode(s)?;
    }
    if let Some(v) = get_non_null(obj, "job_id") {
        let s = v
            .as_str()
            .ok_or_else(|| "`job_id` must be a job id string (`job-...`)".to_owned())?;
        out.job_id = Some(parse_job_id(s)?);
    }
    if let Some(v) = get_non_null(obj, "spec_digest").or_else(|| get_non_null(obj, "spec")) {
        let s = v
            .as_str()
            .ok_or_else(|| "`spec_digest` must be a 64-char hex string".to_owned())?;
        out.spec_digest = parse_digest(s, "spec_digest")?;
    }
    if let Some(v) = get_non_null(obj, "manifest_digest")
        .or_else(|| get_non_null(obj, "manifest"))
        .or_else(|| get_non_null(obj, "snapshot_digest"))
    {
        let s = v
            .as_str()
            .ok_or_else(|| "`manifest_digest` must be a 64-char hex string".to_owned())?;
        out.manifest_digest = parse_digest(s, "manifest_digest")?;
    }
    // `image_digest` is accepted and ignored; on `rvisor`, `image` without `argv`, `env` or `tty`
    // is also ignored. On `vivid`, `image` selects the job's root image.
    if let Some(v) = get_non_null(obj, "image") {
        let s = v
            .as_str()
            .ok_or_else(|| "`image` must be a string".to_owned())?;
        out.inline.image = Some(s.to_owned());
        if out.runtime == JobRuntime::Vivid {
            out.inline_given = true;
        }
    }
    if let Some(v) = get_non_null(obj, "argv") {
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
    if let Some(v) = get_non_null(obj, "image_digest")
        && v.as_str().is_none()
    {
        return Err("`image_digest` must be a string".to_owned().into());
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
    if let Some(v) =
        get_non_null(obj, "preemption_outcome").or_else(|| get_non_null(obj, "preemption"))
    {
        let s = v
            .as_str()
            .ok_or_else(|| "`preemption_outcome` must be a string".to_owned())?;
        out.preemption_outcome = parse_preemption_outcome(s)?;
        out.explicit_preemption_outcome = true;
    }
    if let Some(v) = get_non_null(obj, "cpu_millis") {
        out.cpu_millis = parse_json_u32(v, "cpu_millis")?;
    }
    if let Some(v) = get_non_null(obj, "memory_mib") {
        out.memory_mib = parse_json_u32(v, "memory_mib")?;
    }
    if let Some(v) = get_non_null(obj, "max_pids") {
        let _ = parse_json_u32(v, "max_pids")?;
    }
    if let Some(v) = get_non_null(obj, "max_open_fds") {
        let _ = parse_json_u32(v, "max_open_fds")?;
    }
    if let Some(v) = get_non_null(obj, "egress_kbps") {
        out.egress_kbps = parse_json_u32(v, "egress_kbps")?;
    }
    if let Some(v) = get_non_null(obj, "shape_class") {
        out.shape_class = parse_json_u32(v, "shape_class")?;
    }
    if let Some(v) = get_non_null(obj, "policy_id") {
        out.policy_id = parse_json_u32(v, "policy_id")?;
    }
    if let Some(v) = get_non_null(obj, "deadline_unix_ms") {
        out.deadline_unix_ms = Some(
            v.as_u64()
                .ok_or_else(|| "`deadline_unix_ms` must be an unsigned integer".to_owned())?,
        );
    }
    if let Some(v) = get_non_null(obj, "wait_ready").or_else(|| get_non_null(obj, "wait")) {
        out.wait_ready = Some(
            v.as_bool()
                .ok_or_else(|| "`wait_ready` must be a boolean".to_owned())?,
        );
    }
    if out.runtime == JobRuntime::Vivid
        && let Some(v) = get_non_null(obj, "wait")
    {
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
    out.parse_constraints(obj)?;
    Ok(())
}

fn parse_create_kv(body: &str, out: &mut ParsedCreate) -> Result<(), CreateParseError> {
    let kv = parse_kv_lines(body)?;
    if let Some(s) = kv.get("runtime") {
        out.runtime = parse_job_runtime(s)?;
    }
    if let Some(s) = kv.get("kind") {
        out.kind = parse_job_kind(s, out.runtime)?;
    }
    if out.runtime == JobRuntime::Vivid {
        let mut resources = JsonObject::new();
        for (key, value) in &kv {
            let parsed = match key.as_str() {
                "vcpus" | "ram_mib" => {
                    let v = parse_json(value).map_err(|e| format!("invalid `{key}`: {e}"))?;
                    if v.is_null() {
                        return Err(format!("invalid `{key}`: expected a resource value").into());
                    }
                    v
                }
                "sensitive" => JsonValue::from(parse_bool_str(value, key)?),
                "cpu_millis" | "memory_mib" => JsonValue::from(
                    value
                        .parse::<u32>()
                        .map_err(|_| format!("invalid {key} `{value}`"))?,
                ),
                _ => continue,
            };
            resources.insert(key.clone(), parsed);
        }
        validate_sandbox_create(
            out.runtime,
            false,
            None,
            kv.keys()
                .map(|k| (k.as_str(), resources.get(k).and_then(JsonValue::as_object))),
        )?;
        out.parse_constraints(&resources)?;
    }
    if let Some(s) = kv.get("request_id") {
        out.request_id = Some(parse_request_id(s)?);
    }
    if let Some(s) = kv.get("tenant_id") {
        out.tenant_id = s
            .parse::<u64>()
            .map_err(|_| format!("invalid tenant_id `{s}`"))?;
        out.explicit_tenant_id = true;
    }
    if let Some(s) = kv.get("mode") {
        (out.mode, out.clone) = parse_create_mode(s)?;
    }
    if let Some(s) = kv.get("job_id") {
        out.job_id = Some(parse_job_id(s)?);
    }
    if let Some(s) = kv.get("spec_digest").or_else(|| kv.get("spec")) {
        out.spec_digest = parse_digest(s, "spec_digest")?;
    }
    if let Some(s) = kv
        .get("manifest_digest")
        .or_else(|| kv.get("manifest"))
        .or_else(|| kv.get("snapshot_digest"))
    {
        out.manifest_digest = parse_digest(s, "manifest_digest")?;
    }
    // `image_digest` is accepted and ignored; on `rvisor`, `image` without `argv`, `env` or `tty`
    // is also ignored. On `vivid`, `image` selects the job's root image.
    // `argv` and `env` take the JSON forms: `argv=["/bin/sh","-c","true"]`, `env={"K":"V"}`.
    if let Some(s) = kv.get("image") {
        out.inline.image = Some(s.clone());
        if out.runtime == JobRuntime::Vivid {
            out.inline_given = true;
        }
    }
    if let Some(s) = kv.get("argv") {
        let v = parse_json(s).map_err(|e| format!("invalid `argv`: {e}"))?;
        out.inline.argv = parse_argv(&v)?;
        out.inline_given = true;
    }
    if let Some(s) = kv.get("env") {
        let v = parse_json(s).map_err(|e| format!("invalid `env`: {e}"))?;
        out.inline.env = parse_env(&v)?;
        out.inline_given = true;
    }
    if let Some(s) = kv.get("tty") {
        out.inline.tty = parse_bool_str(s, "tty")?;
        out.inline_given = true;
    }
    if let Some(s) = kv.get("tier") {
        out.tier = parse_job_tier(s)?;
    }
    if let Some(s) = kv.get("within_ms") {
        out.within_ms = Some(
            s.parse::<u64>()
                .map_err(|_| format!("invalid within_ms `{s}`")),
        );
    }
    if let Some(s) = kv
        .get("preemption_outcome")
        .or_else(|| kv.get("preemption"))
    {
        out.preemption_outcome = parse_preemption_outcome(s)?;
        out.explicit_preemption_outcome = true;
    }
    if let Some(s) = kv.get("cpu_millis") {
        out.cpu_millis = s
            .parse::<u32>()
            .map_err(|_| format!("invalid cpu_millis `{s}`"))?;
    }
    if let Some(s) = kv.get("memory_mib") {
        out.memory_mib = s
            .parse::<u32>()
            .map_err(|_| format!("invalid memory_mib `{s}`"))?;
    }
    let _ = parse_optional_kv_u32(&kv, "max_pids", DEFAULT_MAX_PIDS)?;
    let _ = parse_optional_kv_u32(&kv, "max_open_fds", DEFAULT_MAX_OPEN_FDS)?;
    out.egress_kbps = parse_optional_kv_u32(&kv, "egress_kbps", DEFAULT_EGRESS_KBPS)?;
    if let Some(s) = kv.get("shape_class") {
        out.shape_class = s
            .parse::<u32>()
            .map_err(|_| format!("invalid shape_class `{s}`"))?;
    }
    if let Some(s) = kv.get("policy_id") {
        out.policy_id = s
            .parse::<u32>()
            .map_err(|_| format!("invalid policy_id `{s}`"))?;
    }
    if let Some(s) = kv.get("deadline_unix_ms") {
        out.deadline_unix_ms = Some(
            s.parse::<u64>()
                .map_err(|_| format!("invalid deadline_unix_ms `{s}`"))?,
        );
    }
    if let Some(s) = kv.get("wait_ready").or_else(|| kv.get("wait")) {
        out.wait_ready = Some(parse_bool_str(s, "wait_ready")?);
    }
    if out.runtime == JobRuntime::Vivid
        && let Some(s) = kv.get("wait")
    {
        set_wait_option(
            out.runtime,
            &mut out.wait_ready,
            parse_bool_str(s, "wait")?,
            "wait",
        )?;
    }
    if let Some(s) = kv.get("wait_timeout_ms") {
        out.wait_timeout_ms = Some(
            s.parse::<u64>()
                .map_err(|_| format!("invalid wait_timeout_ms `{s}`"))?,
        );
    }
    Ok(())
}

fn parse_optional_kv_u32(
    kv: &BTreeMap<String, String>,
    key: &str,
    default: u32,
) -> Result<u32, String> {
    match kv.get(key) {
        Some(s) => s.parse::<u32>().map_err(|_| format!("invalid {key} `{s}`")),
        None => Ok(default),
    }
}

pub(crate) fn get_non_null<'a>(obj: &'a JsonObject, key: &str) -> Option<&'a JsonValue> {
    obj.get(key).filter(|v| !v.is_null())
}

pub(crate) fn parse_json_u32(val: &JsonValue, field: &str) -> Result<u32, String> {
    val.as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| format!("`{field}` must be an unsigned 32-bit integer"))
}
