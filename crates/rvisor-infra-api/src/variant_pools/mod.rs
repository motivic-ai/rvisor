//! `ServerTemplate` and multi-variant pool routing types and `/v1/server-templates` HTTP API.
//!
//! Binds a tenant-scoped `ServerTemplate` (base shell image/snapshot, default variant, and ordered
//! declarative `variant_rules`) and named `VariantPoolSpec` entries directly onto
//! [`crate::FunctionPoolRecord`] in [`crate::FunctionPoolStore`] (single source of truth).
//! Emits the exact multi-variant JSON schema consumed by `rvisor-infra-edge`'s
//! `GET /internal/v1/ingress/lookup` parser.

mod handlers;
mod json_codec;
mod model;

#[cfg(test)]
mod tests;

pub(crate) use handlers::dispatch_server_templates;
pub(crate) use json_codec::variant_rules_to_json;
pub(crate) use model::validate_service_id;
pub use model::{
    MAX_HEADER_NAME_LEN, MAX_VARIANT_ENV_ENTRIES, MAX_VARIANT_ENV_TOTAL_BYTES,
    MAX_VARIANT_GPU_KIND_LEN, MAX_VARIANT_NAME_LEN, MAX_VARIANT_POOLS_PER_TEMPLATE,
    MAX_VARIANT_RULE_VALUE_LEN, MAX_VARIANT_RULES_PER_TEMPLATE, MAX_VARIANT_SERVICE_ID_LEN,
    ResolvedVariantRouting, ServerTemplateSpec, VariantPoolError, VariantPoolSpec, VariantRuleSpec,
    normalize_and_validate_prefix, validate_header_name, validate_variant_name,
    validate_variant_rule,
};
