#![forbid(unsafe_code)]

//! Service URL generation, single-DNS-label wildcard matching, custom-domain
//! ownership verification, and anti-subdomain-takeover tombstones (Issue #210).
//!
//! Design invariants:
//! - Every service receives a deterministic generated FQDN `<label>.<service_domain>`
//!   where `<label>` is ALWAYS a single RFC 1123 DNS label (`1..=63` ASCII bytes,
//!   `[a-z0-9-]`, starting and ending with `[a-z0-9]`). One wildcard DNS record
//!   (`*.<service_domain>`) and one wildcard TLS certificate cover every service,
//!   so creating a service writes zero DNS records.
//! - `service_domain` is always caller-configured (e.g. `svc.rvisor.local` in local
//!   stacks/tests, or a dedicated registered apps domain separate from the control-plane
//!   API in production). No production domain is hardcoded as mandatory.
//! - Adding or removing custom tenant domains never disables a service's generated URL
//!   while the service exists.
//! - Custom domains are strictly fail-closed until TXT proof-of-ownership
//!   (`_rvisor-verify.<domain>` = `rvisor-site-verification=<hex>`) succeeds via
//!   constant-time verification, and bind a per-domain `cert_id`.
//! - Deleting a service marks its generated FQDN deleted (`ServiceDeleted` / 404) and
//!   transitions all of its verified custom domains into `DanglingTombstone` records
//!   that fail closed with `ServiceDeleted` (404) and require fresh proof-of-ownership
//!   before any tenant (same or different) may bind the domain again.

use std::collections::HashMap;
use std::fmt;
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use rvisor_protocol::TenantId;

/// Maximum byte length of a single RFC 1035 / RFC 1123 DNS label.
pub const MAX_DNS_LABEL_LEN: usize = 63;

/// Maximum byte length of an ASCII DNS hostname (without trailing root dot).
pub const MAX_DNS_HOSTNAME_LEN: usize = 253;

/// Prefix length cap before appending `-{6 hex}` when truncating an over-long label.
/// `56 + 1 ('-') + 6 (hex) = 63`.
const TRUNCATED_LABEL_PREFIX_MAX: usize = 56;

/// Prefix for the DNS TXT verification record name (`_rvisor-verify.<domain>`).
pub const VERIFY_TXT_RECORD_PREFIX: &str = "_rvisor-verify.";

/// Prefix for the DNS TXT verification record value (`rvisor-site-verification=<hex>`).
pub const VERIFY_TXT_VALUE_PREFIX: &str = "rvisor-site-verification=";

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

/// Errors validating service URL components or mutating [`ServiceDomainRegistry`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ServiceDomainError {
    /// One of `(tenant, env, app, member)` was empty, contained control characters,
    /// or sanitized to an empty RFC 1123 label fragment.
    InvalidComponent { field: &'static str, value: String },
    /// Service ID was empty.
    InvalidServiceId,
    /// Domain or hostname is not a valid multi-label RFC 1123 ASCII DNS name.
    InvalidDomainName(String),
    /// Generated or verification FQDN exceeded the 253-byte DNS hostname limit.
    HostnameTooLong(String),
    /// Custom domain attempted to use the reserved platform `service_domain` namespace.
    CustomDomainUsesServiceDomain(String),
    /// Service ID is already registered in the registry.
    ServiceAlreadyExists(String),
    /// Generated FQDN is already bound to another active service (or another tenant's tombstone).
    FqdnAlreadyBound(String),
    /// Target service ID does not exist.
    ServiceNotFound(String),
    /// Target service has already been deleted.
    ServiceDeleted(String),
    /// Caller's tenant ID does not match the service or pending verification owner.
    TenantMismatch,
    /// Verification challenge belongs to a different service ID.
    ServiceMismatch,
    /// Custom domain is already actively verified and bound to a service.
    DomainAlreadyBound {
        domain: String,
        owner_service_id: String,
    },
    /// No pending proof-of-ownership challenge exists for the domain.
    VerificationNotPending(String),
    /// None of the observed DNS TXT records matched the expected verification token.
    OwnershipProofMismatch(String),
    /// Custom domain is not attached to the target service.
    CustomDomainNotFound(String),
    /// Failed to obtain cryptographic randomness for a verification challenge.
    RandomnessUnavailable,
}

