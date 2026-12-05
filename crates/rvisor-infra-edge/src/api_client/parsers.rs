use std::net::SocketAddr;
use std::time::{SystemTime, UNIX_EPOCH};

use rvisor_common::json as common_json;
use rvisor_protocol::{JobId, ProjectId};

use crate::blackout::derive_sandbox_ipv6;
use crate::proxy_tier::{BalancingPolicy, ExposureMode, HashKeySource};
use crate::router::SandboxLocation;

use super::codec::json;
use super::types::{
    ApiClientError, ApiDomainKind, ApiIngressLookup, ApiIngressTarget, ApiOwnershipState,
    ApiReplicaEntry, ApiReplicaPoolTarget, ApiReplicaState, ApiSingleJobTarget, ApiTlsMode,
};
use super::variants::parse_optional_variant_routing;

// ===========================================================================
// 7. Wire JSON Parsers & Helpers
// ===========================================================================

pub(super) fn normalize_cache_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

pub(super) fn api_error(status: u16, code: String, stamp: Option<(u64, u64)>) -> ApiClientError {
    ApiClientError::ApiError {
        status,
        code,
        directory_epoch: stamp.map(|(e, _)| e),
        directory_version: stamp.map(|(_, v)| v),
    }
}

fn parse_directory_epoch(raw: &str) -> Result<u64, ApiClientError> {
    (raw.len() == 16 && raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| u64::from_str_radix(raw, 16).ok())
        .flatten()
        .ok_or_else(|| {
            ApiClientError::InvalidResponse(format!(
                "invalid `directory_epoch` `{raw}`: expected 16 lower-case hex digits"
            ))
        })
}

pub(super) fn required_directory_stamp(
    obj: &json::Map<String, json::Value>,
) -> Result<(u64, u64), ApiClientError> {
    let version = required_u64(obj, "directory_version")?;
    let epoch = parse_directory_epoch(required_str(obj, "directory_epoch")?)?;
    Ok((epoch, version))
}

pub(super) fn optional_directory_stamp(
    obj: &json::Map<String, json::Value>,
) -> Result<Option<(u64, u64)>, ApiClientError> {
    if !obj.contains_key("directory_version") {
        return Ok(None);
    }
    required_directory_stamp(obj).map(Some)
}

pub(super) fn parse_error_envelope(
    body: &[u8],
) -> Result<(String, Option<(u64, u64)>), ApiClientError> {
    if let Ok(val) = json::parse_bytes(body)
        && let Some(obj) = val.as_object()
    {
        let code = obj
            .get("error")
            .and_then(json::Value::as_str)
            .unwrap_or("unknown_error")
            .to_owned();
        let stamp = optional_directory_stamp(obj)?;
        return Ok((code, stamp));
    }
    Ok(("unknown_error".to_owned(), None))
}

