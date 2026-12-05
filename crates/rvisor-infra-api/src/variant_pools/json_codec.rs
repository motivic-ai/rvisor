use std::collections::BTreeMap;

use rvisor_protocol::ProjectId;

use crate::json::{JsonObject, JsonValue};
use crate::routes::get_non_null;

use super::model::{ServerTemplateSpec, VariantPoolSpec, VariantRuleSpec};

/// Parse an array of declarative `variant_rules` matching `rvisor-infra-edge`'s wire schema.
pub(super) fn parse_variant_rules_json(val: &JsonValue) -> Result<Vec<VariantRuleSpec>, String> {
    let items = val
        .as_array()
        .ok_or_else(|| "`variant_rules` must be a JSON array".to_owned())?;
    let mut rules = Vec::with_capacity(items.len());
    for item in items {
        let obj = item
            .as_object()
            .ok_or_else(|| "each entry in `variant_rules` must be a JSON object".to_owned())?;
        rules.push(parse_variant_rule_json(obj)?);
    }
    Ok(rules)
}

fn parse_variant_rule_json(obj: &JsonObject) -> Result<VariantRuleSpec, String> {
    let kind = get_non_null(obj, "kind")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "variant rule `kind` is required and must be a string".to_owned())?;
    match kind {
        "header_exact" => {
            let header_name = get_non_null(obj, "header_name")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "`header_exact` rule requires string `header_name`".to_owned())?
                .to_owned();
            let value = get_non_null(obj, "value")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "`header_exact` rule requires string `value`".to_owned())?
                .to_owned();
            let variant = get_non_null(obj, "variant")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "`header_exact` rule requires string `variant`".to_owned())?
                .to_owned();
            Ok(VariantRuleSpec::HeaderExact {
                header_name,
                value,
                variant,
            })
        }
        "header_dispatch" => {
            let header_name = get_non_null(obj, "header_name")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "`header_dispatch` rule requires string `header_name`".to_owned())?
                .to_owned();
            Ok(VariantRuleSpec::HeaderDispatch { header_name })
        }
        "path_prefix" => {
            let prefix = get_non_null(obj, "prefix")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "`path_prefix` rule requires string `prefix`".to_owned())?
                .to_owned();
            let strip_prefix = match get_non_null(obj, "strip_prefix") {
                None => false,
                Some(v) => v.as_bool().ok_or_else(|| {
                    "`path_prefix` rule `strip_prefix` must be a boolean".to_owned()
                })?,
            };
            let variant = get_non_null(obj, "variant")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "`path_prefix` rule requires string `variant`".to_owned())?
                .to_owned();
            Ok(VariantRuleSpec::PathPrefix {
                prefix,
                strip_prefix,
                variant,
            })
        }
        other => Err(format!(
            "unknown variant rule kind `{other}`: expected `header_exact`, `header_dispatch`, or `path_prefix`"
        )),
    }
}

/// Serialize one [`VariantRuleSpec`] into the exact JSON object parsed by
/// `rvisor-infra-edge::api_client::variants::parse_variant_rule`.
pub(super) fn variant_rule_to_json(rule: &VariantRuleSpec) -> JsonValue {
    let mut obj = JsonObject::new();
    match rule {
        VariantRuleSpec::HeaderExact {
            header_name,
            value,
            variant,
        } => {
            obj.insert("kind".into(), JsonValue::from("header_exact"));
            obj.insert("header_name".into(), JsonValue::from(header_name.as_str()));
            obj.insert("value".into(), JsonValue::from(value.as_str()));
            obj.insert("variant".into(), JsonValue::from(variant.as_str()));
        }
        VariantRuleSpec::HeaderDispatch { header_name } => {
            obj.insert("kind".into(), JsonValue::from("header_dispatch"));
            obj.insert("header_name".into(), JsonValue::from(header_name.as_str()));
        }
        VariantRuleSpec::PathPrefix {
            prefix,
            strip_prefix,
            variant,
        } => {
            obj.insert("kind".into(), JsonValue::from("path_prefix"));
            obj.insert("prefix".into(), JsonValue::from(prefix.as_str()));
            obj.insert("strip_prefix".into(), JsonValue::from(*strip_prefix));
            obj.insert("variant".into(), JsonValue::from(variant.as_str()));
        }
    }
    JsonValue::Object(obj)
}

