use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    Digest, ExitReason, HostArch, JobId, JobKind, JobRuntime, JobTier, PreemptionOutcome,
    ProjectId, RequestId,
};

use crate::directory::{
    BalancingPolicy, IngressTlsMode, ReplicaAddress, ReplicaEndpoint, ReplicaPoolPatch,
    ReplicaState,
};
use crate::http::{HttpRequest, HttpResponse, trim_ascii_ows};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::service_auth::ServiceAuthMode;
use crate::tenancy::TierQuota;

use super::VIVID_SANDBOX_ONLY;
use super::create_parse::{CreateParseError, get_non_null, parse_json_u32};

/// Parse and validate the `Idempotency-Key` HTTP header (`1..=128` visible ASCII bytes).
/// Rejects conflicting duplicate headers with `400 invalid_idempotency_key`.
pub(crate) fn parse_idempotency_key_header(
    req: &HttpRequest,
) -> Result<Option<String>, HttpResponse> {
    let mut found: Option<String> = None;
    for raw in req.headers_named("idempotency-key") {
        let trimmed = trim_ascii_ows(raw);
        if trimmed.is_empty() {
            return Err(HttpResponse::error(
                true,
                400,
                "Bad Request",
                "invalid_idempotency_key",
                "Idempotency-Key header must not be empty",
            ));
        }
        rvisor_common::id::validate_idempotency_key(trimmed).map_err(|err| {
            HttpResponse::error(
                true,
                400,
                "Bad Request",
                "invalid_idempotency_key",
                &format!("invalid Idempotency-Key: {err}"),
            )
        })?;
        if let Some(ref prev) = found {
            if prev != trimmed {
                return Err(HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_idempotency_key",
                    "conflicting Idempotency-Key headers",
                ));
            }
        } else {
            found = Some(trimmed.to_owned());
        }
    }
    Ok(found)
}

/// Deterministically derive a 16-byte log `RequestId` from `(tenant_id, route, idempotency_key)`.
pub(crate) fn derive_request_id_from_idempotency_key(
    tenant_id: ProjectId,
    route: &str,
    key: &str,
) -> RequestId {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"rvisor.idempotency-key.v1\0");
    ctx.update(&tenant_id.to_le_bytes());
    ctx.update(route.as_bytes());
    ctx.update(b"\0");
    ctx.update(key.as_bytes());
    let digest = ctx.finish();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest.as_ref()[..16]);
    out
}

/// Uniform `200 OK` JSON envelope for all `DELETE` endpoints: `{"deleted": true, "id": "<id>"}`.
pub(crate) fn deleted_response(id: &str) -> HttpResponse {
    let mut obj = JsonObject::new();
    obj.insert("deleted".into(), JsonValue::from(true));
    obj.insert("id".into(), JsonValue::from(id));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

/// The codec's refusal as this crate's bad-request message.
pub(crate) fn parse_job_id(input: &str) -> Result<JobId, String> {
    input
        .parse::<JobId>()
        .map_err(|err| format!("invalid job_id: {err}"))
}

pub(crate) fn parse_digest(input: &str, field: &str) -> Result<Digest, String> {
    decode_hex::<32>(input, field)
}

fn decode_hex<const N: usize>(input: &str, field: &str) -> Result<[u8; N], String> {
    let trimmed = input.trim();
    let expected = N * 2;
    if trimmed.len() != expected {
        return Err(format!(
            "{field} must be {expected} hex characters, got {}",
            trimmed.len()
        ));
    }
    rvisor_common::hex::decode_array::<N>(trimmed)
        .map_err(|_| format!("{field} contains non-hex character"))
}

pub(super) fn parse_job_kind(s: &str, runtime: JobRuntime) -> Result<JobKind, CreateParseError> {
    let trimmed = s.trim();
    let kind = match trimmed.to_ascii_lowercase().as_str() {
        "sandbox" => JobKind::Sandbox,
        "image-build" | "image_build" => JobKind::ImageBuild,
        "function" => JobKind::Function,
        "workflow" => JobKind::Workflow,
        other => {
            return Err(CreateParseError::InvalidJobKind(format!(
                "invalid job kind `{other}`: expected `sandbox`"
            )));
        }
    };
    match kind {
        JobKind::Sandbox => Ok(kind),
        _ if runtime == JobRuntime::Vivid => Err(CreateParseError::UnsupportedJobKind(format!(
            "kind `{trimmed}` is not supported: {VIVID_SANDBOX_ONLY}"
        ))),
        JobKind::ImageBuild | JobKind::Function | JobKind::Workflow => {
            Err(CreateParseError::UnsupportedJobKind(format!(
                "kind `{trimmed}` is not supported on this endpoint"
            )))
        }
    }
}

pub(super) fn parse_job_runtime(s: &str) -> Result<JobRuntime, CreateParseError> {
    match s.trim().to_ascii_lowercase().as_str() {
        "warden" => Ok(JobRuntime::Warden),
        "bare" => Ok(JobRuntime::Bare),
        "vivid" => Ok(JobRuntime::Vivid),
        other => Err(CreateParseError::InvalidRequest(format!(
            "invalid runtime `{other}`: expected `warden`, `vivid`, or `bare`"
        ))),
    }
}

pub(crate) fn parse_job_tier(s: &str) -> Result<JobTier, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "on-demand" => Ok(JobTier::OnDemand),
        "spot" => Ok(JobTier::Spot),
        "batch" => Ok(JobTier::Batch),
        other => Err(format!(
            "invalid tier `{other}`: expected `on-demand`, `spot` or `batch`"
        )),
    }
}

