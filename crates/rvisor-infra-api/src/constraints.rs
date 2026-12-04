//! Canonical `#794` scheduling constraints JSON parser, validator, and `JobCreateRequest` wiring.
//!
//! Uses the shared [`rvisor_protocol::constraints`] schema and field constants as the single
//! source of truth for defaults, bounds, burst rules, and validation.

use rvisor_protocol::constraints::{
    GpuRequirement, GuestArch, GuestOs, JobSchedulingConstraints, LogicalRegion, MAX_CPU_CAPS,
    ResourceRange, fields, from_f32_score, vcpus_f32_to_millis,
};
use rvisor_protocol::{JobCreateRequest, MIN_DISK_MIB, MIN_RAM_MIB, MIN_VCPU_MILLIS};

use crate::json::{JsonNumber, JsonObject, JsonValue, parse_json};
use crate::routes::get_non_null;

const CONSTRAINT_KEYS: [&str; 13] = [
    fields::ARCH,
    fields::OS,
    fields::CPU_CAPS,
    fields::CPU_PERF,
    fields::CPU_CLASS,
    fields::GPU,
    fields::REGION,
    fields::VCPUS,
    fields::VCPUS_LIMIT,
    fields::RAM_MIB,
    fields::RAM_MIB_LIMIT,
    fields::DISK_MIB,
    fields::SENSITIVE,
];

/// Return `true` when any canonical scheduling constraint field is present and non-null.
pub(crate) fn has_scheduling_constraints(obj: &JsonObject) -> bool {
    CONSTRAINT_KEYS
        .iter()
        .any(|key| get_non_null(obj, key).is_some())
}