impl fmt::Display for ServiceDomainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidComponent { field, value } => {
                write!(f, "invalid service URL component `{field}`: `{value}`")
            }
            Self::InvalidServiceId => write!(f, "service_id must not be empty"),
            Self::InvalidDomainName(d) => write!(f, "invalid DNS domain name: `{d}`"),
            Self::HostnameTooLong(h) => write!(f, "DNS hostname exceeds 253 bytes: `{h}`"),
            Self::CustomDomainUsesServiceDomain(d) => {
                write!(
                    f,
                    "custom domain `{d}` cannot reside under platform service_domain"
                )
            }
            Self::ServiceAlreadyExists(id) => write!(f, "service `{id}` is already registered"),
            Self::FqdnAlreadyBound(fqdn) => write!(f, "generated FQDN `{fqdn}` is already bound"),
            Self::ServiceNotFound(id) => write!(f, "service `{id}` not found"),
            Self::ServiceDeleted(id) => write!(f, "service `{id}` has been deleted"),
            Self::TenantMismatch => write!(f, "tenant_id does not match service owner"),
            Self::ServiceMismatch => write!(f, "service_id does not match pending verification"),
            Self::DomainAlreadyBound {
                domain,
                owner_service_id,
            } => write!(
                f,
                "custom domain `{domain}` is already bound to service `{owner_service_id}`"
            ),
            Self::VerificationNotPending(d) => {
                write!(f, "no pending ownership verification for domain `{d}`")
            }
            Self::OwnershipProofMismatch(d) => {
                write!(f, "TXT ownership proof did not match for domain `{d}`")
            }
            Self::CustomDomainNotFound(d) => {
                write!(f, "custom domain `{d}` is not attached to this service")
            }
            Self::RandomnessUnavailable => write!(f, "cryptographic RNG unavailable"),
        }
    }
}

impl std::error::Error for ServiceDomainError {}

/// Failure reasons returned when resolving an inbound hostname for routing or TLS SNI.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ServiceDomainResolveError {
    /// Hostname is invalid, unknown, or bound to a different service.
    NotFound,
    /// Custom domain has an incomplete proof-of-ownership challenge (fail closed).
    DomainNotVerified,
    /// Service was deleted (either its generated FQDN or a tombstoned custom domain).
    /// Maps to HTTP `404 Not Found` and TLS handshake rejection.
    ServiceDeleted,
}

impl fmt::Display for ServiceDomainResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(f, "service hostname not found"),
            Self::DomainNotVerified => write!(f, "custom domain ownership not verified"),
            Self::ServiceDeleted => write!(f, "service has been deleted"),
        }
    }
}

impl std::error::Error for ServiceDomainResolveError {}

/// Proof-of-ownership DNS TXT challenge issued by
/// [`ServiceDomainRegistry::begin_custom_domain_verification`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DomainOwnershipChallenge {
    pub service_id: String,
    pub tenant_id: TenantId,
    pub domain: String,
    /// TXT record name to publish (`_rvisor-verify.<domain>`).
    pub txt_record_name: String,
    /// Exact TXT record value to publish (`rvisor-site-verification=<hex>`).
    pub txt_record_value: String,
}

/// Lifecycle state of a tenant custom domain in [`ServiceDomainRegistry`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CustomDomainState {
    /// Challenge issued; traffic MUST fail closed until TXT verification succeeds.
    PendingProof {
        service_id: String,
        tenant_id: TenantId,
        txt_record_name: String,
        expected_txt_value: String,
    },
    /// TXT ownership proved; bound to `service_id` with a per-domain `cert_id`.
    Verified {
        service_id: String,
        tenant_id: TenantId,
        cert_id: u64,
        verified_at_unix_s: u64,
    },
    /// Former owning service was deleted; domain is tombstoned against subdomain takeover.
    /// Requests fail closed with [`ServiceDomainResolveError::ServiceDeleted`] (404), and
    /// any subsequent attachment (same or different tenant) requires fresh proof-of-ownership.
    DanglingTombstone {
        former_service_id: String,
        former_tenant_id: TenantId,
        deleted_at_unix_s: u64,
    },
}

/// Service registration record maintained by [`ServiceDomainRegistry`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServiceRecord {
    pub service_id: String,
    pub tenant_id: TenantId,
    pub generated_fqdn: String,
    pub custom_domains: Vec<String>,
    pub deleted: bool,
}

