use std::collections::BTreeMap;
use std::fmt;

use rvisor_common::id::{ID_PREFIX_SNAP, validate_opaque_id};
use rvisor_protocol::ProjectId;

/// Maximum length of a variant name (`1..=64` ASCII `[A-Za-z0-9._-]`).
pub const MAX_VARIANT_NAME_LEN: usize = 64;
/// Maximum length of an HTTP header name in a variant routing rule.
pub const MAX_HEADER_NAME_LEN: usize = 128;
/// Maximum byte length of a header value or path prefix in a variant routing rule.
pub const MAX_VARIANT_RULE_VALUE_LEN: usize = 256;
/// Maximum byte length of a `service_id` bound to a template or variant pool.
pub const MAX_VARIANT_SERVICE_ID_LEN: usize = 128;
/// Maximum byte length of a variant pool `gpu_kind` string.
pub const MAX_VARIANT_GPU_KIND_LEN: usize = 64;
/// Maximum number of declarative routing rules per server template.
pub const MAX_VARIANT_RULES_PER_TEMPLATE: usize = 64;
/// Maximum number of attached variant pools per server template.
pub const MAX_VARIANT_POOLS_PER_TEMPLATE: usize = 64;
/// Maximum number of environment variables on a variant pool override.
pub const MAX_VARIANT_ENV_ENTRIES: usize = 128;
/// Maximum combined key+value byte length across all `env` entries on one variant pool.
pub const MAX_VARIANT_ENV_TOTAL_BYTES: usize = 1024;

/// Declarative, ordered variant routing rule matching `rvisor-infra-edge`'s `ApiVariantRule`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VariantRuleSpec {
    /// Match when request header `header_name` (case-insensitive) has exact trimmed value
    /// `value` -> route to `variant`.
    HeaderExact {
        header_name: String,
        value: String,
        variant: String,
    },
    /// Read the trimmed value of request header `header_name` directly as the variant name.
    HeaderDispatch { header_name: String },
    /// Segment-boundary-aware URI path prefix match, optionally stripping the matched prefix.
    PathPrefix {
        prefix: String,
        strip_prefix: bool,
        variant: String,
    },
}

impl VariantRuleSpec {
    /// Validate and normalize this rule fail-closed against `rvisor-infra-edge` invariants.
    pub fn normalize_and_validate(&mut self) -> Result<(), VariantPoolError> {
        match self {
            Self::HeaderExact {
                header_name,
                value,
                variant,
            } => {
                *header_name = header_name.trim().to_owned();
                validate_header_name(header_name)?;
                *variant = variant.trim().to_owned();
                validate_variant_name(variant)?;
                if value.bytes().any(|b| b == b'\r' || b == b'\n') {
                    return Err(VariantPoolError::InvalidInput(
                        "variant header_exact `value` must not contain CR/LF".to_owned(),
                    ));
                }
                let trimmed_val = value.trim();
                if trimmed_val.is_empty() {
                    return Err(VariantPoolError::InvalidInput(
                        "variant header_exact `value` must not be empty".to_owned(),
                    ));
                }
                if trimmed_val.len() > MAX_VARIANT_RULE_VALUE_LEN {
                    return Err(VariantPoolError::InvalidInput(format!(
                        "variant header_exact `value` must be <= {MAX_VARIANT_RULE_VALUE_LEN} bytes"
                    )));
                }
                if trimmed_val.len() != value.len() {
                    *value = trimmed_val.to_owned();
                }
                Ok(())
            }
            Self::HeaderDispatch { header_name } => {
                *header_name = header_name.trim().to_owned();
                validate_header_name(header_name)?;
                Ok(())
            }
            Self::PathPrefix {
                prefix,
                strip_prefix: _,
                variant,
            } => {
                *prefix = normalize_and_validate_prefix(prefix)?;
                if prefix.len() > MAX_VARIANT_RULE_VALUE_LEN {
                    return Err(VariantPoolError::InvalidInput(format!(
                        "variant path_prefix `prefix` must be <= {MAX_VARIANT_RULE_VALUE_LEN} bytes"
                    )));
                }
                *variant = variant.trim().to_owned();
                validate_variant_name(variant)?;
                Ok(())
            }
        }
    }
}

