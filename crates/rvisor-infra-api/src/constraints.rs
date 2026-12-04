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
#[path = "constraints_test.rs"]
mod tests;
