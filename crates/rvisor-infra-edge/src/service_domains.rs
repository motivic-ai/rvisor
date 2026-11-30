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
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

// ===========================================================================
// 2. Unit Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_label_short_with_and_without_env() {
        let without_env = ServiceUrlSpec::new("Acme", None, "Billing_API", "Web-1");
        let label = format_service_label(&without_env).expect("format without env");
        assert_eq!(label, "acme--billing-api--web-1");
        assert!(is_valid_rfc1123_label(&label));
        assert!(label.len() <= MAX_DNS_LABEL_LEN);

        let with_env = ServiceUrlSpec::new("acme", Some("Prod-US"), "billing", "api");
        let label_env = format_service_label(&with_env).expect("format with env");
        assert_eq!(label_env, "acme--prod-us--billing--api");
        assert!(is_valid_rfc1123_label(&label_env));

        let fqdn = format_service_fqdn(&with_env, "SVC.RVISOR.LOCAL.").expect("format fqdn");
        assert_eq!(fqdn, "acme--prod-us--billing--api.svc.rvisor.local");
        assert!(matches_wildcard_service_domain(&fqdn, "svc.rvisor.local"));
    }

    #[test]
    fn generated_label_truncation_over_63_bytes_is_deterministic_and_rfc1123_valid() {
        // Exact 63-byte boundary: NOT truncated.
        // "t" (1) + "--" (2) + "a"*55 (55) + "--" (2) + "mem" (3) = 63 bytes.
        let app55 = "a".repeat(55);
        let exact63 = ServiceUrlSpec::new("t", None, &app55, "mem");
        let label63 = format_service_label(&exact63).expect("exact 63");
        assert_eq!(label63.len(), 63);
        assert_eq!(label63, format!("t--{app55}--mem"));
        assert!(is_valid_rfc1123_label(&label63));

        // 64 bytes: triggers truncation to <=56 prefix + "-<6-hex>".
        let app56 = "a".repeat(56);
        let over63 = ServiceUrlSpec::new("t", None, &app56, "mem");
        let label_trunc = format_service_label(&over63).expect("truncated 64");
        assert!(label_trunc.len() <= MAX_DNS_LABEL_LEN);
        assert!(is_valid_rfc1123_label(&label_trunc));

        // Verify exact SHA-256("tenant\0env\0app\0member") 6-hex suffix match.
        let expected_canonical = format!("t\0\0{app56}\0mem");
        let expected_hash =
            hex_lower(&digest(&SHA256, expected_canonical.as_bytes()).as_ref()[..3]);
        assert!(
            label_trunc.ends_with(&format!("-{expected_hash}")),
            "label `{label_trunc}` must end with `-{expected_hash}`"
        );
        assert!(
            !label_trunc.ends_with(&format!("--{expected_hash}")),
            "must never produce `--` immediately before hash suffix"
        );

        // Two long specs differing only after byte 56 must produce distinct labels!
        let long_a = ServiceUrlSpec::new(
            "enterprise-tenant-alpha",
            Some("production-us-east-1"),
            "distributed-inference-gateway",
            "worker-pool-a",
        );
        let long_b = ServiceUrlSpec::new(
            "enterprise-tenant-alpha",
            Some("production-us-east-1"),
            "distributed-inference-gateway",
            "worker-pool-b",
        );
        let la = format_service_label(&long_a).unwrap();
        let lb = format_service_label(&long_b).unwrap();
        assert!(la.len() <= MAX_DNS_LABEL_LEN && is_valid_rfc1123_label(&la));
        assert!(lb.len() <= MAX_DNS_LABEL_LEN && is_valid_rfc1123_label(&lb));
        assert_ne!(la, lb, "distinct tuples past byte 56 must not collide");
        assert_eq!(la, format_service_label(&long_a).unwrap(), "deterministic");

        // Boundary where byte 55..56 lands on `--` separator: trailing hyphens must be trimmed!
        // "tenant" (6) + "--" (2) + "e"*46 (46) + "--" (2) = 56 bytes ending in "--"!
        let env46 = "e".repeat(46);
        let hyphen_boundary = ServiceUrlSpec::new("tenant", Some(&env46), "myapp", "member");
        let hb_label = format_service_label(&hyphen_boundary).unwrap();
        assert!(hb_label.len() <= MAX_DNS_LABEL_LEN);
        assert!(is_valid_rfc1123_label(&hb_label));
        let hb_canonical = format!("tenant\0{env46}\0myapp\0member");
        let hb_hash = hex_lower(&digest(&SHA256, hb_canonical.as_bytes()).as_ref()[..3]);
        assert_eq!(hb_label, format!("tenant--{env46}-{hb_hash}"));
        assert!(!hb_label.contains(&format!("--{hb_hash}")));
    }

    #[test]
    fn generated_label_rejects_invalid_components() {
        let invalid_cases = [
            ServiceUrlSpec::new("", None, "app", "mem"),
            ServiceUrlSpec::new("tenant", None, "", "mem"),
            ServiceUrlSpec::new("tenant", None, "app", ""),
            ServiceUrlSpec::new("tenant", Some(""), "app", "mem"),
            ServiceUrlSpec::new("---", None, "app", "mem"),
            ServiceUrlSpec::new("tenant", Some("___"), "app", "mem"),
            ServiceUrlSpec::new("tenant", None, "!!!", "mem"),
            ServiceUrlSpec::new("tenant", None, "app", "   "),
            ServiceUrlSpec::new("bad\0nul", None, "app", "mem"),
            ServiceUrlSpec::new("tenant", Some("env\nline"), "app", "mem"),
        ];
        for spec in invalid_cases {
            assert!(
                format_service_label(&spec).is_err(),
                "expected invalid spec to fail: {spec:?}"
            );
        }

        // Leading/trailing hyphens sanitize cleanly without failing.
        let padded = ServiceUrlSpec::new("--acme--", Some("-prod-"), "_app_", ".web.");
        assert_eq!(
            format_service_label(&padded).unwrap(),
            "acme--prod--app--web"
        );
    }

    #[test]
    fn wildcard_matching_single_label_and_case_handling() {
        assert!(matches_wildcard_service_domain(
            "acme--app--web.svc.rvisor.local",
            "svc.rvisor.local"
        ));
        assert!(matches_wildcard_service_domain(
            "ACME--APP--WEB.SVC.RVISOR.LOCAL.",
            "Svc.Rvisor.Local."
        ));
        assert!(matches_wildcard_service_domain(
            &format!("{}.apps.example.org", "a".repeat(63)),
            "apps.example.org"
        ));

        // Multi-label subdomains MUST NOT match a single-label wildcard!
        assert!(!matches_wildcard_service_domain(
            "a.b.svc.rvisor.local",
            "svc.rvisor.local"
        ));
        // Bare apex, empty label, leading/trailing hyphen, >63-byte label, wrong suffix, double dot.
        assert!(!matches_wildcard_service_domain(
            "svc.rvisor.local",
            "svc.rvisor.local"
        ));
        assert!(!matches_wildcard_service_domain(
            ".svc.rvisor.local",
            "svc.rvisor.local"
        ));
        assert!(!matches_wildcard_service_domain(
            "-bad.svc.rvisor.local",
            "svc.rvisor.local"
        ));
        assert!(!matches_wildcard_service_domain(
            "bad-.svc.rvisor.local",
            "svc.rvisor.local"
        ));
        assert!(!matches_wildcard_service_domain(
            &format!("{}.svc.rvisor.local", "a".repeat(64)),
            "svc.rvisor.local"
        ));
        assert!(!matches_wildcard_service_domain(
            "foosvc.rvisor.local",
            "svc.rvisor.local"
        ));
        assert!(!matches_wildcard_service_domain(
            "foo.svc.rvisor.local..",
            "svc.rvisor.local"
        ));
        assert!(!matches_wildcard_service_domain(
            "foo.svc.rvisor.local",
            "invalid-single-label"
        ));
    }
}