/// Tenant-scoped reusable server shell blueprint (`ServerTemplate`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerTemplateSpec {
    pub name: String,
    pub tenant_id: ProjectId,
    /// Optional ingress `service_id` bound to this template (defaults to `name` when omitted).
    pub service_id: Option<String>,
    /// Optional base container/OCI image reference for the server shell.
    pub base_image: Option<String>,
    /// Optional opaque `snap-*` ID of the captured base runtime shell snapshot.
    pub base_snapshot_id: Option<String>,
    /// Default `init_snapshot` flag inherited by variant pools unless overridden.
    pub init_snapshot: bool,
    /// Optional default variant used by `rvisor-infra-edge` when no rule matches.
    pub default_variant: Option<String>,
    /// Ordered declarative routing rules evaluated by `rvisor-infra-edge`.
    pub variant_rules: Vec<VariantRuleSpec>,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
}

impl ServerTemplateSpec {
    /// Project a [`crate::FunctionPoolRecord`] into its `ServerTemplateSpec` view.
    pub fn from_record(rec: &crate::functions::FunctionPoolRecord) -> Self {
        Self {
            name: rec.name.clone(),
            tenant_id: rec.tenant_id,
            service_id: rec.service_id.clone(),
            base_image: rec.image.clone(),
            base_snapshot_id: rec.base_snapshot_id.clone(),
            init_snapshot: rec.init_snapshot,
            default_variant: rec.default_variant.clone(),
            variant_rules: rec.variant_rules.clone(),
            created_at_unix_ms: rec.created_at_unix_ms,
            updated_at_unix_ms: rec.updated_at_unix_ms,
        }
    }

    /// Effective ingress `service_id` bound to this template (`service_id` if set, else `name`).
    pub fn effective_service_id(&self) -> &str {
        self.service_id.as_deref().unwrap_or(self.name.as_str())
    }

    /// Normalize and validate all template fields fail-closed.
    pub fn normalize_and_validate(&mut self) -> Result<(), VariantPoolError> {
        self.name = self.name.trim().to_owned();
        crate::functions::validate_function_name(&self.name)
            .map_err(|err| VariantPoolError::InvalidInput(err.to_string()))?;

        if let Some(ref mut sid) = self.service_id {
            let trimmed = sid.trim().to_owned();
            validate_service_id(&trimmed, "service_id")?;
            *sid = trimmed;
        }
        if let Some(ref mut img) = self.base_image {
            let trimmed = img.trim();
            if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_control()) {
                return Err(VariantPoolError::InvalidInput(
                    "`base_image` must be a non-empty string without control characters".to_owned(),
                ));
            }
            if trimmed.len() != img.len() {
                *img = trimmed.to_owned();
            }
        }
        if let Some(ref mut snap_id) = self.base_snapshot_id {
            let trimmed = snap_id.trim();
            validate_snapshot_id(trimmed, "base_snapshot_id")?;
            if trimmed.len() != snap_id.len() {
                *snap_id = trimmed.to_owned();
            }
        }
        if let Some(ref mut def) = self.default_variant {
            let trimmed = def.trim();
            validate_variant_name(trimmed)?;
            if trimmed.len() != def.len() {
                *def = trimmed.to_owned();
            }
        }
        if self.variant_rules.len() > MAX_VARIANT_RULES_PER_TEMPLATE {
            return Err(VariantPoolError::InvalidInput(format!(
                "`variant_rules` cannot exceed {MAX_VARIANT_RULES_PER_TEMPLATE} entries"
            )));
        }
        for rule in &mut self.variant_rules {
            rule.normalize_and_validate()?;
        }
        Ok(())
    }
}

/// Named variant pool attached to a [`ServerTemplateSpec`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VariantPoolSpec {
    pub variant: String,
    pub template_name: String,
    pub tenant_id: ProjectId,
    /// Backing pool/function `service_id` whose replicas serve traffic for this variant.
    pub service_id: String,
    /// Whether replicas of this variant boot from a captured per-variant init snapshot.
    pub init_snapshot: bool,
    /// Optional opaque `snap-*` ID of the captured warm template snapshot for this variant.
    pub init_snapshot_id: Option<String>,
    /// Per-variant environment variable overrides.
    pub env: BTreeMap<String, String>,
    /// Optional GPU accelerator kind override (e.g. `"h100"`, `"a100"`).
    pub gpu_kind: Option<String>,
    /// Optional GPU count per replica (`0` = CPU-only).
    pub gpu_count: u16,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
}