pub(super) fn parse_ingress_lookup(
    body: &[u8],
    default_staleness_ms: u64,
    default_drain_timeout_ms: u64,
    data_prefix_48: [u8; 6],
) -> Result<ApiIngressLookup, ApiClientError> {
    let val = json::parse_bytes(body)?;
    let obj = val.as_object().ok_or_else(|| {
        ApiClientError::InvalidResponse("ingress lookup response is not a JSON object".into())
    })?;

    let routable = required_bool(obj, "routable")?;
    let hostname = required_str(obj, "hostname")?.to_ascii_lowercase();
    let (directory_epoch, directory_version) = required_directory_stamp(obj)?;
    let tenant_id = required_u64(obj, "tenant_id")?;

    let domain_kind = match required_str(obj, "domain_kind")? {
        "platform_wildcard" => ApiDomainKind::PlatformWildcard,
        "custom" => ApiDomainKind::Custom,
        other => {
            return Err(ApiClientError::InvalidResponse(format!(
                "unknown domain_kind `{other}`"
            )));
        }
    };

    let exposure_mode = match required_str(obj, "exposure_mode")? {
        "shared_proxy" => ExposureMode::SharedProxy,
        "public_ipv6" => ExposureMode::PublicIpv6,
        "dedicated_url" => ExposureMode::DedicatedUrl,
        other => {
            return Err(ApiClientError::InvalidResponse(format!(
                "unknown exposure_mode `{other}`"
            )));
        }
    };

    let cert_id = optional_u64(obj, "cert_id")?;
    let cert_tenant_id = optional_u64(obj, "cert_tenant_id")?;

    let ownership_state = match required_str(obj, "ownership_state")? {
        "platform_wildcard" => ApiOwnershipState::PlatformWildcard,
        "verified" => ApiOwnershipState::Verified,
        "pending_ownership" | "pending" | "unverified" => ApiOwnershipState::PendingOwnership,
        "revoked" => ApiOwnershipState::Revoked,
        other => {
            return Err(ApiClientError::InvalidResponse(format!(
                "unknown ownership_state `{other}`"
            )));
        }
    };

    let target_obj = common_json::req_object(obj, "target")
        .map_err(|e| ApiClientError::InvalidResponse(e.to_string()))?;

    let target = match required_str(target_obj, "kind")? {
        "single_job" => {
            let job_id = parse_job_id(required_str(target_obj, "job_id")?)?;
            let port_u64 = required_u64(target_obj, "port")?;
            let port = u16::try_from(port_u64).map_err(|_| {
                ApiClientError::InvalidResponse(format!("single_job port out of range: {port_u64}"))
            })?;
            let tls_mode = match required_str(target_obj, "tls_mode")? {
                "terminate" => ApiTlsMode::Terminate,
                "passthrough" => ApiTlsMode::Passthrough,
                other => {
                    return Err(ApiClientError::InvalidResponse(format!(
                        "unknown tls_mode `{other}`"
                    )));
                }
            };
            let endpoint = match optional_str(target_obj, "endpoint")? {
                Some(ep) => Some(ep.parse::<SocketAddr>().map_err(|e| {
                    ApiClientError::InvalidResponse(format!(
                        "invalid single_job endpoint `{ep}`: {e}"
                    ))
                })?),
                None => None,
            };
            ApiIngressTarget::SingleJob(ApiSingleJobTarget {
                job_id,
                port,
                tls_mode,
                endpoint,
            })
        }
        "replica_pool" => {
            let pool_target = parse_replica_pool_target(
                target_obj,
                Some(obj),
                tenant_id,
                default_staleness_ms,
                default_drain_timeout_ms,
                data_prefix_48,
                true,
            )?;
            ApiIngressTarget::ReplicaPool(pool_target)
        }
        other => {
            return Err(ApiClientError::InvalidResponse(format!(
                "unknown target kind `{other}`"
            )));
        }
    };

    Ok(ApiIngressLookup {
        routable,
        hostname,
        directory_epoch,
        directory_version,
        tenant_id,
        domain_kind,
        exposure_mode,
        cert_id,
        cert_tenant_id,
        ownership_state,
        target,
    })
}