/// Parse and validate [`JobSchedulingConstraints`] from a JSON string object.
///
/// Returns `Ok(None)` when none of the canonical scheduling constraint fields are present.
pub fn parse_scheduling_constraints_str(
    json: &str,
) -> Result<Option<JobSchedulingConstraints>, String> {
    let val = parse_json(json).map_err(|e| format!("invalid JSON: {e}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "scheduling constraints payload must be a JSON object".to_owned())?;
    parse_scheduling_constraints_json(obj)
}

/// Parse and validate [`JobSchedulingConstraints`] from a parsed `POST /v1/sandboxes` JSON object.
///
/// Returns `Ok(None)` when none of the canonical `#794` scheduling constraint fields are present,
/// preserving 100% backward compatibility with legacy `cpu_millis` / `memory_mib` requests.
pub(crate) fn parse_scheduling_constraints_json(
    obj: &JsonObject,
) -> Result<Option<JobSchedulingConstraints>, String> {
    if !has_scheduling_constraints(obj) {
        return Ok(None);
    }

    let mut constraints = JobSchedulingConstraints::default();

    if let Some(v) = get_non_null(obj, fields::ARCH) {
        let s = v
            .as_str()
            .ok_or_else(|| format!("`{}` must be a string", fields::ARCH))?;
        constraints.arch = Some(GuestArch::parse(s).map_err(|e| e.to_string())?);
    }

    if let Some(v) = get_non_null(obj, fields::OS) {
        let s = v
            .as_str()
            .ok_or_else(|| format!("`{}` must be a string", fields::OS))?;
        constraints.os = GuestOs::parse(s).map_err(|e| e.to_string())?;
    }

    if let Some(v) = get_non_null(obj, fields::CPU_CAPS) {
        let items = v
            .as_array()
            .ok_or_else(|| format!("`{}` must be an array of strings", fields::CPU_CAPS))?;
        if items.len() > MAX_CPU_CAPS {
            return Err(format!(
                "too many {}: {} exceeds maximum {MAX_CPU_CAPS}",
                fields::CPU_CAPS,
                items.len()
            ));
        }
        let mut caps = Vec::with_capacity(items.len());
        for item in items {
            let s = item
                .as_str()
                .ok_or_else(|| format!("`{}` entries must be strings", fields::CPU_CAPS))?;
            caps.push(s.to_owned());
        }
        constraints.cpu_caps = caps;
    }

    if let Some(v) = get_non_null(obj, fields::CPU_PERF) {
        let score = parse_json_f32(v, fields::CPU_PERF)?;
        constraints.cpu_perf = Some(from_f32_score(score).map_err(|e| e.to_string())?);
    }

    if let Some(v) = get_non_null(obj, fields::CPU_CLASS) {
        let s = v
            .as_str()
            .ok_or_else(|| format!("`{}` must be a string", fields::CPU_CLASS))?;
        constraints.cpu_class = Some(s.to_owned());
    }

    if let Some(v) = get_non_null(obj, fields::GPU) {
        let gpu_obj = v
            .as_object()
            .ok_or_else(|| format!("`{}` must be an object", fields::GPU))?;
        let kind = get_non_null(gpu_obj, fields::GPU_KIND)
            .and_then(JsonValue::as_str)
            .ok_or_else(|| {
                format!(
                    "`{}.{}` is required and must be a string",
                    fields::GPU,
                    fields::GPU_KIND
                )
            })?
            .to_owned();
        let count_u64 = get_non_null(gpu_obj, fields::GPU_COUNT)
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| {
                format!(
                    "`{}.{}` is required and must be an unsigned integer",
                    fields::GPU,
                    fields::GPU_COUNT
                )
            })?;
        let count = u16::try_from(count_u64).map_err(|_| {
            format!(
                "`{}.{}` must fit in an unsigned 16-bit integer",
                fields::GPU,
                fields::GPU_COUNT
            )
        })?;
        constraints.gpu = Some(GpuRequirement { kind, count });
    }

    if let Some(v) = get_non_null(obj, fields::REGION) {
        let s = v
            .as_str()
            .ok_or_else(|| format!("`{}` must be a string", fields::REGION))?;
        let region = LogicalRegion::parse(s).map_err(|e| e.to_string())?;
        constraints.region = Some(region.as_str().to_owned());
    }

    let vcpus_val = get_non_null(obj, fields::VCPUS);
    let vcpus_limit_val = get_non_null(obj, fields::VCPUS_LIMIT);
    if (vcpus_val.is_some() || vcpus_limit_val.is_some())
        && get_non_null(obj, "cpu_millis").is_some()
    {
        return Err(format!(
            "cannot specify both `{}`/`{}` and legacy `cpu_millis`",
            fields::VCPUS,
            fields::VCPUS_LIMIT
        ));
    }
    constraints.vcpus_millis = parse_vcpus_range(vcpus_val, vcpus_limit_val)?;

    let ram_val = get_non_null(obj, fields::RAM_MIB);
    let ram_limit_val = get_non_null(obj, fields::RAM_MIB_LIMIT);
    if (ram_val.is_some() || ram_limit_val.is_some()) && get_non_null(obj, "memory_mib").is_some() {
        return Err(format!(
            "cannot specify both `{}`/`{}` and legacy `memory_mib`",
            fields::RAM_MIB,
            fields::RAM_MIB_LIMIT
        ));
    }
    constraints.ram_mib = parse_ram_range(ram_val, ram_limit_val)?;

    if let Some(v) = get_non_null(obj, fields::DISK_MIB) {
        constraints.disk_mib = v
            .as_u64()
            .ok_or_else(|| format!("`{}` must be an unsigned integer", fields::DISK_MIB))?;
    } else {
        constraints.disk_mib = MIN_DISK_MIB;
    }

    if let Some(v) = get_non_null(obj, fields::SENSITIVE) {
        constraints.sensitive = v
            .as_bool()
            .ok_or_else(|| format!("`{}` must be a boolean", fields::SENSITIVE))?;
    }

    constraints.validate().map_err(|e| e.to_string())?;
    Ok(Some(constraints))
}

/// Apply validated [`JobSchedulingConstraints`] onto a [`JobCreateRequest`].
///
/// Sets `CreateFlags::with_sensitive` from `constraints.sensitive`, sets `req.cpu_millis` to
/// `constraints.vcpus_millis.requested`, and sets `req.memory_mib` to
/// `constraints.ram_mib.requested` (bounds-checked to `u32`).
pub fn apply_constraints_to_create_request(
    constraints: &JobSchedulingConstraints,
    req: &mut JobCreateRequest,
) -> Result<(), String> {
    apply_constraints_selective(constraints, true, true, req)
}

pub(crate) fn apply_constraints_selective(
    constraints: &JobSchedulingConstraints,
    apply_vcpus: bool,
    apply_ram_mib: bool,
    req: &mut JobCreateRequest,
) -> Result<(), String> {
    (req.gpu_count, req.gpu_kind) = match &constraints.gpu {
        Some(gpu) => {
            if req.runtime != rvisor_protocol::JobRuntime::Rvisor
                || !matches!(
                    req.kind,
                    rvisor_protocol::JobKind::Sandbox | rvisor_protocol::JobKind::Function
                )
            {
                return Err("gpu requires a sandbox or function with runtime rvisor".into());
            }
            gpu.validate().map_err(|e| e.to_string())?;
            (
                gpu.count,
                rvisor_protocol::GpuKind::new(&gpu.kind).map_err(|e| e.to_string())?,
            )
        }
        None => (0, rvisor_protocol::GpuKind::ANY),
    };
    req.flags = req.flags.with_sensitive(constraints.sensitive);
    if apply_vcpus {
        req.cpu_millis = constraints.vcpus_millis.requested;
    }
    if apply_ram_mib {
        req.memory_mib = u32::try_from(constraints.ram_mib.requested).map_err(|_| {
            format!(
                "`{}` ({}) exceeds maximum supported 32-bit MiB value",
                fields::RAM_MIB,
                constraints.ram_mib.requested
            )
        })?;
    }
    Ok(())
}

fn parse_json_f32(val: &JsonValue, field: &str) -> Result<f32, String> {
    let f = match val {
        JsonValue::Number(JsonNumber::Uint(v)) => *v as f64,
        JsonValue::Number(JsonNumber::Int(v)) => *v as f64,
        JsonValue::Number(JsonNumber::Float(v)) => *v,
        _ => return Err(format!("`{field}` must be a number")),
    };
    if !f.is_finite() || f > f64::from(f32::MAX) || f < f64::from(f32::MIN) {
        return Err(format!("`{field}` must be a finite number within range"));
    }
    Ok(f as f32)
}

fn parse_vcpu_millis(val: &JsonValue, field: &str) -> Result<u32, String> {
    let f = parse_json_f32(val, field)?;
    vcpus_f32_to_millis(f).map_err(|e| format!("invalid `{field}`: {e}"))
}

fn parse_vcpus_range(
    vcpus_val: Option<&JsonValue>,
    vcpus_limit_val: Option<&JsonValue>,
) -> Result<ResourceRange<u32>, String> {
    match vcpus_val {
        Some(JsonValue::Object(map)) => {
            if vcpus_limit_val.is_some() {
                return Err(format!(
                    "cannot specify both `{}` object and `{}`",
                    fields::VCPUS,
                    fields::VCPUS_LIMIT
                ));
            }
            let req_val = get_non_null(map, "requested")
                .ok_or_else(|| format!("`{}.requested` is required", fields::VCPUS))?;
            let requested = parse_vcpu_millis(req_val, "vcpus.requested")?;
            let limit = match get_non_null(map, "limit") {
                Some(lim_val) => parse_vcpu_millis(lim_val, "vcpus.limit")?,
                None => requested,
            };
            Ok(ResourceRange::burstable(requested, limit))
        }
        Some(v @ JsonValue::Number(_)) => {
            let requested = parse_vcpu_millis(v, fields::VCPUS)?;
            let limit = match vcpus_limit_val {
                Some(lim_val) => parse_vcpu_millis(lim_val, fields::VCPUS_LIMIT)?,
                None => requested,
            };
            Ok(ResourceRange::burstable(requested, limit))
        }
        Some(_) => Err(format!(
            "`{}` must be a number or an object `{{\"requested\": ..., \"limit\": ...}}`",
            fields::VCPUS
        )),
        None => {
            let requested = MIN_VCPU_MILLIS;
            let limit = match vcpus_limit_val {
                Some(lim_val) => parse_vcpu_millis(lim_val, fields::VCPUS_LIMIT)?,
                None => requested,
            };
            Ok(ResourceRange::burstable(requested, limit))
        }
    }
}

fn parse_ram_u64(val: &JsonValue, field: &str) -> Result<u64, String> {
    val.as_u64()
        .ok_or_else(|| format!("`{field}` must be an unsigned integer"))
}

fn parse_ram_range(
    ram_val: Option<&JsonValue>,
    ram_limit_val: Option<&JsonValue>,
) -> Result<ResourceRange<u64>, String> {
    match ram_val {
        Some(JsonValue::Object(map)) => {
            if ram_limit_val.is_some() {
                return Err(format!(
                    "cannot specify both `{}` object and `{}`",
                    fields::RAM_MIB,
                    fields::RAM_MIB_LIMIT
                ));
            }
            let req_val = get_non_null(map, "requested")
                .ok_or_else(|| format!("`{}.requested` is required", fields::RAM_MIB))?;
            let requested = parse_ram_u64(req_val, "ram_mib.requested")?;
            let limit = match get_non_null(map, "limit") {
                Some(lim_val) => parse_ram_u64(lim_val, "ram_mib.limit")?,
                None => requested,
            };
            Ok(ResourceRange::burstable(requested, limit))
        }
        Some(v @ JsonValue::Number(_)) => {
            let requested = parse_ram_u64(v, fields::RAM_MIB)?;
            let limit = match ram_limit_val {
                Some(lim_val) => parse_ram_u64(lim_val, fields::RAM_MIB_LIMIT)?,
                None => requested,
            };
            Ok(ResourceRange::burstable(requested, limit))
        }
        Some(_) => Err(format!(
            "`{}` must be an unsigned integer or an object `{{\"requested\": ..., \"limit\": ...}}`",
            fields::RAM_MIB
        )),
        None => {
            let requested = u64::from(MIN_RAM_MIB);
            let limit = match ram_limit_val {
                Some(lim_val) => parse_ram_u64(lim_val, fields::RAM_MIB_LIMIT)?,
                None => requested,
            };
            Ok(ResourceRange::burstable(requested, limit))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_protocol::{
        AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, HashAlgorithm, JobId, JobKind,
        JobRuntime, JobTier, PreemptionOutcome, RECORD_VERSION,
    };

    fn dummy_create_request() -> JobCreateRequest {
        JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            kind: JobKind::Sandbox,
            runtime: JobRuntime::Rvisor,
            shape_class: 0,
            tenant_id: 1,
            request_id: [0u8; 16],
            manifest_digest: [0u8; 32],
            spec_digest: [0u8; 32],
            cpu_millis: 1000,
            memory_mib: 512,
            deadline_unix_ms: 0,
            flags: CreateFlags::new(
                CreateMode::Create,
                JobTier::OnDemand,
                PreemptionOutcome::Move,
                false,
            ),
            policy_id: 0,
            affinity_hint: AffinityHint::default(),
            job_id: JobId::ZERO,
            batch_start_deadline_unix_ms: 0,
            expected_incarnation: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            attribution_id: [0; 16],
            origin_request_id: [0; 16],
        }
    }

    #[test]
    fn absent_constraints_return_none() {
        let parsed = parse_scheduling_constraints_str(r#"{"cpu_millis":500,"memory_mib":256}"#)
            .expect("legacy payload");
        assert!(parsed.is_none());
    }

    #[test]
    fn parses_full_constraints_and_flat_limits() {
        let parsed = parse_scheduling_constraints_str(
            r#"{
                "arch": "aarch64",
                "os": "linux",
                "cpu_caps": ["neon", "sve2"],
                "cpu_perf": 1.5,
                "cpu_class": "graviton4",
                "gpu": {"kind": "h100", "count": 2},
                "region": "us-west",
                "vcpus": 0.25,
                "vcpus_limit": 1.5,
                "ram_mib": 256,
                "ram_mib_limit": 2048,
                "disk_mib": 20480,
                "sensitive": false
            }"#,
        )
        .expect("valid constraints")
        .expect("some constraints");

        assert_eq!(parsed.arch, Some(GuestArch::Aarch64));
        assert_eq!(parsed.os, GuestOs::Linux);
        assert_eq!(parsed.cpu_caps, vec!["neon", "sve2"]);
        assert_eq!(parsed.cpu_perf, Some(150));
        assert_eq!(parsed.cpu_class.as_deref(), Some("graviton4"));
        assert_eq!(
            parsed.gpu,
            Some(GpuRequirement {
                kind: "h100".into(),
                count: 2
            })
        );
        assert_eq!(parsed.region.as_deref(), Some("us-west"));
        assert_eq!(parsed.vcpus_millis, ResourceRange::burstable(250, 1500));
        assert_eq!(parsed.ram_mib, ResourceRange::burstable(256, 2048));
        assert_eq!(parsed.disk_mib, 20_480);
        assert!(!parsed.sensitive);

        let mut req = dummy_create_request();
        apply_constraints_to_create_request(&parsed, &mut req).expect("apply");
        assert_eq!(req.gpu_count, 2);
        assert_eq!(req.gpu_kind.as_str(), "h100");
        assert_eq!(req.cpu_millis, 250);
        assert_eq!(req.memory_mib, 256);
        assert!(!req.flags.is_sensitive());
    }

    #[test]
    fn gpu_constraint_requires_supported_runtime_kind_and_length() {
        let error =
            parse_scheduling_constraints_str(r#"{"gpu":{"kind":"12345678901234567","count":1}}"#)
                .unwrap_err();
        assert!(
            error.contains("gpu.kind") && error.contains("16"),
            "{error}"
        );
        let constraints = parse_scheduling_constraints_str(r#"{"gpu":{"kind":"L40S","count":1}}"#)
            .unwrap()
            .unwrap();
        let mut req = dummy_create_request();
        for runtime in [
            rvisor_protocol::JobRuntime::Bare,
            rvisor_protocol::JobRuntime::Vivid,
        ] {
            req.runtime = runtime;
            assert!(
                apply_constraints_to_create_request(&constraints, &mut req)
                    .unwrap_err()
                    .contains("gpu")
            );
        }
        req.runtime = rvisor_protocol::JobRuntime::Rvisor;
        for kind in [
            rvisor_protocol::JobKind::ImageBuild,
            rvisor_protocol::JobKind::Workflow,
        ] {
            req.kind = kind;
            assert!(
                apply_constraints_to_create_request(&constraints, &mut req)
                    .unwrap_err()
                    .contains("gpu")
            );
        }
        req.kind = rvisor_protocol::JobKind::Function;
        apply_constraints_to_create_request(&constraints, &mut req).unwrap();
        assert_eq!((req.gpu_count, req.gpu_kind.as_str()), (1, "l40s"));
        apply_constraints_to_create_request(&JobSchedulingConstraints::default(), &mut req)
            .unwrap();
        assert_eq!((req.gpu_count, req.gpu_kind.as_str()), (0, ""));
    }

    #[test]
    fn rejects_sensitive_burstable_and_conflicts() {
        assert!(
            parse_scheduling_constraints_str(
                r#"{"vcpus":{"requested":0.25,"limit":1.0},"sensitive":true}"#
            )
            .is_err()
        );
        assert!(
            parse_scheduling_constraints_str(
                r#"{"ram_mib":{"requested":256,"limit":512},"sensitive":true}"#
            )
            .is_err()
        );
        assert!(parse_scheduling_constraints_str(r#"{"vcpus":0.5,"cpu_millis":500}"#).is_err());
        assert!(parse_scheduling_constraints_str(r#"{"ram_mib":512,"memory_mib":512}"#).is_err());
        assert!(
            parse_scheduling_constraints_str(
                r#"{"vcpus":{"requested":0.5,"limit":1.0},"vcpus_limit":2.0}"#
            )
            .is_err()
        );
        assert!(
            parse_scheduling_constraints_str(
                r#"{"ram_mib":{"requested":256,"limit":512},"ram_mib_limit":1024}"#
            )
            .is_err()
        );
    }

    #[test]
    fn apply_sets_sensitive_flag_and_bounds_checks_ram() {
        let mut c = JobSchedulingConstraints {
            sensitive: true,
            vcpus_millis: ResourceRange::fixed(125),
            ram_mib: ResourceRange::fixed(256),
            ..Default::default()
        };
        let mut req = dummy_create_request();
        apply_constraints_to_create_request(&c, &mut req).expect("apply");
        assert!(req.flags.is_sensitive());
        assert_eq!(req.cpu_millis, 125);
        assert_eq!(req.memory_mib, 256);

        c.ram_mib = ResourceRange::fixed(u64::from(u32::MAX) + 1);
        assert!(apply_constraints_to_create_request(&c, &mut req).is_err());
    }
}
