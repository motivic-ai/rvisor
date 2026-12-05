//! `/v1/job-groups` HTTP routes backed by durable WAL-persisted `JobGroup` records
//! in `rvisor-infra-log` (`#2901`).
//!
//! Request and response JSON shapes match `crates/rvisor-rpc/schema/rvisor_http.toml`
//! verbatim (`CreateJobGroupRequest`, `JobGroup`, `JobGroupMember`,
//! `JobGroupListResponse`, `DeleteResponse`).

use rvisor_common::id::ID_PREFIX_GROUP;
use rvisor_infra_log::JobGroupState;
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, DEFAULT_GROUP_MASTER_PORT,
    GpuAffinitySpec, GpuInterconnectTier, GpuKind, GroupFateSharing, GroupLocality,
    GroupPlacementMode, HashAlgorithm, JobCreateRequest, JobGroupSpec, JobId, JobKind, JobRuntime,
    JobTier, MAX_GROUP_WORLD_SIZE, MESH_ID_BIT, PlacementSpec, RECORD_VERSION, format_worker_id,
    group_master_addr, group_member_alias, group_mesh_id, group_rendezvous_env,
    is_valid_group_name,
};

use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::region_fallback::{RegionFallbackDecision, RegionFallbackDemand};
use crate::spec::{InlineSpec, parse_argv, parse_env};
use crate::tenancy::{AuthIdentity, fill_random_bytes};

use super::auth::resolve_tenant_context;
use super::create_fork::{
    compose_error_response, ensure_batch_tier_enabled, spec_store_unavailable,
};
use super::create_parse::{get_non_null, parse_json_u32};
use super::parse_helpers::{
    deleted_response, generate_request_id, parse_job_runtime, parse_job_tier,
    parse_json_body_object,
};
use super::snapshot::sandbox_state_str;
use super::view::backend_unavailable_response;
use super::{
    ApiState, DEFAULT_CPU_MILLIS, DEFAULT_DEADLINE_OFFSET_MS, DEFAULT_MEMORY_MIB,
    default_preemption,
};

const DEFAULT_LIST_LIMIT: usize = 50;
const MAX_LIST_LIMIT: usize = 200;

/// Format a numeric `u64` group ID as its canonical public `group-<16hex>` string.
pub(crate) fn format_group_id(group_id: u64) -> String {
    format!("{ID_PREFIX_GROUP}{group_id:016x}")
}

/// Parse a public `group-<16hex>` string back to its numeric `u64` ID.
pub(crate) fn parse_group_id(raw: &str) -> Result<u64, String> {
    let hex = raw
        .strip_prefix(ID_PREFIX_GROUP)
        .ok_or_else(|| format!("invalid group_id `{raw}`: expected `{ID_PREFIX_GROUP}` prefix"))?;
    if hex.is_empty() || hex.len() > 16 {
        return Err(format!("invalid group_id `{raw}`"));
    }
    let id = u64::from_str_radix(hex, 16).map_err(|_| format!("invalid group_id `{raw}`"))?;
    if id == 0 {
        return Err(format!("invalid group_id `{raw}`"));
    }
    Ok(id)
}

fn generate_group_id() -> Result<u64, String> {
    let mut bytes = [0u8; 8];
    fill_random_bytes(&mut bytes)?;
    // Keep bit 63 clear so `group_mesh_id(id)` uniquely sets `MESH_ID_BIT`.
    let id = u64::from_le_bytes(bytes) & !MESH_ID_BIT;
    Ok(if id == 0 { 1 } else { id })
}

/// Top-level dispatcher for `/v1/job-groups` and `/v1/job-groups/<group_id>`.
pub(super) fn dispatch_job_groups(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if req.path == "/v1/job-groups" {
        return match req.method.as_str() {
            "POST" => handle_create_job_group(req, auth, state),
            "GET" | "HEAD" => handle_list_job_groups(req, auth, state),
            _ => HttpResponse::method_not_allowed(
                true,
                "GET, HEAD, POST",
                "supported methods: GET, POST",
            ),
        };
    }

    let Some(raw_id) = req.path.strip_prefix("/v1/job-groups/") else {
        return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
    };
    if raw_id.is_empty() || raw_id.contains('/') {
        return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
    }

    match req.method.as_str() {
        "GET" | "HEAD" => handle_get_job_group(raw_id, req, auth, state),
        "DELETE" => handle_delete_job_group(raw_id, req, auth, state),
        _ => HttpResponse::method_not_allowed(
            true,
            "GET, HEAD, DELETE",
            "supported methods: GET, DELETE",
        ),
    }
}