pub(super) fn parse_replica_pool_target(
    target_obj: &json::Map<String, json::Value>,
    parent_obj: Option<&json::Map<String, json::Value>>,
    default_tenant_id: ProjectId,
    default_staleness_ms: u64,
    default_drain_timeout_ms: u64,
    data_prefix_48: [u8; 6],
    allow_variants: bool,
) -> Result<ApiReplicaPoolTarget, ApiClientError> {
    let service_id = required_str(target_obj, "service_id")?.to_owned();
    let pool_tenant_id = optional_u64(target_obj, "tenant_id")?.unwrap_or(default_tenant_id);
    let balancing_policy = parse_balancing_policy(
        target_obj.get("balancing_policy").ok_or_else(|| {
            ApiClientError::InvalidResponse("missing `balancing_policy` field".into())
        })?,
        default_staleness_ms,
    )?;
    let scale_from_zero = optional_bool(target_obj, "scale_from_zero")?.unwrap_or(false);
    let drain_timeout_ms =
        optional_u64(target_obj, "drain_timeout_ms")?.unwrap_or(default_drain_timeout_ms);
    let hold_timeout_ms = match optional_u64(target_obj, "hold_timeout_ms")? {
        Some(0) => {
            return Err(ApiClientError::InvalidResponse(
                "field `hold_timeout_ms` must be positive".into(),
            ));
        }
        other => other,
    };
    let max_held = match optional_u64(target_obj, "max_held")? {
        Some(0) => {
            return Err(ApiClientError::InvalidResponse(
                "field `max_held` must be positive".into(),
            ));
        }
        Some(v) => Some(u32::try_from(v).map_err(|_| {
            ApiClientError::InvalidResponse(format!("max_held out of u32 range: {v}"))
        })?),
        None => None,
    };
    let owner_job_id_raw = match optional_str(target_obj, "owner_job_id")? {
        Some(raw) => Some(raw),
        None => match optional_str(target_obj, "resume_job_id")? {
            Some(raw) => Some(raw),
            None => match parent_obj {
                Some(parent) => optional_str(parent, "owner_job_id")?,
                None => None,
            },
        },
    };
    let owner_job_id = match owner_job_id_raw {
        Some(raw) => Some(parse_job_id(raw)?),
        None => None,
    };
    let auto_resume = optional_bool(target_obj, "auto_resume")?.unwrap_or(false);
    if auto_resume && owner_job_id.is_none() {
        return Err(ApiClientError::InvalidResponse(
            "`auto_resume` requires `owner_job_id`".into(),
        ));
    }

    let replicas_arr = common_json::req_array(target_obj, "replicas")
        .map_err(|e| ApiClientError::InvalidResponse(e.to_string()))?;
    let mut replicas = Vec::with_capacity(replicas_arr.len());
    for item in replicas_arr {
        let r_obj = item.as_object().ok_or_else(|| {
            ApiClientError::InvalidResponse("replica entry is not a JSON object".into())
        })?;
        let job_id = parse_job_id(required_str(r_obj, "job_id")?)?;
        let endpoint = parse_replica_endpoint(r_obj, job_id, data_prefix_48)?;
        let state = match required_str(r_obj, "state")? {
            "ready" | "healthy" => ApiReplicaState::Healthy,
            "draining" => ApiReplicaState::Draining,
            "unhealthy" => ApiReplicaState::Unhealthy,
            other => {
                return Err(ApiClientError::InvalidResponse(format!(
                    "unknown replica state `{other}`"
                )));
            }
        };
        let reported_load_score = match optional_u64(r_obj, "reported_load_score")? {
            Some(v) => Some(u32::try_from(v).map_err(|_| {
                ApiClientError::InvalidResponse(format!(
                    "reported_load_score out of u32 range: {v}"
                ))
            })?),
            None => None,
        };
        replicas.push(ApiReplicaEntry {
            job_id,
            endpoint,
            state,
            reported_load_score,
        });
    }

    let variant_routing = if allow_variants {
        parse_optional_variant_routing(
            target_obj,
            pool_tenant_id,
            default_staleness_ms,
            default_drain_timeout_ms,
            data_prefix_48,
        )?
    } else {
        None
    };

    Ok(ApiReplicaPoolTarget {
        service_id,
        tenant_id: pool_tenant_id,
        balancing_policy,
        scale_from_zero,
        drain_timeout_ms,
        hold_timeout_ms,
        max_held,
        owner_job_id,
        auto_resume,
        replicas,
        variant_routing,
    })
}