/// Successful hostname resolution returned by [`ServiceDomainRegistry::resolve_hostname`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedServiceDomain {
    pub service_id: String,
    pub tenant_id: TenantId,
    pub hostname: String,
    pub is_custom_domain: bool,
    /// `None` when matched via the service's generated wildcard FQDN;
    /// `Some(cert_id)` when matched via a verified custom domain.
    pub cert_id: Option<u64>,
}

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
    let tenant = sanitize_component("tenant", spec.tenant)?;
    let env = match spec.env {
        Some(raw_env) => Some(sanitize_component("env", raw_env)?),
        None => None,
    };
    let app = sanitize_component("app", spec.app)?;
    let member = sanitize_component("member", spec.member)?;

    let joined = match &env {
        Some(e) => format!("{tenant}--{e}--{app}--{member}"),
        None => format!("{tenant}--{app}--{member}"),
    };

    if joined.len() <= MAX_DNS_LABEL_LEN {
        debug_assert!(is_valid_rfc1123_label(&joined));
        return Ok(joined);
    }

    // Canonical tuple: "tenant\0env\0app\0member" (empty env represents None; Some("") is rejected).
    let canonical = format!(
        "{tenant}\0{}\0{app}\0{member}",
        env.as_deref().unwrap_or("")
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

fn is_same_or_subdomain(candidate: &str, domain: &str) -> bool {
    candidate == domain
        || candidate
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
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

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

// ===========================================================================
// 2. Thread-Safe `ServiceDomainRegistry`
// ===========================================================================

#[derive(Debug, Default)]
struct RegistryState {
    services: HashMap<String, ServiceRecord>,
    generated_to_service: HashMap<String, String>,
    custom_domains: HashMap<String, CustomDomainState>,
    challenge_seq: u64,
}

/// Thread-safe registry mapping service generated FQDNs and custom tenant domains to
/// services, enforcing TXT proof-of-ownership, per-domain certificates, always-active
/// generated URLs, and anti-subdomain-takeover tombstones on service deletion.
pub struct ServiceDomainRegistry {
    service_domain: String,
    rng: SystemRandom,
    state: RwLock<RegistryState>,
}

impl fmt::Debug for ServiceDomainRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let st = self.state.read().unwrap();
        f.debug_struct("ServiceDomainRegistry")
            .field("service_domain", &self.service_domain)
            .field("service_count", &st.services.len())
            .field("custom_domain_count", &st.custom_domains.len())
            .finish()
    }
}

impl ServiceDomainRegistry {
    /// Create a new [`ServiceDomainRegistry`] for a validated platform `service_domain`.
    pub fn new(service_domain: &str) -> Result<Self, ServiceDomainError> {
        let norm_domain = normalize_service_domain(service_domain)?;
        Ok(Self {
            service_domain: norm_domain,
            rng: SystemRandom::new(),
            state: RwLock::new(RegistryState::default()),
        })
    }

    /// Return the normalized platform `service_domain` (e.g. `"svc.rvisor.local"`).
    pub fn service_domain(&self) -> &str {
        &self.service_domain
    }

    /// Register a service and activate its deterministic single-label generated FQDN.
    pub fn register_service(
        &self,
        service_id: impl Into<String>,
        tenant_id: TenantId,
        spec: &ServiceUrlSpec<'_>,
    ) -> Result<ServiceRecord, ServiceDomainError> {
        let service_id = service_id.into();
        if service_id.is_empty() {
            return Err(ServiceDomainError::InvalidServiceId);
        }
        let generated_fqdn = format_service_fqdn(spec, &self.service_domain)?;

        let mut st = self.state.write().unwrap();
        if st.services.contains_key(&service_id) {
            return Err(ServiceDomainError::ServiceAlreadyExists(service_id));
        }
        if let Some(existing_id) = st.generated_to_service.get(&generated_fqdn)
            && let Some(existing_svc) = st.services.get(existing_id)
            && (!existing_svc.deleted || existing_svc.tenant_id != tenant_id)
        {
            return Err(ServiceDomainError::FqdnAlreadyBound(generated_fqdn));
        }

        let record = ServiceRecord {
            service_id: service_id.clone(),
            tenant_id,
            generated_fqdn: generated_fqdn.clone(),
            custom_domains: Vec::new(),
            deleted: false,
        };
        st.generated_to_service
            .insert(generated_fqdn, service_id.clone());
        st.services.insert(service_id, record.clone());
        Ok(record)
    }

