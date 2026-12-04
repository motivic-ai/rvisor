//! Canonical JSON serialization and bounded `rvisor_common::json` deserialization for
//! [`MachineCatalogSnapshot`].

use std::fmt::Write as _;
use std::str::FromStr;

use rvisor_common::json::{JsonError, Map, Value, parse_str};

use crate::registry::{CloudProvider, MachineCatalogEntry, MachineProfile, NumaGeometry};

use super::{CatalogError, MAX_CATALOG_JSON_BYTES, MAX_CATALOG_PROFILES, MachineCatalogSnapshot};

pub(super) fn to_canonical_json(snapshot: &MachineCatalogSnapshot) -> String {
    let mut sorted: Vec<&MachineCatalogEntry> = snapshot.profiles.iter().collect();
    sorted.sort_by(|a, b| {
        a.profile
            .machine_type
            .cmp(&b.profile.machine_type)
            .then_with(|| a.provider.cmp(&b.provider))
    });

    let mut out = String::with_capacity(256 + sorted.len() * 384);
    out.push_str("{\"generated_at_unix_secs\":");
    let _ = write!(out, "{}", snapshot.generated_at_unix_secs);
    out.push_str(",\"profiles\":[");

    for (idx, entry) in sorted.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        write_catalog_entry_json(&mut out, entry);
    }

    out.push_str("],\"schema_version\":");
    let _ = write!(out, "{}", snapshot.schema_version);
    out.push('}');
    out
}

/// Verify that an already syntax-validated RFC 8259 JSON string contains no duplicate object keys
/// at any nesting depth (including keys that collide after JSON string unescaping).
fn reject_duplicate_json_keys(input: &str) -> Result<(), CatalogError> {
    enum Frame {
        Array,
        Object {
            keys: std::collections::HashSet<String>,
            expect_key: bool,
        },
    }

    let bytes = input.as_bytes();
    let mut stack: Vec<Frame> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => {
                stack.push(Frame::Object {
                    keys: std::collections::HashSet::new(),
                    expect_key: true,
                });
                i += 1;
            }
            b'[' => {
                stack.push(Frame::Array);
                i += 1;
            }
            b'}' | b']' => {
                stack.pop();
                i += 1;
            }
            b',' => {
                if let Some(Frame::Object { expect_key, .. }) = stack.last_mut() {
                    *expect_key = true;
                }
                i += 1;
            }
            b':' => {
                if let Some(Frame::Object { expect_key, .. }) = stack.last_mut() {
                    *expect_key = false;
                }
                i += 1;
            }
            b'"' => {
                let start = i;
                i += 1;
                let mut escaped = false;
                while i < bytes.len() {
                    let b = bytes[i];
                    i += 1;
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'"' {
                        break;
                    }
                }
                if let Some(Frame::Object { keys, expect_key }) = stack.last_mut()
                    && *expect_key
                {
                    let raw = &input[start..i];
                    let Value::String(decoded) =
                        parse_str(raw, raw.len()).map_err(|err| CatalogError::JsonParse {
                            offset: start,
                            detail: err.to_string(),
                        })?
                    else {
                        return Err(CatalogError::JsonParse {
                            offset: start,
                            detail: format!("expected JSON key string, got {raw:?}"),
                        });
                    };
                    if !keys.insert(decoded.clone()) {
                        return Err(CatalogError::JsonParse {
                            offset: start,
                            detail: format!("duplicate JSON object key {decoded:?}"),
                        });
                    }
                    *expect_key = false;
                }
            }
            _ => i += 1,
        }
    }
    Ok(())
}

pub(super) fn from_json_unvalidated(input: &str) -> Result<MachineCatalogSnapshot, CatalogError> {
    let root = parse_str(input, MAX_CATALOG_JSON_BYTES).map_err(|err| match err {
        JsonError::TooLarge { len, max } => CatalogError::InputTooLarge {
            bytes: len,
            max_bytes: max,
        },
        other => CatalogError::JsonParse {
            offset: 0,
            detail: other.to_string(),
        },
    })?;
    reject_duplicate_json_keys(input)?;
    decode_snapshot(root)
}