pub(super) fn parse_preemption_outcome(s: &str) -> Result<PreemptionOutcome, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "move" => Ok(PreemptionOutcome::Move),
        "stop" => Ok(PreemptionOutcome::Stop),
        "terminate" => Ok(PreemptionOutcome::Terminate),
        other => Err(format!(
            "invalid preemption_outcome `{other}`: expected `move`, `stop`, or `terminate`"
        )),
    }
}

pub(crate) const fn job_runtime_str(runtime: JobRuntime) -> &'static str {
    match runtime {
        JobRuntime::Warden => "warden",
        JobRuntime::Bare => "bare",
        JobRuntime::Vivid => "vivid",
    }
}

pub(crate) const fn job_tier_str(tier: JobTier) -> &'static str {
    match tier {
        JobTier::OnDemand => "on-demand",
        JobTier::Spot => "spot",
        JobTier::Batch => "batch",
    }
}

pub(super) const fn preemption_outcome_str(outcome: PreemptionOutcome) -> &'static str {
    match outcome {
        PreemptionOutcome::Move => "move",
        PreemptionOutcome::Stop => "stop",
        PreemptionOutcome::Terminate => "terminate",
    }
}

pub(crate) const fn exit_reason_str(reason: ExitReason) -> &'static str {
    match reason {
        ExitReason::Exited => "exited",
        ExitReason::Signaled => "signaled",
        ExitReason::Moved => "moved",
        ExitReason::Killed => "killed",
        ExitReason::Failed => "failed",
    }
}

pub(super) const fn host_arch_str(arch: HostArch) -> &'static str {
    match arch {
        HostArch::Arm64 => "arm64",
        HostArch::X86_64 => "x86_64",
    }
}

pub(crate) fn now_unix_ms() -> u64 {
    use rvisor_common::clock::{Clock, SystemClock};
    SystemClock.now_unix_ms()
}

pub(crate) fn generate_request_id() -> RequestId {
    #[cfg(unix)]
    {
        use std::fs::File;
        use std::io::Read;
        if let Ok(mut f) = File::open("/dev/urandom") {
            let mut buf = [0u8; 16];
            if f.read_exact(&mut buf).is_ok() {
                return buf;
            }
        }
    }

    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = u64::from(std::process::id());

    let mut h1 = RandomState::new().build_hasher();
    h1.write_u64(seq);
    h1.write_u128(nanos);
    h1.write_u64(pid);
    let a = splitmix64(h1.finish() ^ (nanos as u64));

    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(a);
    h2.write_u64(seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let b = splitmix64(h2.finish() ^ ((nanos >> 64) as u64));

    let mut out = [0u8; 16];
    out[0..8].copy_from_slice(&a.to_le_bytes());
    out[8..16].copy_from_slice(&b.to_le_bytes());
    out
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

pub(crate) fn parse_json_body_object(req: &HttpRequest) -> Result<JsonObject, String> {
    let body_str = std::str::from_utf8(&req.body)
        .map_err(|_| "request body must be valid UTF-8".to_owned())?
        .trim();
    if body_str.is_empty() {
        return Err("request body must be a JSON object".to_owned());
    }
    let val = parse_json(body_str).map_err(|e| format!("invalid JSON: {e}"))?;
    val.as_object()
        .cloned()
        .ok_or_else(|| "request body must be a JSON object".to_owned())
}

pub(super) fn parse_tier_quota_json(
    val: &JsonValue,
    defaults: TierQuota,
) -> Result<TierQuota, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| "tier quota must be a JSON object".to_owned())?;
    let max_concurrent_jobs = match get_non_null(obj, "max_concurrent_jobs") {
        Some(v) => parse_json_u32(v, "max_concurrent_jobs")?,
        None => defaults.max_concurrent_jobs,
    };
    let max_create_rate_per_sec = match get_non_null(obj, "max_create_rate_per_sec") {
        Some(v) => parse_json_u32(v, "max_create_rate_per_sec")?,
        None => defaults.max_create_rate_per_sec,
    };
    let burst_override = match get_non_null(obj, "burst") {
        Some(v) => Some(parse_json_u32(v, "burst")?),
        None => defaults.burst_override,
    };
    let max_memory_mib = match get_non_null(obj, "max_memory_mib") {
        Some(v) => v
            .as_u64()
            .ok_or_else(|| "`max_memory_mib` must be a u64".to_owned())?,
        None => defaults.max_memory_mib,
    };
    Ok(TierQuota {
        max_concurrent_jobs,
        max_create_rate_per_sec,
        burst_override,
        max_memory_mib,
    })
}