    /// Snapshot the [`ServiceRecord`] for `service_id`, if registered.
    pub fn get_service(&self, service_id: &str) -> Option<ServiceRecord> {
        self.state.read().unwrap().services.get(service_id).cloned()
    }

    /// Inspect the current [`CustomDomainState`] for `domain`, if known.
    pub fn custom_domain_state(&self, domain: &str) -> Option<CustomDomainState> {
        let norm = normalize_dns_hostname(domain).ok()?;
        self.state
            .read()
            .unwrap()
            .custom_domains
            .get(&norm)
            .cloned()
    }

    /// Begin DNS TXT proof-of-ownership verification to attach `domain` to `service_id`.
    ///
    /// - Records state [`CustomDomainState::PendingProof`] (fail-closed: `resolve_hostname`
    ///   returns `Err(DomainNotVerified)` until verification completes).
    /// - Rejects domains already actively [`CustomDomainState::Verified`] on any service
    ///   (`DomainAlreadyBound`).
    /// - Works for fresh domains as well as [`CustomDomainState::DanglingTombstone`] domains
    ///   (requiring a brand-new cryptographic TXT challenge for both different and same tenants).
    pub fn begin_custom_domain_verification(
        &self,
        service_id: &str,
        tenant_id: TenantId,
        domain: &str,
    ) -> Result<DomainOwnershipChallenge, ServiceDomainError> {
        let norm_domain = normalize_dns_hostname(domain)?;
        if is_same_or_subdomain(&norm_domain, &self.service_domain) {
            return Err(ServiceDomainError::CustomDomainUsesServiceDomain(
                norm_domain,
            ));
        }
        let txt_record_name = format!("{VERIFY_TXT_RECORD_PREFIX}{norm_domain}");
        if txt_record_name.len() > MAX_DNS_HOSTNAME_LEN {
            return Err(ServiceDomainError::HostnameTooLong(txt_record_name));
        }

        let mut st = self.state.write().unwrap();
        let Some(svc) = st.services.get(service_id) else {
            return Err(ServiceDomainError::ServiceNotFound(service_id.to_owned()));
        };
        if svc.deleted {
            return Err(ServiceDomainError::ServiceDeleted(service_id.to_owned()));
        }
        if svc.tenant_id != tenant_id {
            return Err(ServiceDomainError::TenantMismatch);
        }

        if let Some(CustomDomainState::Verified {
            service_id: owner_service_id,
            ..
        }) = st.custom_domains.get(&norm_domain)
        {
            return Err(ServiceDomainError::DomainAlreadyBound {
                domain: norm_domain,
                owner_service_id: owner_service_id.clone(),
            });
        }

        let mut entropy = [0u8; 16];
        self.rng
            .fill(&mut entropy)
            .map_err(|_| ServiceDomainError::RandomnessUnavailable)?;
        st.challenge_seq = st.challenge_seq.wrapping_add(1);
        let seq = st.challenge_seq;

        let mut seed = Vec::with_capacity(96 + service_id.len() + norm_domain.len());
        seed.extend_from_slice(b"rvisor-site-verification-v1\0");
        seed.extend_from_slice(service_id.as_bytes());
        seed.push(0);
        seed.extend_from_slice(&tenant_id.to_be_bytes());
        seed.push(0);
        seed.extend_from_slice(norm_domain.as_bytes());
        seed.push(0);
        seed.extend_from_slice(&seq.to_be_bytes());
        seed.push(0);
        seed.extend_from_slice(&entropy);

        let token_digest = digest(&SHA256, &seed);
        let txt_record_value = format!(
            "{VERIFY_TXT_VALUE_PREFIX}{}",
            hex_lower(&token_digest.as_ref()[..16])
        );

        st.custom_domains.insert(
            norm_domain.clone(),
            CustomDomainState::PendingProof {
                service_id: service_id.to_owned(),
                tenant_id,
                txt_record_name: txt_record_name.clone(),
                expected_txt_value: txt_record_value.clone(),
            },
        );

        Ok(DomainOwnershipChallenge {
            service_id: service_id.to_owned(),
            tenant_id,
            domain: norm_domain,
            txt_record_name,
            txt_record_value,
        })
    }