fn write_catalog_entry_json(out: &mut String, entry: &MachineCatalogEntry) {
    let p = &entry.profile;
    out.push('{');

    out.push_str("\"arch\":");
    write_json_str(out, &p.arch);

    out.push_str(",\"chiplet_count\":");
    let _ = write!(out, "{}", entry.chiplet_count);

    out.push_str(",\"cpu_caps_mask\":");
    let _ = write!(out, "{}", entry.cpu_caps_mask);

    out.push_str(",\"cpu_class\":");
    write_json_str(out, &entry.cpu_class);

    out.push_str(",\"cpu_millis\":");
    let _ = write!(out, "{}", p.cpu_millis);

    out.push_str(",\"cpu_perf_score\":");
    write_json_f32(out, p.cpu_perf_score);

    out.push_str(",\"disk_mib\":");
    let _ = write!(out, "{}", p.disk_mib);

    out.push_str(",\"gpu_count\":");
    let _ = write!(out, "{}", p.gpu_count);

    out.push_str(",\"gpu_kind\":");
    match &p.gpu_kind {
        Some(kind) => write_json_str(out, kind),
        None => out.push_str("null"),
    }

    out.push_str(",\"hourly_on_demand_millicents\":");
    let _ = write!(out, "{}", entry.hourly_on_demand_millicents);

    out.push_str(",\"hourly_spot_millicents\":");
    let _ = write!(out, "{}", entry.hourly_spot_millicents);

    out.push_str(",\"machine_type\":");
    write_json_str(out, &p.machine_type);

    out.push_str(",\"numa_nodes\":");
    let _ = write!(out, "{}", p.numa_nodes);

    out.push_str(",\"numa_topology\":{\"chiplets_per_node\":");
    let _ = write!(out, "{}", entry.numa_topology.chiplets_per_node);
    out.push_str(",\"cores_per_node\":");
    let _ = write!(out, "{}", entry.numa_topology.cores_per_node);
    out.push_str(",\"nodes\":");
    let _ = write!(out, "{}", entry.numa_topology.nodes);
    out.push_str(",\"ram_mib_per_node\":");
    let _ = write!(out, "{}", entry.numa_topology.ram_mib_per_node);
    out.push('}');

    out.push_str(",\"provider\":");
    write_json_str(out, entry.provider.as_str());

    out.push_str(",\"ram_mib\":");
    let _ = write!(out, "{}", p.ram_mib);

    out.push_str(",\"sensitive_pool_eligible\":");
    out.push_str(if entry.sensitive_pool_eligible {
        "true"
    } else {
        "false"
    });

    out.push('}');
}

fn write_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_json_f32(out: &mut String, v: f32) {
    if !v.is_finite() {
        out.push_str("null");
        return;
    }
    let formatted = v.to_string();
    out.push_str(&formatted);
    if !formatted.contains('.') && !formatted.contains('e') && !formatted.contains('E') {
        out.push_str(".0");
    }
}

fn decode_snapshot(root: Value) -> Result<MachineCatalogSnapshot, CatalogError> {
    let mut obj = expect_object(root, "root")?;
    let schema_version = take_u32(&mut obj, "schema_version")?;
    let generated_at_unix_secs = take_u64(&mut obj, "generated_at_unix_secs")?;
    let profiles_val = take_required(&mut obj, "profiles")?;
    reject_unknown_fields(&obj, "root")?;

    let Value::Array(items) = profiles_val else {
        return Err(json_schema_err("field 'profiles' must be an array"));
    };
    if items.len() > MAX_CATALOG_PROFILES {
        return Err(CatalogError::TooManyProfiles {
            count: items.len(),
            max: MAX_CATALOG_PROFILES,
        });
    }

    let mut profiles = Vec::with_capacity(items.len());
    for item in items {
        profiles.push(decode_catalog_entry(item)?);
    }

    Ok(MachineCatalogSnapshot {
        schema_version,
        generated_at_unix_secs,
        profiles,
    })
}

fn decode_catalog_entry(val: Value) -> Result<MachineCatalogEntry, CatalogError> {
    let mut obj = expect_object(val, "profile")?;

    let machine_type = take_string(&mut obj, "machine_type")?;
    let arch = take_string(&mut obj, "arch")?;
    let cpu_millis = take_u32(&mut obj, "cpu_millis")?;
    let ram_mib = take_u64(&mut obj, "ram_mib")?;
    let disk_mib = take_u64(&mut obj, "disk_mib")?;
    let cpu_perf_score = take_f32(&mut obj, "cpu_perf_score")?;
    let numa_nodes = take_u16(&mut obj, "numa_nodes")?;
    let gpu_kind = take_optional_string(&mut obj, "gpu_kind")?;
    let gpu_count = take_u16(&mut obj, "gpu_count")?;

    let provider_str = take_string(&mut obj, "provider")?;
    let provider = CloudProvider::from_str(&provider_str).map_err(CatalogError::Registry)?;
    let cpu_class = take_string(&mut obj, "cpu_class")?;
    let cpu_caps_mask = take_u64(&mut obj, "cpu_caps_mask")?;

    let numa_val = take_required(&mut obj, "numa_topology")?;
    let numa_topology = decode_numa_geometry(numa_val)?;

    let chiplet_count = take_u16(&mut obj, "chiplet_count")?;
    let sensitive_pool_eligible = take_bool(&mut obj, "sensitive_pool_eligible")?;
    let hourly_on_demand_millicents = take_u64(&mut obj, "hourly_on_demand_millicents")?;
    let hourly_spot_millicents = take_u64(&mut obj, "hourly_spot_millicents")?;

    reject_unknown_fields(&obj, "profile")?;

    Ok(MachineCatalogEntry {
        profile: MachineProfile {
            machine_type,
            arch,
            cpu_millis,
            ram_mib,
            disk_mib,
            cpu_perf_score,
            numa_nodes,
            gpu_kind,
            gpu_count,
        },
        provider,
        cpu_class,
        cpu_caps_mask,
        numa_topology,
        chiplet_count,
        sensitive_pool_eligible,
        hourly_on_demand_millicents,
        hourly_spot_millicents,
    })
}