fn parse_gpu_affinity_json(val: &JsonValue) -> Result<GpuAffinitySpec, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| "`gpu_affinity` must be a JSON object".to_owned())?;
    let mut spec = GpuAffinitySpec::default();
    if let Some(v) = get_non_null(obj, "min_interconnect") {
        let s = v
            .as_str()
            .ok_or_else(|| "`gpu_affinity.min_interconnect` must be a string".to_owned())?;
        spec.min_interconnect = GpuInterconnectTier::parse(s)
            .map_err(|_| format!("invalid `gpu_affinity.min_interconnect` `{s}`"))?;
    }
    if let Some(v) = get_non_null(obj, "require_same_az") {
        spec.require_same_az = v
            .as_bool()
            .ok_or_else(|| "`gpu_affinity.require_same_az` must be a boolean".to_owned())?;
    }
    if let Some(v) = get_non_null(obj, "require_same_nvlink_fabric") {
        spec.require_same_nvlink_fabric = v.as_bool().ok_or_else(|| {
            "`gpu_affinity.require_same_nvlink_fabric` must be a boolean".to_owned()
        })?;
    }
    if let Some(v) = get_non_null(obj, "require_single_nvlink_island") {
        spec.require_single_nvlink_island = v.as_bool().ok_or_else(|| {
            "`gpu_affinity.require_single_nvlink_island` must be a boolean".to_owned()
        })?;
    }
    if let Some(v) = get_non_null(obj, "min_nvlink_links_per_gpu") {
        let raw = v.as_u64().ok_or_else(|| {
            "`gpu_affinity.min_nvlink_links_per_gpu` must be an unsigned integer".to_owned()
        })?;
        spec.min_nvlink_links_per_gpu = u16::try_from(raw)
            .map_err(|_| "`gpu_affinity.min_nvlink_links_per_gpu` exceeds u16".to_owned())?;
    }
    spec.validate()
        .map_err(|e| format!("invalid `gpu_affinity`: {e}"))?;
    Ok(spec)
}

