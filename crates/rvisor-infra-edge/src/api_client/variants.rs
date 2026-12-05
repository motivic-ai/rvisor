use std::collections::HashSet;

use rvisor_common::json as common_json;
use rvisor_protocol::ProjectId;

use crate::service_router::VariantRule;
use crate::service_router::variant::{validate_variant_name, validate_variant_rule};

use super::codec::json;
use super::parsers::{optional_bool, optional_str, parse_replica_pool_target, required_str};
use super::types::{ApiClientError, ApiReplicaPoolTarget};

/// Wire representation of one declarative variant routing rule in `GET /v1/ingress/lookup`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ApiVariantRule {
    HeaderExact {
        header_name: String,
        value: String,
        variant: String,
    },
    HeaderDispatch {
        header_name: String,
    },
    PathPrefix {
        prefix: String,
        strip_prefix: bool,
        variant: String,
    },
}

/// Wire representation of one named variant replica pool in `GET /v1/ingress/lookup`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiVariantPoolEntry {
    pub variant: String,
    pub target: ApiReplicaPoolTarget,
}

/// Optional multi-variant pool routing payload attached to an [`ApiReplicaPoolTarget`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiVariantRouting {
    pub rules: Vec<ApiVariantRule>,
    pub default_variant: Option<String>,
    pub variants: Vec<ApiVariantPoolEntry>,
}

/// Convert a wire [`ApiVariantRule`] into a runtime [`VariantRule`].
pub fn to_service_router_rule(rule: &ApiVariantRule) -> VariantRule {
    match rule {
        ApiVariantRule::HeaderExact {
            header_name,
            value,
            variant,
        } => VariantRule::HeaderExact {
            header_name: header_name.clone(),
            value: value.clone(),
            variant: variant.clone(),
        },
        ApiVariantRule::HeaderDispatch { header_name } => VariantRule::HeaderDispatch {
            header_name: header_name.clone(),
        },
        ApiVariantRule::PathPrefix {
            prefix,
            strip_prefix,
            variant,
        } => VariantRule::PathPrefix {
            prefix: prefix.clone(),
            strip_prefix: *strip_prefix,
            variant: variant.clone(),
        },
    }
}

/// Parse optional multi-variant routing fields (`variants`, `variant_rules`, `default_variant`)
/// from a `replica_pool` target JSON object.
///
/// Returns `Ok(None)` when none of those fields are present (or all are `null`), preserving
/// 100% backward compatibility with single-pool `GET /v1/ingress/lookup` payloads.
pub(super) fn parse_optional_variant_routing(
    target_obj: &json::Map<String, json::Value>,
    parent_tenant_id: ProjectId,
    default_staleness_ms: u64,
    default_drain_timeout_ms: u64,
    data_prefix_48: [u8; 6],
) -> Result<Option<ApiVariantRouting>, ApiClientError> {
    let raw_variants = opt_array(target_obj, "variants")?;
    let raw_rules = opt_array(target_obj, "variant_rules")?;
    let default_variant = optional_str(target_obj, "default_variant")?.map(str::to_owned);

    if raw_variants.is_none() && raw_rules.is_none() && default_variant.is_none() {
        return Ok(None);
    }

    if let Some(ref def) = default_variant {
        validate_variant_name(def).map_err(ApiClientError::InvalidResponse)?;
    }

    let mut rules = Vec::new();
    if let Some(rules_arr) = raw_rules {
        rules.reserve(rules_arr.len());
        for item in rules_arr {
            let r_obj = item.as_object().ok_or_else(|| {
                ApiClientError::InvalidResponse("variant rule entry is not a JSON object".into())
            })?;
            let api_rule = parse_variant_rule(r_obj)?;
            let runtime_rule = to_service_router_rule(&api_rule);
            validate_variant_rule(&runtime_rule).map_err(ApiClientError::InvalidResponse)?;
            rules.push(api_rule);
        }
    }

    let mut variants = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();
    if let Some(variants_arr) = raw_variants {
        variants.reserve(variants_arr.len());
        for item in variants_arr {
            let v_obj = item.as_object().ok_or_else(|| {
                ApiClientError::InvalidResponse("variant pool entry is not a JSON object".into())
            })?;
            let variant_name = required_str(v_obj, "variant")?.to_owned();
            validate_variant_name(&variant_name).map_err(ApiClientError::InvalidResponse)?;
            if !seen_names.insert(variant_name.clone()) {
                return Err(ApiClientError::InvalidResponse(format!(
                    "duplicate variant name `{variant_name}` in lookup response"
                )));
            }
            let pool_obj = if v_obj.contains_key("target") {
                common_json::req_object(v_obj, "target")
                    .map_err(|e| ApiClientError::InvalidResponse(e.to_string()))?
            } else {
                v_obj
            };
            let target = parse_replica_pool_target(
                pool_obj,
                None,
                parent_tenant_id,
                default_staleness_ms,
                default_drain_timeout_ms,
                data_prefix_48,
                false,
            )?;
            if target.tenant_id != parent_tenant_id {
                return Err(ApiClientError::InvalidResponse(format!(
                    "variant `{variant_name}` tenant_id {} does not match parent tenant_id {parent_tenant_id}",
                    target.tenant_id
                )));
            }
            variants.push(ApiVariantPoolEntry {
                variant: variant_name,
                target,
            });
        }
    }

    Ok(Some(ApiVariantRouting {
        rules,
        default_variant,
        variants,
    }))
}

fn parse_variant_rule(
    obj: &json::Map<String, json::Value>,
) -> Result<ApiVariantRule, ApiClientError> {
    match required_str(obj, "kind")? {
        "header_exact" => Ok(ApiVariantRule::HeaderExact {
            header_name: required_str(obj, "header_name")?.to_owned(),
            value: required_str(obj, "value")?.to_owned(),
            variant: required_str(obj, "variant")?.to_owned(),
        }),
        "header_dispatch" => Ok(ApiVariantRule::HeaderDispatch {
            header_name: required_str(obj, "header_name")?.to_owned(),
        }),
        "path_prefix" => Ok(ApiVariantRule::PathPrefix {
            prefix: required_str(obj, "prefix")?.to_owned(),
            strip_prefix: optional_bool(obj, "strip_prefix")?.unwrap_or(false),
            variant: required_str(obj, "variant")?.to_owned(),
        }),
        other => Err(ApiClientError::InvalidResponse(format!(
            "unknown variant rule kind `{other}`"
        ))),
    }
}

fn opt_array<'a>(
    obj: &'a json::Map<String, json::Value>,
    field: &str,
) -> Result<Option<&'a Vec<json::Value>>, ApiClientError> {
    match obj.get(field) {
        None | Some(json::Value::Null) => Ok(None),
        Some(json::Value::Array(arr)) => Ok(Some(arr)),
        Some(_) => Err(ApiClientError::InvalidResponse(format!(
            "JSON field {field:?} must be an array"
        ))),
    }
}

#[cfg(test)]
#[path = "variants_test.rs"]
mod tests;