    /// Complete DNS TXT proof-of-ownership verification for a [`CustomDomainState::PendingProof`]
    /// domain and bind its per-domain `cert_id`.
    ///
    /// Performs constant-time comparison (`ring::constant_time::verify_slices_are_equal`)
    /// across all `observed_txt_values`.
    pub fn complete_custom_domain_verification(
        &self,
        service_id: &str,
        tenant_id: TenantId,
        domain: &str,
        observed_txt_values: &[&str],
        cert_id: u64,
    ) -> Result<(), ServiceDomainError> {
        let norm_domain = normalize_dns_hostname(domain)?;

        let mut st = self.state.write().unwrap();
        let Some(svc) = st.services.get(service_id) else {
            return Err(ServiceDomainError::ServiceNotFound(service_id.to_owned()));
        };
        if svc.deleted {
            return Err(ServiceDomainError::ServiceDeleted(service_id.to_owned()));
        }
        if svc.tenant_id != tenant_id {
            return Err(ServiceDomainError::TenantMismatch);
        }

        let expected = match st.custom_domains.get(&norm_domain) {
            Some(CustomDomainState::PendingProof {
                service_id: pending_svc,
                tenant_id: pending_tenant,
                expected_txt_value,
                ..
            }) => {
                if *pending_tenant != tenant_id {
                    return Err(ServiceDomainError::TenantMismatch);
                }
                if pending_svc != service_id {
                    return Err(ServiceDomainError::ServiceMismatch);
                }
                expected_txt_value.clone()
            }
            Some(CustomDomainState::Verified {
                service_id: owner_service_id,
                ..
            }) => {
                return Err(ServiceDomainError::DomainAlreadyBound {
                    domain: norm_domain,
                    owner_service_id: owner_service_id.clone(),
                });
            }
            Some(CustomDomainState::DanglingTombstone { .. }) | None => {
                return Err(ServiceDomainError::VerificationNotPending(norm_domain));
            }
        };

        let mut matched = false;
        for observed in observed_txt_values {
            let trimmed = observed.trim().trim_matches('"');
            #[allow(deprecated)]
            if ring::constant_time::verify_slices_are_equal(trimmed.as_bytes(), expected.as_bytes())
                .is_ok()
            {
                matched = true;
            }
        }
        if !matched {
            return Err(ServiceDomainError::OwnershipProofMismatch(norm_domain));
        }

        st.custom_domains.insert(
            norm_domain.clone(),
            CustomDomainState::Verified {
                service_id: service_id.to_owned(),
                tenant_id,
                cert_id,
                verified_at_unix_s: unix_now_secs(),
            },
        );
        if let Some(svc_mut) = st.services.get_mut(service_id)
            && !svc_mut.custom_domains.iter().any(|d| d == &norm_domain)
        {
            svc_mut.custom_domains.push(norm_domain);
        }
        Ok(())
    }

    /// Detach a custom domain (verified or pending) from an active service.
    ///
    /// Removing a custom domain NEVER disables the service's generated URL.
    pub fn remove_custom_domain(
        &self,
        service_id: &str,
        tenant_id: TenantId,
        domain: &str,
    ) -> Result<(), ServiceDomainError> {
        let norm_domain = normalize_dns_hostname(domain)?;

        let mut st = self.state.write().unwrap();
        let Some(svc) = st.services.get(service_id) else {
            return Err(ServiceDomainError::ServiceNotFound(service_id.to_owned()));
        };
        if svc.deleted {
            return Err(ServiceDomainError::ServiceDeleted(service_id.to_owned()));
        }
        if svc.tenant_id != tenant_id {
            return Err(ServiceDomainError::TenantMismatch);
        }

        let owned_by_service = match st.custom_domains.get(&norm_domain) {
            Some(
                CustomDomainState::Verified { service_id: s, .. }
                | CustomDomainState::PendingProof { service_id: s, .. },
            ) => s == service_id,
            _ => false,
        };
        if !owned_by_service {
            return Err(ServiceDomainError::CustomDomainNotFound(norm_domain));
        }

        st.custom_domains.remove(&norm_domain);
        if let Some(svc_mut) = st.services.get_mut(service_id) {
            svc_mut.custom_domains.retain(|d| d != &norm_domain);
        }
        Ok(())
    }