fn handle_create_job_group(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let invalid = |msg: &str| HttpResponse::error(true, 400, "Bad Request", "invalid_request", msg);
    let obj = match parse_json_body_object(req) {
        Ok(obj) => obj,
        Err(msg) => return invalid(&msg),
    };

    let Some(name) = get_non_null(&obj, "name").and_then(JsonValue::as_str) else {
        return invalid("`name` is required and must be a string");
    };
    if !is_valid_group_name(name) {
        return invalid(
            "`name` must be 1..=63 lowercase alphanumeric or hyphen chars, not starting or ending with `-`",
        );
    }

    let Some(image) = get_non_null(&obj, "image").and_then(JsonValue::as_str) else {
        return invalid("`image` is required and must be a string");
    };
    if image.is_empty() {
        return invalid("`image` must be non-empty");
    }

    let Some(world_size_raw) = get_non_null(&obj, "world_size").and_then(JsonValue::as_u64) else {
        return invalid("`world_size` is required and must be an unsigned integer");
    };
    let Ok(world_size) = u16::try_from(world_size_raw) else {
        return invalid("`world_size` exceeds u16");
    };
    if world_size == 0 || world_size > MAX_GROUP_WORLD_SIZE {
        return invalid(&format!(
            "`world_size` must be between 1 and {MAX_GROUP_WORLD_SIZE}"
        ));
    }

    let command = match get_non_null(&obj, "command") {
        Some(v) => match parse_argv(v) {
            Ok(argv) => argv,
            Err(msg) => return invalid(&msg),
        },
        None => Vec::new(),
    };
    let base_env = match get_non_null(&obj, "env") {
        Some(v) => match parse_env(v) {
            Ok(env) => env,
            Err(msg) => return invalid(&msg),
        },
        None => Vec::new(),
    };

    let cpu_millis = match get_non_null(&obj, "vcpus") {
        Some(v) => match crate::constraints::parse_vcpu_millis(v, "vcpus") {
            Ok(m) => m,
            Err(msg) => return invalid(&msg),
        },
        None => DEFAULT_CPU_MILLIS,
    };
    let memory_mib = match get_non_null(&obj, "ram_mib") {
        Some(v) => match parse_json_u32(v, "ram_mib") {
            Ok(m) if m > 0 => m,
            Ok(_) => return invalid("`ram_mib` must be positive"),
            Err(msg) => return invalid(&msg),
        },
        None => DEFAULT_MEMORY_MIB,
    };

    let tier = match get_non_null(&obj, "tier") {
        Some(v) => match v.as_str().ok_or("`tier` must be a string") {
            Ok(s) => match parse_job_tier(s) {
                Ok(t) => t,
                Err(msg) => return invalid(&msg),
            },
            Err(msg) => return invalid(msg),
        },
        None => JobTier::OnDemand,
    };
    if let Err(resp) = ensure_batch_tier_enabled(state, tier, true) {
        return resp;
    }

    let runtime = match get_non_null(&obj, "runtime") {
        Some(v) => match v.as_str().ok_or("`runtime` must be a string") {
            Ok(s) => match parse_job_runtime(s) {
                Ok(rt) => rt,
                Err(super::create_parse::CreateParseError::InvalidRequest(msg))
                | Err(super::create_parse::CreateParseError::InvalidJobKind(msg))
                | Err(super::create_parse::CreateParseError::UnsupportedJobKind(msg)) => {
                    return invalid(&msg);
                }
            },
            Err(msg) => return invalid(msg),
        },
        None => JobRuntime::Rvisor,
    };
    if runtime == JobRuntime::Bare && !matches!(auth, AuthIdentity::Admin) {
        return HttpResponse::error(
            true,
            403,
            "Forbidden",
            "forbidden",
            "runtime `bare` requires the admin API key",
        );
    }
    if runtime == JobRuntime::Vivid {
        return invalid("runtime `vivid` does not support mesh memberships required by job groups");
    }

    let placement = match get_non_null(&obj, "placement") {
        Some(v) => match v.as_str() {
            Some(s) => match GroupPlacementMode::parse(s) {
                Ok(m) => m,
                Err(_) => return invalid(&format!("invalid `placement` `{s}`")),
            },
            None => return invalid("`placement` must be a string"),
        },
        None => GroupPlacementMode::Gang,
    };

    let locality = match get_non_null(&obj, "locality") {
        Some(v) => match v.as_str() {
            Some(s) => match GroupLocality::parse(s) {
                Ok(l) => l,
                Err(_) => return invalid(&format!("invalid `locality` `{s}`")),
            },
            None => return invalid("`locality` must be a string"),
        },
        None => GroupLocality::None,
    };

    let anti_affinity_host = match get_non_null(&obj, "anti_affinity_host") {
        Some(v) => match v.as_bool() {
            Some(b) => b,
            None => return invalid("`anti_affinity_host` must be a boolean"),
        },
        None => false,
    };

    let fate_sharing = match get_non_null(&obj, "fate_sharing") {
        Some(v) => match v.as_str() {
            Some(s) => match GroupFateSharing::parse(s) {
                Ok(f) => f,
                Err(_) => return invalid(&format!("invalid `fate_sharing` `{s}`")),
            },
            None => return invalid("`fate_sharing` must be a string"),
        },
        None => GroupFateSharing::Independent,
    };

    let gpu_affinity = match get_non_null(&obj, "gpu_affinity") {
        Some(v) => match parse_gpu_affinity_json(v) {
            Ok(a) => a,
            Err(msg) => return invalid(&msg),
        },
        None => GpuAffinitySpec::default(),
    };

    let master_port = match get_non_null(&obj, "master_port") {
        Some(v) => match v.as_u64().and_then(|n| u16::try_from(n).ok()) {
            Some(p) if p > 0 => p,
            _ => return invalid("`master_port` must be an integer in 1..=65535"),
        },
        None => DEFAULT_GROUP_MASTER_PORT,
    };

    let mut regions: Vec<String> = Vec::new();
    if let Some(v) = get_non_null(&obj, "regions") {
        let Some(arr) = v.as_array() else {
            return invalid("`regions` must be an array of strings");
        };
        for item in arr {
            let Some(s) = item.as_str() else {
                return invalid("`regions` elements must be strings");
            };
            if s.is_empty() {
                return invalid("`regions` elements must be non-empty");
            }
            if !regions.iter().any(|r| r == s) {
                regions.push(s.to_owned());
            }
        }
    }
    let region_fallback = match get_non_null(&obj, "region_fallback") {
        Some(v) => match v.as_bool() {
            Some(b) => b,
            None => return invalid("`region_fallback` must be a boolean"),
        },
        None => false,
    };

    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let group_id = match generate_group_id() {
        Ok(id) => id,
        Err(msg) => {
            return HttpResponse::error(true, 500, "Internal Server Error", "internal_error", &msg);
        }
    };
    let group_id_str = format_group_id(group_id);
    let mesh_id = group_mesh_id(group_id);
    let spec = JobGroupSpec {
        group_id,
        name: name.to_owned(),
        tenant_id,
        world_size,
        placement,
        locality,
        anti_affinity_host,
        fate_sharing,
        gpu_affinity,
        mesh_id,
        master_port,
    };
    if let Err(err) = spec.validate() {
        return invalid(&format!("invalid job group specification: {err}"));
    }

    // Optional multi-region fallback selection for the gang (#2902).
    let mut selected_region_id: u16 = 0;
    if !regions.is_empty()
        && let Some(ref router) = state.region_fallback
    {
        let demand = RegionFallbackDemand {
            cpu_millis: cpu_millis.saturating_mul(u32::from(world_size)),
            memory_mib: memory_mib.saturating_mul(u32::from(world_size)),
            gpu_count: 0,
            gpu_kind: GpuKind::ANY,
            tier,
            sensitive: false,
        };
        match router.select_region(&regions, region_fallback, &demand) {
            RegionFallbackDecision::Selected { region_id, .. } => {
                selected_region_id = region_id;
            }
            RegionFallbackDecision::Exhausted { skipped } => {
                let detail = skipped
                    .iter()
                    .map(|s| format!("{}:{}", s.region_name, s.reason))
                    .collect::<Vec<_>>()
                    .join(", ");
                return HttpResponse::error(
                    true,
                    503,
                    "Service Unavailable",
                    "regions_unavailable",
                    &format!("all candidate regions unavailable ({detail})"),
                );
            }
        }
    }

    // Validate bounded TLV PlacementSpec for the group (#2901).
    let placement_spec = PlacementSpec {
        gang_group_id: Some(group_id),
        gang_rank: Some(0),
        gang_world_size: Some(world_size),
        gpu_affinity: Some(gpu_affinity),
        fallback_regions: regions,
        region_fallback,
        exact_gpu_class: None,
        vivid_cpu_tag: None,
        vivid_machine_view_digest: None,
    };
    if let Err(err) = placement_spec.encode() {
        return invalid(&format!("invalid placement spec: {err}"));
    }

    let now_ms = state.now_unix_ms();
    let deadline_unix_ms = now_ms.saturating_add(DEFAULT_DEADLINE_OFFSET_MS);
    let target_shard = state.backend.shard_ids().into_iter().next().unwrap_or(0);
    let preemption = default_preemption(runtime);

    let mut member_job_ids = Vec::with_capacity(usize::from(world_size));
    for rank in 0..world_size {
        let mut spec_digest = [0u8; 32];
        if let Some(ref spec_store) = state.spec_store {
            let mut env = base_env.clone();
            env.extend(
                group_rendezvous_env(&group_id_str, name, rank, world_size, master_port)
                    .into_iter()
                    .map(|(k, v)| format!("{k}={v}")),
            );
            let inline = InlineSpec {
                image: Some(image.to_owned()),
                argv: command.clone(),
                env,
                tty: false,
                net_policy: None,
                ..InlineSpec::default()
            };
            let raw_id_allowed = !matches!(auth, AuthIdentity::Tenant(_));
            let composed = match spec_store.compose(
                inline,
                raw_id_allowed,
                |id| state.image_builds.tenant_owns_built_image(tenant_id, id),
                |opaque| {
                    state
                        .image_builds
                        .resolve_built_image(tenant_id, opaque)
                        .or_else(|| {
                            raw_id_allowed
                                .then(|| state.image_builds.resolve_built_image_any(opaque))
                                .flatten()
                        })
                },
            ) {
                Ok(c) => c,
                Err(err) => return compose_error_response(err, true),
            };
            if let Err(err) = spec_store.put(&composed) {
                return spec_store_unavailable(&err, true);
            }
            spec_digest = composed.id.digest;
        }

        let job_req = JobCreateRequest {
            gpu_count: 0,
            gpu_kind: GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            kind: JobKind::Sandbox,
            runtime,
            shape_class: 0,
            tenant_id,
            request_id: generate_request_id(),
            manifest_digest: [0u8; 32],
            spec_digest,
            cpu_millis,
            memory_mib,
            deadline_unix_ms,
            flags: CreateFlags::new(CreateMode::Create, tier, preemption, false),
            policy_id: 0,
            affinity_hint: AffinityHint {
                region_id: selected_region_id,
                ..AffinityHint::default()
            },
            job_id: JobId::ZERO,
            batch_start_deadline_unix_ms: 0,
            expected_incarnation: 0,
            environment_id: 0,
            mesh_ids: [mesh_id, 0, 0, 0],
            attribution_id: [0u8; 16],
            origin_request_id: [0u8; 16],
        };

        match state
            .backend
            .append_create_to_shard(target_shard, job_req, now_ms)
        {
            Ok(Ok(outcome)) => member_job_ids.push(outcome.job_id),
            Ok(Err(msg)) => {
                return HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "create_rejected",
                    &format!("failed to create group member rank {rank}: {msg}"),
                );
            }
            Err(err) => return backend_unavailable_response(&err, true),
        }
    }

    match state
        .backend
        .register_group_on_shard(target_shard, spec, member_job_ids, now_ms)
    {
        Ok(Ok(())) => {}
        Ok(Err(msg)) => {
            return HttpResponse::error(true, 409, "Conflict", "group_conflict", &msg);
        }
        Err(err) => return backend_unavailable_response(&err, true),
    }

    let group_state = match state.backend.get_group(group_id) {
        Ok(Some(g)) => g,
        Ok(None) => {
            return HttpResponse::error(
                true,
                500,
                "Internal Server Error",
                "internal_error",
                "registered job group not found",
            );
        }
        Err(err) => return backend_unavailable_response(&err, true),
    };

    HttpResponse::json(201, "Created", &job_group_to_json(&group_state, state))
}