impl VariantPoolSpec {
    /// Normalize and validate all variant pool fields fail-closed.
    pub fn normalize_and_validate(&mut self) -> Result<(), VariantPoolError> {
        self.variant = self.variant.trim().to_owned();
        validate_variant_name(&self.variant)?;
        self.template_name = self.template_name.trim().to_owned();
        crate::functions::validate_function_name(&self.template_name)
            .map_err(|err| VariantPoolError::InvalidInput(err.to_string()))?;
        self.service_id = self.service_id.trim().to_owned();
        validate_service_id(&self.service_id, "service_id")?;

        if let Some(ref mut snap_id) = self.init_snapshot_id {
            let trimmed = snap_id.trim();
            validate_snapshot_id(trimmed, "init_snapshot_id")?;
            if trimmed.len() != snap_id.len() {
                *snap_id = trimmed.to_owned();
            }
        }
        if self.env.len() > MAX_VARIANT_ENV_ENTRIES {
            return Err(VariantPoolError::InvalidInput(format!(
                "`env` cannot exceed {MAX_VARIANT_ENV_ENTRIES} entries"
            )));
        }
        let mut total_env_bytes: usize = 0;
        for (k, v) in &self.env {
            if k.is_empty() || k.contains('=') || k.bytes().any(|b| b.is_ascii_control() || b == 0)
            {
                return Err(VariantPoolError::InvalidInput(format!(
                    "invalid `env` key `{k}`"
                )));
            }
            if v.bytes().any(|b| b == 0) {
                return Err(VariantPoolError::InvalidInput(format!(
                    "invalid `env` value for `{k}`: must not contain NUL bytes"
                )));
            }
            total_env_bytes = total_env_bytes
                .saturating_add(k.len())
                .saturating_add(v.len());
        }
        if total_env_bytes > MAX_VARIANT_ENV_TOTAL_BYTES {
            return Err(VariantPoolError::InvalidInput(format!(
                "`env` total key+value size ({total_env_bytes} bytes) cannot exceed {MAX_VARIANT_ENV_TOTAL_BYTES} bytes"
            )));
        }
        if let Some(ref mut kind) = self.gpu_kind {
            let trimmed = kind.trim();
            if trimmed.is_empty()
                || trimmed.len() > MAX_VARIANT_GPU_KIND_LEN
                || trimmed.bytes().any(|b| b.is_ascii_control())
            {
                return Err(VariantPoolError::InvalidInput(format!(
                    "`gpu_kind` must be a non-empty string (<= {MAX_VARIANT_GPU_KIND_LEN} bytes) without control characters"
                )));
            }
            if trimmed.len() != kind.len() {
                *kind = trimmed.to_owned();
            }
        }
        if self.gpu_count > 0 && self.gpu_kind.is_none() {
            return Err(VariantPoolError::InvalidInput(
                "`gpu_kind` is required when `gpu_count` > 0".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Resolved variant routing payload returned by
/// [`crate::FunctionPoolStore::lookup_variant_routing_for_service`] for
/// `GET /internal/v1/ingress/lookup`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedVariantRouting {
    pub template_name: String,
    pub default_variant: Option<String>,
    pub variant_rules: Vec<VariantRuleSpec>,
    pub variants: Vec<VariantPoolSpec>,
}

/// Errors returned by server-template / variant-pool operations on [`crate::FunctionPoolStore`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VariantPoolError {
    InvalidInput(String),
    AlreadyExists(String),
    ServiceIdConflict {
        service_id: String,
        existing_template: String,
    },
    TemplateNotFound(String),
    VariantNotFound {
        template_name: String,
        variant: String,
    },
    LimitExceeded(String),
}

impl fmt::Display for VariantPoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => f.write_str(msg),
            Self::AlreadyExists(name) => write!(f, "server template `{name}` already exists"),
            Self::ServiceIdConflict {
                service_id,
                existing_template,
            } => write!(
                f,
                "service_id `{service_id}` is already bound to server template `{existing_template}`"
            ),
            Self::TemplateNotFound(name) => write!(f, "server template `{name}` not found"),
            Self::VariantNotFound {
                template_name,
                variant,
            } => write!(
                f,
                "variant pool `{variant}` not found on server template `{template_name}`"
            ),
            Self::LimitExceeded(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for VariantPoolError {}

/// Validate a variant or template name: `1..=64` ASCII `[A-Za-z0-9._-]`.
///
/// Strictly compatible with both `rvisor-infra-edge::service_router::variant::validate_variant_name`
/// (printable ASCII graphic characters) and `python/src/rvisor/app_cls.py` (`[A-Za-z0-9._-]{1,64}`).
pub fn validate_variant_name(name: &str) -> Result<(), VariantPoolError> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_VARIANT_NAME_LEN {
        return Err(VariantPoolError::InvalidInput(format!(
            "variant name `{name}` must be 1..={MAX_VARIANT_NAME_LEN} characters"
        )));
    }
    if !bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(VariantPoolError::InvalidInput(format!(
            "variant name `{name}` must contain only ASCII `[A-Za-z0-9._-]`"
        )));
    }
    Ok(())
}

/// Validate an HTTP header name against RFC 7230 token characters (matching `http::header::HeaderName`).
pub fn validate_header_name(raw: &str) -> Result<(), VariantPoolError> {
    if raw.is_empty() || raw.len() > MAX_HEADER_NAME_LEN {
        return Err(VariantPoolError::InvalidInput(format!(
            "variant rule `header_name` must be 1..={MAX_HEADER_NAME_LEN} bytes"
        )));
    }
    if !raw.bytes().all(is_rfc7230_tchar) {
        return Err(VariantPoolError::InvalidInput(format!(
            "invalid variant rule `header_name` `{raw}`"
        )));
    }
    Ok(())
}

const fn is_rfc7230_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// Validate and normalize a path prefix rule matching `rvisor-infra-edge`:
/// - non-empty, starts with `'/'`,
/// - no `'?'`, `'#'`, whitespace, control characters, `"//"`, or `".."` segments,
/// - trailing `'/'` stripped (except `"/"`).
pub fn normalize_and_validate_prefix(raw: &str) -> Result<String, VariantPoolError> {
    if raw.is_empty() || !raw.starts_with('/') {
        return Err(VariantPoolError::InvalidInput(format!(
            "variant path prefix `{raw}` must be non-empty and start with '/'"
        )));
    }
    if raw
        .bytes()
        .any(|b| b == b'?' || b == b'#' || b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(VariantPoolError::InvalidInput(format!(
            "variant path prefix `{raw}` must not contain '?', '#', whitespace, or control characters"
        )));
    }
    if raw.contains("//") {
        return Err(VariantPoolError::InvalidInput(format!(
            "variant path prefix `{raw}` must not contain empty '//' segments"
        )));
    }
    for segment in raw.split('/') {
        if segment == ".." {
            return Err(VariantPoolError::InvalidInput(format!(
                "variant path prefix `{raw}` must not contain '..' segments"
            )));
        }
    }
    if raw == "/" {
        return Ok("/".to_owned());
    }
    Ok(raw.trim_end_matches('/').to_owned())
}

/// Validate a single [`VariantRuleSpec`] without mutating it.
pub fn validate_variant_rule(rule: &VariantRuleSpec) -> Result<(), VariantPoolError> {
    let mut copy = rule.clone();
    copy.normalize_and_validate()
}

pub(crate) fn validate_service_id(raw: &str, field: &str) -> Result<(), VariantPoolError> {
    if raw.is_empty() || raw.len() > MAX_VARIANT_SERVICE_ID_LEN {
        return Err(VariantPoolError::InvalidInput(format!(
            "`{field}` must be 1..={MAX_VARIANT_SERVICE_ID_LEN} characters"
        )));
    }
    if !raw.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(VariantPoolError::InvalidInput(format!(
            "`{field}` must contain only printable ASCII characters without whitespace"
        )));
    }
    Ok(())
}

pub(super) fn validate_snapshot_id(raw: &str, field: &str) -> Result<(), VariantPoolError> {
    validate_opaque_id(ID_PREFIX_SNAP, raw)
        .map_err(|err| VariantPoolError::InvalidInput(format!("invalid `{field}`: {err}")))
}
