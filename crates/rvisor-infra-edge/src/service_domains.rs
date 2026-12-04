#![forbid(unsafe_code)]

//! Service URL generation and single-DNS-label wildcard matching (Issue #210).
//!
//! - Every service receives a deterministic generated FQDN `<label>.<service_domain>`
//!   where `<label>` is ALWAYS a single RFC 1123 DNS label (`1..=63` ASCII bytes,
//!   `[a-z0-9-]`, starting and ending with `[a-z0-9]`). One wildcard DNS record
//!   (`*.<service_domain>`) and one wildcard TLS certificate cover every service,
//!   so creating a service writes zero DNS records.
//! - `service_domain` is always caller-configured (e.g. `svc.rvisor.local` in local
//!   stacks/tests, or a dedicated registered apps domain separate from the control-plane
//!   API in production). No production domain is hardcoded as mandatory.
//!
//! Which hostnames belong to which service, custom-domain ownership proof and tombstones are
//! not kept here: `rvisor-infra-api` owns them, and a [`crate::service_router::ServiceRouter`]
//! reads them through [`crate::proxy_tier::IngressDirectory`] (`/v1/ingress/lookup`).

use std::fmt;

use ring::digest::{SHA256, digest};

/// Maximum byte length of a single RFC 1035 / RFC 1123 DNS label.
pub const MAX_DNS_LABEL_LEN: usize = 63;

/// Maximum byte length of an ASCII DNS hostname (without trailing root dot).
pub const MAX_DNS_HOSTNAME_LEN: usize = 253;

/// Prefix length cap before appending `-{6 hex}` when truncating an over-long label.
/// `56 + 1 ('-') + 6 (hex) = 63`.
const TRUNCATED_LABEL_PREFIX_MAX: usize = 56;

/// Convenience local-development / test service domain (never mandatory in production).
pub const DEFAULT_LOCAL_SERVICE_DOMAIN: &str = "svc.rvisor.local";

/// Components identifying a service for deterministic single-label URL generation.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct ServiceUrlSpec<'a> {
    pub tenant: &'a str,
    pub env: Option<&'a str>,
    pub app: &'a str,
    pub member: &'a str,
}

impl<'a> ServiceUrlSpec<'a> {
    /// Construct a new [`ServiceUrlSpec`].
    pub const fn new(tenant: &'a str, env: Option<&'a str>, app: &'a str, member: &'a str) -> Self {
        Self {
            tenant,
            env,
            app,
            member,
        }
    }
}

/// Errors validating service URL components or DNS names.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ServiceDomainError {
    /// One of `(tenant, env, app, member)` was empty, contained control characters,
    /// or sanitized to an empty RFC 1123 label fragment.
    InvalidComponent { field: &'static str, value: String },
    /// Domain or hostname is not a valid multi-label RFC 1123 ASCII DNS name.
    InvalidDomainName(String),
    /// Generated FQDN exceeded the 253-byte DNS hostname limit.
    HostnameTooLong(String),
}

impl fmt::Display for ServiceDomainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidComponent { field, value } => {
                write!(f, "invalid service URL component `{field}`: `{value}`")
            }
            Self::InvalidDomainName(d) => write!(f, "invalid DNS domain name: `{d}`"),
            Self::HostnameTooLong(h) => write!(f, "DNS hostname exceeds 253 bytes: `{h}`"),
        }
    }
}

impl std::error::Error for ServiceDomainError {}

// ===========================================================================
// 1. RFC 1123 Validation, Single-Label Formatting & Wildcard Matching
// ===========================================================================