fn handle_list_job_groups(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let tenant_filter = match auth {
        AuthIdentity::Tenant(tid) => Some(tid),
        AuthIdentity::Admin | AuthIdentity::Unauthenticated => None,
    };
    let limit = match req.query_param("limit") {
        Some(raw) => match raw.trim().parse::<usize>() {
            Ok(n) if n >= 1 => n.min(MAX_LIST_LIMIT),
            _ => {
                return HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    "invalid `limit` query parameter",
                );
            }
        },
        None => DEFAULT_LIST_LIMIT,
    };
    let cursor_id = match req.query_param("cursor") {
        Some(raw) if !raw.is_empty() => match parse_group_id(raw) {
            Ok(id) => Some(id),
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
            }
        },
        _ => None,
    };

    let groups = match state.backend.list_groups(tenant_filter) {
        Ok(g) => g,
        Err(err) => return backend_unavailable_response(&err, true),
    };

    let mut filtered: Vec<JobGroupState> = groups
        .into_iter()
        .filter(|g| cursor_id.is_none_or(|c| g.spec.group_id > c))
        .collect();
    let has_more = filtered.len() > limit;
    filtered.truncate(limit);
    let next_cursor = if has_more {
        filtered.last().map(|g| format_group_id(g.spec.group_id))
    } else {
        None
    };

    let mut obj = JsonObject::new();
    obj.insert(
        "items".into(),
        JsonValue::Array(
            filtered
                .iter()
                .map(|g| job_group_to_json(g, state))
                .collect(),
        ),
    );
    if let Some(cursor) = next_cursor {
        obj.insert("next_cursor".into(), JsonValue::from(cursor));
    }
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_get_job_group(
    raw_id: &str,
    _req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let group_id = match parse_group_id(raw_id) {
        Ok(id) => id,
        Err(msg) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg),
    };
    let group = match state.backend.get_group(group_id) {
        Ok(Some(g)) => g,
        Ok(None) => {
            return HttpResponse::error(
                true,
                404,
                "Not Found",
                "not_found",
                &format!("job group {raw_id} not found"),
            );
        }
        Err(err) => return backend_unavailable_response(&err, true),
    };
    if let AuthIdentity::Tenant(tid) = auth
        && group.spec.tenant_id != tid
    {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("job group {raw_id} not found"),
        );
    }
    HttpResponse::json(200, "OK", &job_group_to_json(&group, state))
}