/// Serialize a slice of [`VariantRuleSpec`] to a JSON array for `GET /internal/v1/ingress/lookup`.
pub(crate) fn variant_rules_to_json(rules: &[VariantRuleSpec]) -> JsonValue {
    JsonValue::Array(rules.iter().map(variant_rule_to_json).collect())
}

/// Parse a `ServerTemplateSpec` from a JSON request body.
pub(super) fn parse_template_json(
    obj: &JsonObject,
    tenant_id: ProjectId,
    path_name: Option<&str>,
) -> Result<ServerTemplateSpec, String> {
    let body_name = match get_non_null(obj, "name") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| "`name` must be a string".to_owned())?
                .trim()
                .to_owned(),
        ),
    };
    let name = match (path_name, body_name) {
        (Some(p), Some(b)) if p != b => {
            return Err(format!(
                "`name` in body (`{b}`) does not match URL path (`{p}`)"
            ));
        }
        (Some(p), _) => p.to_owned(),
        (None, Some(b)) => b,
        (None, None) => return Err("`name` is required and must be a string".to_owned()),
    };

    let service_id = match get_non_null(obj, "service_id") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| "`service_id` must be a string".to_owned())?
                .to_owned(),
        ),
    };
    let base_image = match get_non_null(obj, "base_image").or_else(|| get_non_null(obj, "image")) {
        None => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| "`base_image` must be a string".to_owned())?
                .to_owned(),
        ),
    };
    let base_snapshot_id = match get_non_null(obj, "base_snapshot_id") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| "`base_snapshot_id` must be a string".to_owned())?
                .to_owned(),
        ),
    };
    let init_snapshot = match get_non_null(obj, "init_snapshot") {
        None => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| "`init_snapshot` must be a boolean".to_owned())?,
    };
    let default_variant = match get_non_null(obj, "default_variant") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| "`default_variant` must be a string".to_owned())?
                .to_owned(),
        ),
    };
    let variant_rules = match get_non_null(obj, "variant_rules") {
        None => Vec::new(),
        Some(v) => parse_variant_rules_json(v)?,
    };

    Ok(ServerTemplateSpec {
        name,
        tenant_id,
        service_id,
        base_image,
        base_snapshot_id,
        init_snapshot,
        default_variant,
        variant_rules,
        created_at_unix_ms: 0,
        updated_at_unix_ms: 0,
    })
}

/// Parse a `VariantPoolSpec` from a JSON request body for
/// `PUT /v1/server-templates/<template_name>/pools/<variant>`.
pub(super) fn parse_variant_pool_json(
    obj: &JsonObject,
    tenant_id: ProjectId,
    template: &ServerTemplateSpec,
    variant: &str,
) -> Result<VariantPoolSpec, String> {
    if let Some(v) = get_non_null(obj, "variant") {
        let Some(body_variant) = v.as_str() else {
            return Err("`variant` must be a string".to_owned());
        };
        if body_variant.trim() != variant {
            return Err(format!(
                "`variant` in body (`{body_variant}`) does not match URL path (`{variant}`)"
            ));
        }
    }

    let service_id = match get_non_null(obj, "service_id") {
        Some(v) => v
            .as_str()
            .ok_or_else(|| "`service_id` must be a string".to_owned())?
            .to_owned(),
        None => format!("{}--{variant}", template.effective_service_id()),
    };
    let init_snapshot = match get_non_null(obj, "init_snapshot") {
        Some(v) => v
            .as_bool()
            .ok_or_else(|| "`init_snapshot` must be a boolean".to_owned())?,
        None => template.init_snapshot,
    };
    let init_snapshot_id = match get_non_null(obj, "init_snapshot_id") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| "`init_snapshot_id` must be a string".to_owned())?
                .to_owned(),
        ),
    };
    let mut env = BTreeMap::new();
    if let Some(v) = get_non_null(obj, "env") {
        let env_obj = v
            .as_object()
            .ok_or_else(|| "`env` must be a JSON object of string values".to_owned())?;
        for (k, val) in env_obj {
            let s = val
                .as_str()
                .ok_or_else(|| format!("`env.{k}` must be a string"))?;
            env.insert(k.clone(), s.to_owned());
        }
    }
    let gpu_kind = match get_non_null(obj, "gpu_kind") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| "`gpu_kind` must be a string".to_owned())?
                .to_owned(),
        ),
    };
    let gpu_count = match get_non_null(obj, "gpu_count") {
        None => 0,
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| "`gpu_count` must be a non-negative integer".to_owned())?;
            u16::try_from(n).map_err(|_| "`gpu_count` must fit in u16".to_owned())?
        }
    };

    Ok(VariantPoolSpec {
        variant: variant.to_owned(),
        template_name: template.name.clone(),
        tenant_id,
        service_id,
        init_snapshot,
        init_snapshot_id,
        env,
        gpu_kind,
        gpu_count,
        created_at_unix_ms: 0,
        updated_at_unix_ms: 0,
    })
}