    /// Delete `service_id`, marking its generated FQDN deleted (`ServiceDeleted` / 404)
    /// and transitioning all of its verified custom domains into
    /// [`CustomDomainState::DanglingTombstone`] entries.
    ///
    /// Unverified [`CustomDomainState::PendingProof`] entries for `service_id` are cleaned
    /// up rather than tombstoned.
    pub fn delete_service(&self, service_id: &str) -> Result<(), ServiceDomainError> {
        let mut st = self.state.write().unwrap();
        let Some(svc) = st.services.get_mut(service_id) else {
            return Err(ServiceDomainError::ServiceNotFound(service_id.to_owned()));
        };
        if svc.deleted {
            return Ok(());
        }
        svc.deleted = true;
        svc.custom_domains.clear();

        let deleted_at_unix_s = unix_now_secs();
        let mut pending_to_remove = Vec::new();
        for (domain, state) in &mut st.custom_domains {
            match state {
                CustomDomainState::Verified {
                    service_id: owner_svc,
                    tenant_id,
                    ..
                } if owner_svc == service_id => {
                    *state = CustomDomainState::DanglingTombstone {
                        former_service_id: service_id.to_owned(),
                        former_tenant_id: *tenant_id,
                        deleted_at_unix_s,
                    };
                }
                CustomDomainState::PendingProof {
                    service_id: owner_svc,
                    ..
                } if owner_svc == service_id => {
                    pending_to_remove.push(domain.clone());
                }
                _ => {}
            }
        }
        for domain in pending_to_remove {
            st.custom_domains.remove(&domain);
        }
        Ok(())
    }

    /// Resolve an inbound hostname (generated FQDN or verified custom domain) across the
    /// registry. Strictly fails closed on unverified (`DomainNotVerified`) and deleted /
    /// tombstoned (`ServiceDeleted`) domains.
    pub fn resolve_hostname(
        &self,
        hostname: &str,
    ) -> Result<ResolvedServiceDomain, ServiceDomainResolveError> {
        let norm =
            normalize_dns_hostname(hostname).map_err(|_| ServiceDomainResolveError::NotFound)?;
        let st = self.state.read().unwrap();

        if let Some(svc_id) = st.generated_to_service.get(&norm) {
            let Some(svc) = st.services.get(svc_id) else {
                return Err(ServiceDomainResolveError::NotFound);
            };
            if svc.deleted {
                return Err(ServiceDomainResolveError::ServiceDeleted);
            }
            return Ok(ResolvedServiceDomain {
                service_id: svc.service_id.clone(),
                tenant_id: svc.tenant_id,
                hostname: norm,
                is_custom_domain: false,
                cert_id: None,
            });
        }

        if let Some(custom_state) = st.custom_domains.get(&norm) {
            return match custom_state {
                CustomDomainState::PendingProof { .. } => {
                    Err(ServiceDomainResolveError::DomainNotVerified)
                }
                CustomDomainState::DanglingTombstone { .. } => {
                    Err(ServiceDomainResolveError::ServiceDeleted)
                }
                CustomDomainState::Verified {
                    service_id,
                    tenant_id,
                    cert_id,
                    ..
                } => {
                    let Some(svc) = st.services.get(service_id) else {
                        return Err(ServiceDomainResolveError::ServiceDeleted);
                    };
                    if svc.deleted {
                        return Err(ServiceDomainResolveError::ServiceDeleted);
                    }
                    Ok(ResolvedServiceDomain {
                        service_id: service_id.clone(),
                        tenant_id: *tenant_id,
                        hostname: norm,
                        is_custom_domain: true,
                        cert_id: Some(*cert_id),
                    })
                }
            };
        }

        Err(ServiceDomainResolveError::NotFound)
    }

    /// Resolve `hostname` specifically for a single [`crate::service_router::ServiceRouter`]
    /// bound to `expected_service_id`.
    ///
    /// Preserves [`ServiceDomainResolveError::DomainNotVerified`] and
    /// [`ServiceDomainResolveError::ServiceDeleted`] fail-closed errors, and returns
    /// [`ServiceDomainResolveError::NotFound`] if the hostname belongs to a different service.
    pub fn resolve_for_service(
        &self,
        expected_service_id: &str,
        hostname: &str,
    ) -> Result<ResolvedServiceDomain, ServiceDomainResolveError> {
        let resolved = self.resolve_hostname(hostname)?;
        if resolved.service_id != expected_service_id {
            return Err(ServiceDomainResolveError::NotFound);
        }
        Ok(resolved)
    }
}