fn handle_delete_job_group(
    raw_id: &str,
    _req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let group_id = match parse_group_id(raw_id) {
        Ok(id) => id,
        Err(msg) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg),
    };
    let group = match state.backend.get_group(group_id) {
        Ok(Some(g)) => g,
        Ok(None) => {
            return HttpResponse::error(
                true,
                404,
                "Not Found",
                "not_found",
                &format!("job group {raw_id} not found"),
            );
        }
        Err(err) => return backend_unavailable_response(&err, true),
    };
    if let AuthIdentity::Tenant(tid) = auth
        && group.spec.tenant_id != tid
    {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("job group {raw_id} not found"),
        );
    }

    match state.backend.remove_group(group_id) {
        Ok(Ok(true)) => deleted_response(&format_group_id(group_id)),
        Ok(Ok(false)) => HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("job group {raw_id} not found"),
        ),
        Ok(Err(msg)) => HttpResponse::error(true, 409, "Conflict", "group_conflict", &msg),
        Err(err) => backend_unavailable_response(&err, true),
    }
}

fn gpu_affinity_to_json(spec: &GpuAffinitySpec) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert(
        "min_interconnect".into(),
        JsonValue::from(spec.min_interconnect.as_str()),
    );
    obj.insert(
        "require_same_az".into(),
        JsonValue::from(spec.require_same_az),
    );
    obj.insert(
        "require_same_nvlink_fabric".into(),
        JsonValue::from(spec.require_same_nvlink_fabric),
    );
    obj.insert(
        "require_single_nvlink_island".into(),
        JsonValue::from(spec.require_single_nvlink_island),
    );
    obj.insert(
        "min_nvlink_links_per_gpu".into(),
        JsonValue::from(u64::from(spec.min_nvlink_links_per_gpu)),
    );
    JsonValue::Object(obj)
}