pub(super) enum ParsedIngressTarget {
    SingleJob {
        job_id: JobId,
        network_id: Option<u64>,
        port: u16,
        tls_mode: IngressTlsMode,
        auth_mode: ServiceAuthMode,
    },
    ReplicaPool(ReplicaPoolPatch),
}

pub(super) fn parse_ingress_target_json(
    root: &JsonObject,
    tenant_id: ProjectId,
) -> Result<ParsedIngressTarget, String> {
    let target_obj = match get_non_null(root, "target") {
        Some(v) => v
            .as_object()
            .ok_or_else(|| "`target` must be a JSON object".to_owned())?,
        None => root,
    };

    let kind = get_non_null(target_obj, "kind")
        .and_then(JsonValue::as_str)
        .unwrap_or("single_job")
        .trim()
        .to_ascii_lowercase();
    let auth_mode = match get_non_null(target_obj, "auth") {
        Some(v) => Some(ServiceAuthMode::parse_public(
            v.as_str().ok_or("`auth` must be a string")?,
        )?),
        None => None,
    };

    match kind.as_str() {
        "single_job" | "single-job" => {
            let job_id_str = get_non_null(target_obj, "job_id")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "`target.job_id` is required for single_job target".to_owned())?;
            let job_id = parse_job_id(job_id_str)?;
            let network_id = get_non_null(target_obj, "network_id").and_then(JsonValue::as_u64);
            let port_u64 = get_non_null(target_obj, "port")
                .and_then(JsonValue::as_u64)
                .unwrap_or(8080);
            let port = u16::try_from(port_u64).map_err(|_| "`port` must fit in u16".to_owned())?;
            let tls_mode = match get_non_null(target_obj, "tls_mode").and_then(JsonValue::as_str) {
                Some(s) => IngressTlsMode::parse(s)?,
                None => IngressTlsMode::Terminate,
            };
            Ok(ParsedIngressTarget::SingleJob {
                job_id,
                network_id,
                port,
                tls_mode,
                auth_mode: auth_mode.unwrap_or_default(),
            })
        }
        "replica_pool" | "replica-pool" => {
            let service_id = get_non_null(target_obj, "service_id")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "`target.service_id` is required for replica_pool".to_owned())?
                .trim()
                .to_owned();
            let pool_tid = match get_non_null(target_obj, "tenant_id") {
                Some(v) => v
                    .as_u64()
                    .ok_or_else(|| "`tenant_id` must be an unsigned integer".to_owned())?,
                None => tenant_id,
            };
            let balancing_policy = match get_non_null(target_obj, "balancing_policy") {
                Some(v) => Some(parse_balancing_policy(Some(v))?),
                None => None,
            };
            let scale_from_zero = match get_non_null(target_obj, "scale_from_zero") {
                Some(v) => Some(
                    v.as_bool()
                        .ok_or_else(|| "`scale_from_zero` must be a boolean".to_owned())?,
                ),
                None => None,
            };
            let drain_timeout_ms = match get_non_null(target_obj, "drain_timeout_ms") {
                Some(v) => Some(parse_json_u32(v, "drain_timeout_ms")?),
                None => None,
            };
            let hold_timeout_ms = match target_obj.get("hold_timeout_ms") {
                None => None,
                Some(JsonValue::Null) => Some(None),
                Some(v) => {
                    let ms = v.as_u64().ok_or_else(|| {
                        "`hold_timeout_ms` must be a positive unsigned integer".to_owned()
                    })?;
                    if ms == 0 {
                        return Err("`hold_timeout_ms` must be greater than zero".to_owned());
                    }
                    Some(Some(ms))
                }
            };
            let max_held = match target_obj.get("max_held") {
                None => None,
                Some(JsonValue::Null) => Some(None),
                Some(v) => {
                    let n = parse_json_u32(v, "max_held")?;
                    if n == 0 {
                        return Err("`max_held` must be greater than zero".to_owned());
                    }
                    Some(Some(n))
                }
            };
            let replicas = match get_non_null(target_obj, "replicas") {
                None => None,
                Some(arr) => {
                    let items = arr
                        .as_array()
                        .ok_or_else(|| "`replicas` must be a JSON array".to_owned())?;
                    let mut parsed = Vec::with_capacity(items.len());
                    for item in items {
                        let robj = item
                            .as_object()
                            .ok_or_else(|| "replica entry must be a JSON object".to_owned())?;
                        let job_id_str =
                            get_non_null(robj, "job_id")
                                .and_then(JsonValue::as_str)
                                .ok_or_else(|| "replica `job_id` is required".to_owned())?;
                        let job_id = parse_job_id(job_id_str)?;
                        let address =
                            match (get_non_null(robj, "endpoint"), get_non_null(robj, "port")) {
                                (Some(_), Some(_)) => {
                                    return Err(
                                        "replica must specify either `endpoint` or `port`, not both"
                                            .to_owned(),
                                    );
                                }
                                (None, None) => {
                                    return Err("replica must specify either `endpoint` or `port`"
                                        .to_owned());
                                }
                                (Some(v), None) => {
                                    let ep = v.as_str().ok_or_else(|| {
                                        "replica `endpoint` must be a string".to_owned()
                                    })?;
                                    if ep.trim().is_empty() {
                                        return Err(
                                            "replica `endpoint` must not be empty".to_owned()
                                        );
                                    }
                                    ReplicaAddress::Endpoint(ep.to_owned())
                                }
                                (None, Some(v)) => {
                                    let port_u64 = v.as_u64().ok_or_else(|| {
                                        "replica `port` must be an integer in 1..=65535".to_owned()
                                    })?;
                                    if !(1..=65535).contains(&port_u64) {
                                        return Err(
                                            "replica `port` must be in 1..=65535".to_owned()
                                        );
                                    }
                                    ReplicaAddress::Port(port_u64 as u16)
                                }
                            };
                        let state =
                            match get_non_null(robj, "state") {
                                Some(v) => ReplicaState::parse(v.as_str().ok_or_else(|| {
                                    "replica `state` must be a string".to_owned()
                                })?)?,
                                None => ReplicaState::Ready,
                            };
                        let reported_load_score = match get_non_null(robj, "reported_load_score") {
                            Some(v) => parse_json_u32(v, "reported_load_score")?,
                            None => 0,
                        };
                        parsed.push(ReplicaEndpoint {
                            job_id,
                            address,
                            state,
                            reported_load_score,
                        });
                    }
                    Some(parsed)
                }
            };
            Ok(ParsedIngressTarget::ReplicaPool(ReplicaPoolPatch {
                service_id,
                tenant_id: pool_tid,
                balancing_policy,
                scale_from_zero,
                drain_timeout_ms,
                hold_timeout_ms,
                max_held,
                replicas,
                auth_mode,
            }))
        }
        other => Err(format!(
            "invalid target kind `{other}`: expected `single_job` or `replica_pool`"
        )),
    }
}