pub(super) fn parse_location(
    job_id: JobId,
    body: &[u8],
) -> Result<SandboxLocation, ApiClientError> {
    let value = json::parse_bytes(body)?;
    let obj = value.as_object().ok_or_else(|| {
        ApiClientError::InvalidResponse("location response must be an object".into())
    })?;
    let worker_addr = required_str(obj, "tunnel_addr")?
        .parse::<SocketAddr>()
        .ok()
        .filter(|addr| !addr.ip().is_unspecified() && addr.port() != 0)
        .ok_or_else(|| ApiClientError::InvalidResponse("invalid tunnel_addr".into()))?;
    Ok(SandboxLocation {
        job_id,
        worker_addr,
        worker_id: required_u64(obj, "worker_id")?,
        region_id: u16::try_from(required_u64(obj, "region_id")?)
            .map_err(|_| ApiClientError::InvalidResponse("region_id exceeds u16".into()))?,
        epoch: rvisor_protocol::PlacementEpoch(required_u64(obj, "epoch")?),
        network_id: required_u64(obj, "network_id")?,
    })
}

fn parse_replica_endpoint(
    r_obj: &json::Map<String, json::Value>,
    job_id: JobId,
    data_prefix_48: [u8; 6],
) -> Result<SocketAddr, ApiClientError> {
    let endpoint_opt = optional_str(r_obj, "endpoint")?;
    let port_opt = optional_u64(r_obj, "port")?;
    match (endpoint_opt, port_opt) {
        (Some(endpoint_str), None) => endpoint_str.parse::<SocketAddr>().map_err(|e| {
            ApiClientError::InvalidResponse(format!(
                "invalid replica endpoint `{endpoint_str}`: {e}"
            ))
        }),
        (None, Some(port_u64)) => {
            let port = u16::try_from(port_u64)
                .ok()
                .filter(|&p| p != 0)
                .ok_or_else(|| {
                    ApiClientError::InvalidResponse(format!(
                        "replica port out of range (expected 1..=65535): {port_u64}"
                    ))
                })?;
            Ok(SocketAddr::from((
                derive_sandbox_ipv6(data_prefix_48, job_id),
                port,
            )))
        }
        (Some(_), Some(_)) => Err(ApiClientError::InvalidResponse(
            "replica entry must specify only one of `endpoint` or `port`, not both".into(),
        )),
        (None, None) => Err(ApiClientError::InvalidResponse(
            "replica entry must specify exactly one of `endpoint` or `port`".into(),
        )),
    }
}