/// Return `true` if `label` is a valid lowercase ASCII RFC 1123 DNS label:
/// `1..=63` bytes, characters in `[a-z0-9-]`, starting and ending with `[a-z0-9]`.
pub fn is_valid_rfc1123_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_DNS_LABEL_LEN {
        return false;
    }
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Normalize and validate a multi-label ASCII RFC 1123 DNS hostname.
///
/// Strips at most one optional trailing `.` and lowercases ASCII. Rejects empty names,
/// double trailing dots, single-label names, whitespace, labels `> 63` bytes, and
/// hostnames `> 253` bytes.
pub fn normalize_dns_hostname(raw: &str) -> Result<String, ServiceDomainError> {
    if raw.is_empty() || !raw.is_ascii() {
        return Err(ServiceDomainError::InvalidDomainName(raw.to_owned()));
    }
    let without_root = raw.strip_suffix('.').unwrap_or(raw);
    if without_root.is_empty() || without_root.len() > MAX_DNS_HOSTNAME_LEN {
        return Err(ServiceDomainError::InvalidDomainName(raw.to_owned()));
    }
    let lower = without_root.to_ascii_lowercase();
    let mut label_count = 0usize;
    for label in lower.split('.') {
        if !is_valid_rfc1123_label(label) {
            return Err(ServiceDomainError::InvalidDomainName(raw.to_owned()));
        }
        label_count += 1;
    }
    if label_count < 2 {
        return Err(ServiceDomainError::InvalidDomainName(raw.to_owned()));
    }
    Ok(lower)
}

/// Validate and normalize a platform `service_domain` (e.g. `"svc.rvisor.local"`).
pub fn normalize_service_domain(service_domain: &str) -> Result<String, ServiceDomainError> {
    normalize_dns_hostname(service_domain)
}

/// Extract the hostname portion from an HTTP `Host` header or `:authority` string,
/// stripping an optional `:port` suffix.
pub fn extract_host_without_port(raw_authority: &str) -> Option<&str> {
    let trimmed = raw_authority.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('[') {
        // Bracketed IPv6 literal (`[::1]` or `[::1]:443`): not a DNS hostname.
        return None;
    }
    match trimmed.rsplit_once(':') {
        Some((host, port))
            if !host.is_empty() && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) =>
        {
            Some(host)
        }
        Some(_) => None,
        None => Some(trimmed),
    }
}

/// Sanitize a single `(tenant | env | app | member)` component into a lowercase RFC 1123
/// DNS fragment containing `[a-z0-9-]` with no leading/trailing `-` and no consecutive `--`.
fn sanitize_component(field: &'static str, raw: &str) -> Result<String, ServiceDomainError> {
    if raw.is_empty() || raw.bytes().any(|b| b.is_ascii_control()) {
        return Err(ServiceDomainError::InvalidComponent {
            field,
            value: raw.to_owned(),
        });
    }

    let mut out = String::with_capacity(raw.len());
    let mut prev_hyphen = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_hyphen = false;
        } else if !out.is_empty() && !prev_hyphen {
            out.push('-');
            prev_hyphen = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        return Err(ServiceDomainError::InvalidComponent {
            field,
            value: raw.to_owned(),
        });
    }
    Ok(out)
}

/// Format the deterministic single DNS label (`1..=63` ASCII bytes) for `spec`.
///
/// - Normalizes `(tenant, env, app, member)` into RFC 1123 lowercase fragments and joins
///   them with `--` (`tenant--app--member` when `env` is `None`, or
///   `tenant--env--app--member` when `env` is `Some(...)`).
/// - Rejects empty `tenant`, `app`, `member`, `Some("")` `env`, control characters, or
///   any component that sanitizes to empty.
/// - When the joined label exceeds 63 bytes, truncates the prefix to at most 56 bytes
///   (trimming trailing `-` so `--` never precedes the hash) and appends
///   `-{6 lowercase hex digits of SHA-256("tenant\0env\0app\0member")}`.
pub fn format_service_label(spec: &ServiceUrlSpec<'_>) -> Result<String, ServiceDomainError> {
    format_service_label_parts(spec.tenant, spec.env, spec.app, Some(spec.member))
}