fn job_group_to_json(group: &JobGroupState, state: &ApiState) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert(
        "id".into(),
        JsonValue::from(format_group_id(group.spec.group_id)),
    );
    obj.insert("name".into(), JsonValue::from(group.spec.name.clone()));
    obj.insert(
        "world_size".into(),
        JsonValue::from(u64::from(group.spec.world_size)),
    );
    obj.insert(
        "placement".into(),
        JsonValue::from(group.spec.placement.as_str()),
    );
    obj.insert(
        "locality".into(),
        JsonValue::from(group.spec.locality.as_str()),
    );
    obj.insert(
        "anti_affinity_host".into(),
        JsonValue::from(group.spec.anti_affinity_host),
    );
    obj.insert(
        "fate_sharing".into(),
        JsonValue::from(group.spec.fate_sharing.as_str()),
    );
    obj.insert(
        "gpu_affinity".into(),
        gpu_affinity_to_json(&group.spec.gpu_affinity),
    );
    obj.insert(
        "master_addr".into(),
        JsonValue::from(group_master_addr(&group.spec.name)),
    );
    obj.insert(
        "master_port".into(),
        JsonValue::from(u64::from(group.spec.master_port)),
    );

    let mut members = Vec::with_capacity(group.members.len());
    for m in &group.members {
        let mut mobj = JsonObject::new();
        mobj.insert("rank".into(), JsonValue::from(u64::from(m.rank)));
        mobj.insert("job_id".into(), JsonValue::from(m.job_id.to_string()));
        mobj.insert("alias".into(), JsonValue::from(group_member_alias(m.rank)));
        let queried = state.backend.query_job(m.job_id).ok();
        let exit_reason = queried.as_ref().and_then(|q| q.exit.map(|e| e.reason));
        mobj.insert(
            "state".into(),
            JsonValue::from(sandbox_state_str(m.state, exit_reason)),
        );
        if let Some(worker_id) = queried
            .as_ref()
            .and_then(|q| q.placement.map(|p| p.worker_id))
        {
            mobj.insert(
                "worker_id".into(),
                JsonValue::from(format_worker_id(worker_id).to_string()),
            );
        }
        members.push(JsonValue::Object(mobj));
    }
    obj.insert("members".into(), JsonValue::Array(members));
    obj.insert(
        "created_unix_ms".into(),
        JsonValue::from(group.created_unix_ms),
    );
    obj.insert(
        "updated_unix_ms".into(),
        JsonValue::from(group.updated_unix_ms),
    );
    JsonValue::Object(obj)
}