// ===========================================================================
// 3. Unit Tests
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

    #[test]
    fn registry_custom_domain_proof_generated_url_and_dangling_tombstone_lifecycle() {
        let reg = ServiceDomainRegistry::new(DEFAULT_LOCAL_SERVICE_DOMAIN).expect("registry");
        let spec1 = ServiceUrlSpec::new("acme", Some("prod"), "inference", "api");
        let rec1 = reg
            .register_service("svc-1", 101, &spec1)
            .expect("register svc-1");
        assert_eq!(
            rec1.generated_fqdn,
            "acme--prod--inference--api.svc.rvisor.local"
        );
        assert!(!rec1.deleted);

        // Generated URL is active immediately with zero custom domains.
        let gen_resolved = reg
            .resolve_hostname(&rec1.generated_fqdn)
            .expect("generated fqdn active");
        assert_eq!(gen_resolved.service_id, "svc-1");
        assert_eq!(gen_resolved.tenant_id, 101);
        assert!(!gen_resolved.is_custom_domain);
        assert_eq!(gen_resolved.cert_id, None);

        // Custom domains cannot squat under platform service_domain.
        assert!(matches!(
            reg.begin_custom_domain_verification("svc-1", 101, "evil.svc.rvisor.local"),
            Err(ServiceDomainError::CustomDomainUsesServiceDomain(_))
        ));

        // Begin verification -> PendingProof MUST fail closed.
        let ch1 = reg
            .begin_custom_domain_verification("svc-1", 101, "API.Acme.Example.")
            .expect("begin verification");
        assert_eq!(ch1.domain, "api.acme.example");
        assert_eq!(ch1.txt_record_name, "_rvisor-verify.api.acme.example");
        assert!(ch1.txt_record_value.starts_with(VERIFY_TXT_VALUE_PREFIX));
        assert!(matches!(
            reg.custom_domain_state("api.acme.example"),
            Some(CustomDomainState::PendingProof { .. })
        ));
        assert_eq!(
            reg.resolve_hostname("api.acme.example"),
            Err(ServiceDomainResolveError::DomainNotVerified)
        );
        // Generated URL remains active during pending verification.
        assert!(reg.resolve_hostname(&rec1.generated_fqdn).is_ok());

        // Wrong TXT token fails closed; wrong tenant fails closed.
        assert_eq!(
            reg.complete_custom_domain_verification(
                "svc-1",
                101,
                "api.acme.example",
                &["rvisor-site-verification=deadbeef"],
                5001,
            ),
            Err(ServiceDomainError::OwnershipProofMismatch(
                "api.acme.example".into()
            ))
        );
        assert_eq!(
            reg.complete_custom_domain_verification(
                "svc-1",
                202,
                "api.acme.example",
                &[ch1.txt_record_value.as_str()],
                5001,
            ),
            Err(ServiceDomainError::TenantMismatch)
        );

        // Correct TXT token transitions to Verified with per-domain cert_id.
        reg.complete_custom_domain_verification(
            "svc-1",
            101,
            "api.acme.example",
            &["v=spf1 -all", &format!("\"{}\"", ch1.txt_record_value)],
            5001,
        )
        .expect("complete verification");
        assert!(matches!(
            reg.custom_domain_state("api.acme.example"),
            Some(CustomDomainState::Verified { cert_id: 5001, .. })
        ));

        // BOTH custom domain and generated URL resolve actively!
        let custom_resolved = reg
            .resolve_hostname("API.ACME.EXAMPLE")
            .expect("custom domain verified");
        assert_eq!(custom_resolved.service_id, "svc-1");
        assert_eq!(custom_resolved.tenant_id, 101);
        assert!(custom_resolved.is_custom_domain);
        assert_eq!(custom_resolved.cert_id, Some(5001));
        assert!(reg.resolve_hostname(&rec1.generated_fqdn).is_ok());

        // Another service/tenant CANNOT attach an already verified domain.
        let spec2 = ServiceUrlSpec::new("other", None, "app", "web");
        let rec2 = reg
            .register_service("svc-2", 202, &spec2)
            .expect("register svc-2");
        assert_eq!(
            reg.begin_custom_domain_verification("svc-2", 202, "api.acme.example"),
            Err(ServiceDomainError::DomainAlreadyBound {
                domain: "api.acme.example".into(),
                owner_service_id: "svc-1".into(),
            })
        );

        // Removing a second custom domain never disables the generated URL.
        let ch_extra = reg
            .begin_custom_domain_verification("svc-1", 101, "extra.acme.example")
            .unwrap();
        reg.complete_custom_domain_verification(
            "svc-1",
            101,
            "extra.acme.example",
            &[ch_extra.txt_record_value.as_str()],
            5002,
        )
        .unwrap();
        reg.remove_custom_domain("svc-1", 101, "extra.acme.example")
            .unwrap();
        assert_eq!(
            reg.resolve_hostname("extra.acme.example"),
            Err(ServiceDomainResolveError::NotFound)
        );
        assert!(reg.resolve_hostname(&rec1.generated_fqdn).is_ok());
        assert!(reg.resolve_hostname("api.acme.example").is_ok());

        // Delete svc-1 -> generated FQDN returns ServiceDeleted, custom domain becomes DanglingTombstone!
        reg.delete_service("svc-1").expect("delete svc-1");
        assert!(reg.get_service("svc-1").unwrap().deleted);
        assert_eq!(
            reg.resolve_hostname(&rec1.generated_fqdn),
            Err(ServiceDomainResolveError::ServiceDeleted)
        );
        assert!(matches!(
            reg.custom_domain_state("api.acme.example"),
            Some(CustomDomainState::DanglingTombstone {
                former_tenant_id: 101,
                ..
            })
        ));
        assert_eq!(
            reg.resolve_hostname("api.acme.example"),
            Err(ServiceDomainResolveError::ServiceDeleted)
        );

        // Cross-tenant takeover attempt without fresh proof MUST fail!
        assert_eq!(
            reg.complete_custom_domain_verification(
                "svc-2",
                202,
                "api.acme.example",
                &[ch1.txt_record_value.as_str()],
                6001,
            ),
            Err(ServiceDomainError::VerificationNotPending(
                "api.acme.example".into()
            ))
        );

        // Different tenant starting verification gets a brand-new token (old token cannot work!).
        let ch2 = reg
            .begin_custom_domain_verification("svc-2", 202, "api.acme.example")
            .expect("svc-2 begin fresh verification");
        assert_ne!(ch2.txt_record_value, ch1.txt_record_value);
        assert_eq!(
            reg.resolve_hostname("api.acme.example"),
            Err(ServiceDomainResolveError::DomainNotVerified)
        );
        assert_eq!(
            reg.complete_custom_domain_verification(
                "svc-2",
                202,
                "api.acme.example",
                &[ch1.txt_record_value.as_str()],
                6001,
            ),
            Err(ServiceDomainError::OwnershipProofMismatch(
                "api.acme.example".into()
            ))
        );

        // Only after proving fresh DNS ownership can svc-2 bind api.acme.example!
        reg.complete_custom_domain_verification(
            "svc-2",
            202,
            "api.acme.example",
            &[ch2.txt_record_value.as_str()],
            6001,
        )
        .expect("svc-2 complete fresh verification");
        let rebound = reg.resolve_hostname("api.acme.example").unwrap();
        assert_eq!(rebound.service_id, "svc-2");
        assert_eq!(rebound.tenant_id, 202);
        assert_eq!(rebound.cert_id, Some(6001));
        assert!(reg.resolve_hostname(&rec2.generated_fqdn).is_ok());

        // Same tenant re-attaching after deleting svc-2 ALSO requires fresh proof-of-ownership!
        reg.delete_service("svc-2").unwrap();
        assert_eq!(
            reg.resolve_hostname("api.acme.example"),
            Err(ServiceDomainResolveError::ServiceDeleted)
        );
        let rec2b = reg
            .register_service(
                "svc-2b",
                202,
                &ServiceUrlSpec::new("other", None, "app", "web2"),
            )
            .unwrap();
        assert_eq!(
            reg.complete_custom_domain_verification(
                "svc-2b",
                202,
                "api.acme.example",
                &[ch2.txt_record_value.as_str()],
                6002,
            ),
            Err(ServiceDomainError::VerificationNotPending(
                "api.acme.example".into()
            ))
        );
        let ch2b = reg
            .begin_custom_domain_verification("svc-2b", 202, "api.acme.example")
            .unwrap();
        assert_ne!(ch2b.txt_record_value, ch2.txt_record_value);
        assert!(reg.resolve_hostname(&rec2b.generated_fqdn).is_ok());
    }
}