/// Serialize one [`VariantPoolSpec`] to JSON.
pub(super) fn variant_pool_to_json(pool: &VariantPoolSpec) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("variant".into(), JsonValue::from(pool.variant.as_str()));
    obj.insert(
        "template_name".into(),
        JsonValue::from(pool.template_name.as_str()),
    );
    obj.insert("tenant_id".into(), JsonValue::from(pool.tenant_id));
    obj.insert(
        "service_id".into(),
        JsonValue::from(pool.service_id.as_str()),
    );
    obj.insert("init_snapshot".into(), JsonValue::from(pool.init_snapshot));
    if let Some(ref snap_id) = pool.init_snapshot_id {
        obj.insert("init_snapshot_id".into(), JsonValue::from(snap_id.as_str()));
    }
    let mut env_obj = JsonObject::new();
    for (k, v) in &pool.env {
        env_obj.insert(k.clone(), JsonValue::from(v.as_str()));
    }
    obj.insert("env".into(), JsonValue::Object(env_obj));
    if let Some(ref kind) = pool.gpu_kind {
        obj.insert("gpu_kind".into(), JsonValue::from(kind.as_str()));
    }
    obj.insert(
        "gpu_count".into(),
        JsonValue::from(u32::from(pool.gpu_count)),
    );
    obj.insert(
        "created_at_unix_ms".into(),
        JsonValue::from(pool.created_at_unix_ms),
    );
    obj.insert(
        "updated_at_unix_ms".into(),
        JsonValue::from(pool.updated_at_unix_ms),
    );
    JsonValue::Object(obj)
}

/// Serialize one [`ServerTemplateSpec`] and its attached variant pools to JSON.
pub(super) fn template_to_json(spec: &ServerTemplateSpec, pools: &[VariantPoolSpec]) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("name".into(), JsonValue::from(spec.name.as_str()));
    obj.insert("tenant_id".into(), JsonValue::from(spec.tenant_id));
    obj.insert(
        "service_id".into(),
        JsonValue::from(spec.effective_service_id()),
    );
    if let Some(ref img) = spec.base_image {
        obj.insert("base_image".into(), JsonValue::from(img.as_str()));
    }
    if let Some(ref snap_id) = spec.base_snapshot_id {
        obj.insert("base_snapshot_id".into(), JsonValue::from(snap_id.as_str()));
    }
    obj.insert("init_snapshot".into(), JsonValue::from(spec.init_snapshot));
    if let Some(ref def) = spec.default_variant {
        obj.insert("default_variant".into(), JsonValue::from(def.as_str()));
    }
    obj.insert(
        "variant_rules".into(),
        variant_rules_to_json(&spec.variant_rules),
    );
    obj.insert(
        "pools".into(),
        JsonValue::Array(pools.iter().map(variant_pool_to_json).collect()),
    );
    obj.insert(
        "created_at_unix_ms".into(),
        JsonValue::from(spec.created_at_unix_ms),
    );
    obj.insert(
        "updated_at_unix_ms".into(),
        JsonValue::from(spec.updated_at_unix_ms),
    );
    JsonValue::Object(obj)
}