fn decode_numa_geometry(val: Value) -> Result<NumaGeometry, CatalogError> {
    let mut obj = expect_object(val, "numa_topology")?;
    let nodes = take_u16(&mut obj, "nodes")?;
    let cores_per_node = take_u16(&mut obj, "cores_per_node")?;
    let ram_mib_per_node = take_u64(&mut obj, "ram_mib_per_node")?;
    let chiplets_per_node = take_u16(&mut obj, "chiplets_per_node")?;
    reject_unknown_fields(&obj, "numa_topology")?;

    Ok(NumaGeometry {
        nodes,
        cores_per_node,
        ram_mib_per_node,
        chiplets_per_node,
    })
}

fn json_schema_err(detail: impl Into<String>) -> CatalogError {
    CatalogError::JsonParse {
        offset: 0,
        detail: detail.into(),
    }
}

fn expect_object(val: Value, context: &str) -> Result<Map<String, Value>, CatalogError> {
    match val {
        Value::Object(map) => Ok(map),
        _ => Err(json_schema_err(format!("{context} must be a JSON object"))),
    }
}

fn take_required(obj: &mut Map<String, Value>, field: &str) -> Result<Value, CatalogError> {
    obj.remove(field)
        .ok_or_else(|| json_schema_err(format!("missing required field '{field}'")))
}

fn reject_unknown_fields(obj: &Map<String, Value>, context: &str) -> Result<(), CatalogError> {
    if let Some(key) = obj.keys().next() {
        return Err(json_schema_err(format!(
            "unknown field '{key}' in {context}"
        )));
    }
    Ok(())
}

fn take_string(obj: &mut Map<String, Value>, field: &str) -> Result<String, CatalogError> {
    match take_required(obj, field)? {
        Value::String(s) => Ok(s),
        _ => Err(json_schema_err(format!("field '{field}' must be a string"))),
    }
}

fn take_optional_string(
    obj: &mut Map<String, Value>,
    field: &str,
) -> Result<Option<String>, CatalogError> {
    match take_required(obj, field)? {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s)),
        _ => Err(json_schema_err(format!(
            "field '{field}' must be a string or null"
        ))),
    }
}

fn take_bool(obj: &mut Map<String, Value>, field: &str) -> Result<bool, CatalogError> {
    match take_required(obj, field)? {
        Value::Bool(b) => Ok(b),
        _ => Err(json_schema_err(format!(
            "field '{field}' must be a boolean"
        ))),
    }
}

fn take_u16(obj: &mut Map<String, Value>, field: &str) -> Result<u16, CatalogError> {
    let v = take_u64(obj, field)?;
    u16::try_from(v)
        .map_err(|_| json_schema_err(format!("field '{field}' is not a valid u16: '{v}'")))
}

fn take_u32(obj: &mut Map<String, Value>, field: &str) -> Result<u32, CatalogError> {
    let v = take_u64(obj, field)?;
    u32::try_from(v)
        .map_err(|_| json_schema_err(format!("field '{field}' is not a valid u32: '{v}'")))
}

fn take_u64(obj: &mut Map<String, Value>, field: &str) -> Result<u64, CatalogError> {
    match take_required(obj, field)? {
        Value::Number(n) => n
            .as_u64()
            .ok_or_else(|| json_schema_err(format!("field '{field}' is not a valid u64: '{n}'"))),
        _ => Err(json_schema_err(format!("field '{field}' must be a number"))),
    }
}

fn take_f32(obj: &mut Map<String, Value>, field: &str) -> Result<f32, CatalogError> {
    match take_required(obj, field)? {
        Value::Number(n) => {
            let Some(v) = n.as_f64() else {
                return Err(json_schema_err(format!(
                    "field '{field}' is not a valid f32: '{n}'"
                )));
            };
            let parsed = v as f32;
            if !parsed.is_finite() {
                return Err(json_schema_err(format!(
                    "field '{field}' must be finite: '{n}'"
                )));
            }
            Ok(parsed)
        }
        _ => Err(json_schema_err(format!("field '{field}' must be a number"))),
    }
}