/// Shared canonical single-label formatter backing both [`format_service_label`] and
/// [`crate::proxy_tier::derive_service_label`].
///
/// Formats `tenant--[env--]app[--member]` and applies the same `<= 63`-byte SHA-256
/// truncation rule (`<prefix<=56>-<6-hex>`) when the joined label exceeds 63 bytes.
pub(crate) fn format_service_label_parts(
    tenant: &str,
    env: Option<&str>,
    app: &str,
    member: Option<&str>,
) -> Result<String, ServiceDomainError> {
    let tenant = sanitize_component("tenant", tenant)?;
    let env = match env {
        Some(raw_env) => Some(sanitize_component("env", raw_env)?),
        None => None,
    };
    let app = sanitize_component("app", app)?;
    let member = match member {
        Some(raw_member) => Some(sanitize_component("member", raw_member)?),
        None => None,
    };

    let joined = match (&env, &member) {
        (Some(e), Some(m)) => format!("{tenant}--{e}--{app}--{m}"),
        (None, Some(m)) => format!("{tenant}--{app}--{m}"),
        (Some(e), None) => format!("{tenant}--{e}--{app}"),
        (None, None) => format!("{tenant}--{app}"),
    };

    if joined.len() <= MAX_DNS_LABEL_LEN {
        debug_assert!(is_valid_rfc1123_label(&joined));
        return Ok(joined);
    }

    // Canonical tuple: "tenant\0env\0app\0member" (empty env/member represents None; Some("") is rejected).
    let canonical = format!(
        "{tenant}\0{}\0{app}\0{}",
        env.as_deref().unwrap_or(""),
        member.as_deref().unwrap_or(""),
    );
    let hash = digest(&SHA256, canonical.as_bytes());
    let hash6 = hex_lower(&hash.as_ref()[..3]);

    // `joined` is pure ASCII and starts with `[a-z0-9]`, so `prefix` is guaranteed non-empty
    // and begins & ends with `[a-z0-9]`.
    let prefix = joined[..TRUNCATED_LABEL_PREFIX_MAX].trim_end_matches('-');
    let label = format!("{prefix}-{hash6}");
    debug_assert!(is_valid_rfc1123_label(&label));
    Ok(label)
}

/// Format the full generated service FQDN `<single-label>.<service_domain>`.
pub fn format_service_fqdn(
    spec: &ServiceUrlSpec<'_>,
    service_domain: &str,
) -> Result<String, ServiceDomainError> {
    let norm_domain = normalize_service_domain(service_domain)?;
    let label = format_service_label(spec)?;
    let fqdn = format!("{label}.{norm_domain}");
    if fqdn.len() > MAX_DNS_HOSTNAME_LEN {
        return Err(ServiceDomainError::HostnameTooLong(fqdn));
    }
    Ok(fqdn)
}

/// Return `true` iff `hostname` matches `*.<service_domain>` as a single valid RFC 1123
/// DNS label directly under `service_domain`.
///
/// - Case-insensitive ASCII.
/// - Strips an optional single trailing `.` on either argument.
/// - Rejects multi-label subdomains (`a.b.<service_domain>`), the bare apex
///   (`<service_domain>`), invalid labels, and invalid `service_domain` values.
pub fn matches_wildcard_service_domain(hostname: &str, service_domain: &str) -> bool {
    let Ok(norm_domain) = normalize_service_domain(service_domain) else {
        return false;
    };
    let Ok(norm_host) = normalize_dns_hostname(hostname) else {
        return false;
    };
    let Some(prefix) = norm_host
        .strip_suffix(&norm_domain)
        .and_then(|rest| rest.strip_suffix('.'))
    else {
        return false;
    };
    !prefix.contains('.') && is_valid_rfc1123_label(prefix)
}

fn hex_lower(bytes: &[u8]) -> String {
    rvisor_common::hex::encode_lower(bytes)
}

// ===========================================================================
// 2. Unit Tests
// ===========================================================================

#[cfg(test)]
#[path = "service_domains_test.rs"]
mod tests;