fn parse_balancing_policy(
    val: &json::Value,
    default_staleness_ms: u64,
) -> Result<BalancingPolicy, ApiClientError> {
    if let Some(shorthand) = val.as_str() {
        return match shorthand {
            "round_robin" => Ok(BalancingPolicy::RoundRobin),
            "least_in_flight" => Ok(BalancingPolicy::LeastInFlight),
            "bounded_consistent_hash" => Ok(BalancingPolicy::BoundedConsistentHash {
                key_source: HashKeySource::ClientAddr,
                load_bound_pct: 125,
            }),
            "least_loaded_reported" => Ok(BalancingPolicy::LeastLoadedReported {
                max_staleness_ms: default_staleness_ms,
            }),
            other => Err(ApiClientError::InvalidResponse(format!(
                "unknown balancing_policy `{other}`"
            ))),
        };
    }

    let obj = val.as_object().ok_or_else(|| {
        ApiClientError::InvalidResponse("`balancing_policy` must be an object or string".into())
    })?;
    match required_str(obj, "kind")? {
        "round_robin" => Ok(BalancingPolicy::RoundRobin),
        "least_in_flight" => Ok(BalancingPolicy::LeastInFlight),
        "bounded_consistent_hash" => {
            let key_source = match optional_str(obj, "key")? {
                None | Some("default") | Some("client_addr") | Some("client_ip") => {
                    HashKeySource::ClientAddr
                }
                Some("header") => {
                    let name = optional_str(obj, "header_name")?
                        .or(optional_str(obj, "key_name")?)
                        .or(optional_str(obj, "name")?)
                        .unwrap_or("x-routing-key");
                    HashKeySource::Header(name.to_owned())
                }
                Some("cookie") => {
                    let name = optional_str(obj, "cookie_name")?
                        .or(optional_str(obj, "key_name")?)
                        .or(optional_str(obj, "name")?)
                        .unwrap_or("rvisor_affinity");
                    HashKeySource::Cookie(name.to_owned())
                }
                Some(raw) if raw.starts_with("header:") => {
                    HashKeySource::Header(raw["header:".len()..].to_owned())
                }
                Some(raw) if raw.starts_with("cookie:") => {
                    HashKeySource::Cookie(raw["cookie:".len()..].to_owned())
                }
                Some(other) => {
                    return Err(ApiClientError::InvalidResponse(format!(
                        "unknown bounded_consistent_hash key `{other}`"
                    )));
                }
            };
            let load_bound_raw = optional_u64(obj, "load_bound")?
                .or(optional_u64(obj, "load_bound_pct")?)
                .unwrap_or(125);
            let load_bound_pct = u32::try_from(load_bound_raw)
                .map_err(|_| {
                    ApiClientError::InvalidResponse(format!(
                        "load_bound out of u32 range: {load_bound_raw}"
                    ))
                })?
                .max(100);
            Ok(BalancingPolicy::BoundedConsistentHash {
                key_source,
                load_bound_pct,
            })
        }
        "least_loaded_reported" => {
            let max_staleness_ms =
                optional_u64(obj, "max_staleness_ms")?.unwrap_or(default_staleness_ms);
            Ok(BalancingPolicy::LeastLoadedReported { max_staleness_ms })
        }
        other => Err(ApiClientError::InvalidResponse(format!(
            "unknown balancing_policy.kind `{other}`"
        ))),
    }
}

/// Parse a job id from an API response, with the codec's refusal as
/// [`ApiClientError::InvalidResponse`].
pub fn parse_job_id(raw: &str) -> Result<JobId, ApiClientError> {
    raw.parse::<JobId>()
        .map_err(|err| ApiClientError::InvalidResponse(format!("invalid job_id: {err}")))
}

pub(super) fn required_str<'a>(
    obj: &'a json::Map<String, json::Value>,
    key: &str,
) -> Result<&'a str, ApiClientError> {
    common_json::req_str(obj, key).map_err(|e| ApiClientError::InvalidResponse(e.to_string()))
}

pub(super) fn optional_str<'a>(
    obj: &'a json::Map<String, json::Value>,
    key: &str,
) -> Result<Option<&'a str>, ApiClientError> {
    common_json::opt_str(obj, key).map_err(|e| ApiClientError::InvalidResponse(e.to_string()))
}

pub(super) fn required_bool(
    obj: &json::Map<String, json::Value>,
    key: &str,
) -> Result<bool, ApiClientError> {
    common_json::req_bool(obj, key).map_err(|e| ApiClientError::InvalidResponse(e.to_string()))
}

pub(super) fn optional_bool(
    obj: &json::Map<String, json::Value>,
    key: &str,
) -> Result<Option<bool>, ApiClientError> {
    common_json::opt_bool(obj, key).map_err(|e| ApiClientError::InvalidResponse(e.to_string()))
}

pub(super) fn required_u64(
    obj: &json::Map<String, json::Value>,
    key: &str,
) -> Result<u64, ApiClientError> {
    common_json::req_u64(obj, key).map_err(|e| ApiClientError::InvalidResponse(e.to_string()))
}

pub(super) fn optional_u64(
    obj: &json::Map<String, json::Value>,
    key: &str,
) -> Result<Option<u64>, ApiClientError> {
    common_json::opt_u64(obj, key).map_err(|e| ApiClientError::InvalidResponse(e.to_string()))
}

pub(super) fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