pub(super) fn parse_balancing_policy(val: Option<&JsonValue>) -> Result<BalancingPolicy, String> {
    let Some(v) = val else {
        return Ok(BalancingPolicy::RoundRobin);
    };
    if let Some(s) = v.as_str() {
        return match s.trim().to_ascii_lowercase().as_str() {
            "round_robin" | "round-robin" => Ok(BalancingPolicy::RoundRobin),
            "least_in_flight" | "least-in-flight" => Ok(BalancingPolicy::LeastInFlight),
            "least_loaded_reported" | "least-loaded-reported" => {
                Ok(BalancingPolicy::LeastLoadedReported)
            }
            other => Err(format!("invalid balancing_policy `{other}`")),
        };
    }
    if let Some(obj) = v.as_object() {
        let kind = get_non_null(obj, "kind")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| "`balancing_policy.kind` must be a string".to_owned())?
            .to_ascii_lowercase();
        if kind == "bounded_consistent_hash" {
            let key = match get_non_null(obj, "key") {
                Some(k) => k
                    .as_str()
                    .ok_or_else(|| "`balancing_policy.key` must be a string".to_owned())?
                    .to_owned(),
                None => "default".to_owned(),
            };
            let load_bound = match get_non_null(obj, "load_bound") {
                Some(b) => parse_json_u32(b, "load_bound")?,
                None => 125,
            };
            return Ok(BalancingPolicy::BoundedConsistentHash { key, load_bound });
        }
        return Err(format!("invalid balancing_policy object kind `{kind}`"));
    }
    Err("`balancing_policy` must be a string or object".to_owned())
}
