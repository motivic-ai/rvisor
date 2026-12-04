use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, RwLock};

use rvisor_protocol::TenantId;

use crate::crypto::{ct_eq, sha256};
use crate::service_domains::{
    ServiceDomainError, ServiceUrlSpec, format_service_label, format_service_label_parts,
};

use super::pool::{BalancingPolicy, ServicePool};

// ===========================================================================
// 1. Exposure Modes, Domain Isolation, Wildcard Labels, Custom Domains & ACME
// ===========================================================================

/// Maximum byte length of a single DNS label (RFC 1035 §2.3.4).
pub const MAX_DNS_LABEL_LEN: usize = 63;

/// Maximum byte length of an ASCII DNS hostname (RFC 1035).
pub const MAX_DNS_HOSTNAME_LEN: usize = 253;

/// TLS fatal alert record: `internal_error` (RFC 8446 §6.2 alert description 80 = `0x50`).
pub const TLS_ALERT_FATAL_INTERNAL_ERROR: [u8; 7] = [0x15, 0x03, 0x03, 0x00, 0x02, 0x02, 0x50];

/// TLS fatal alert record: `unrecognized_name` (RFC 8446 §6.2 alert description 112 = `0x70`).
pub const TLS_ALERT_FATAL_UNRECOGNIZED_NAME: [u8; 7] = [0x15, 0x03, 0x03, 0x00, 0x02, 0x02, 0x70];

/// How a job or replica-pool service is exposed to external clients.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ExposureMode {
    /// Default: URL through the shared-IPv4 port-443 proxy tier (`<label>.<apps-domain>`).
    SharedProxy,
    /// Direct public IPv6 address with no proxy in the path (preserves native L3 source IP).
    PublicIpv6,
    /// Tenant's own custom domain served through the shared proxy after TXT ownership proof.
    DedicatedUrl,
}

/// Platform domain separation configuration.
///
/// `apps_domain` carries tenant services under a single wildcard DNS record & certificate
/// (`*.<apps_domain>`) and MUST remain strictly separate from `api_domain` and `console_domain`
/// to prevent browser cookie/origin bleed and phishing blocklist blast radius.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DomainConfig {
    pub apps_domain: String,
    pub api_domain: String,
    pub console_domain: String,
}

/// Errors validating or mutating ingress domain records.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DomainError {
    InvalidDomainName(String),
    InvalidDnsLabel(String),
    DomainOverlapWithPlatform {
        apps_domain: String,
        reserved_domain: String,
    },
    ReservedPlatformDomain(String),
    MultiLabelNotCoveredByWildcard(String),
    WrongAppsDomain {
        hostname: String,
        expected_suffix: String,
    },
    CustomDomainCannotUsePlatformDomain(String),
    ServiceNotFound(String),
    ServiceAlreadyExists(String),
    HostnameAlreadyRegistered(String),
    AlreadyOwnedByAnotherTenant {
        hostname: String,
    },
    DomainQuarantined {
        hostname: String,
        quarantine_until_ms: u64,
    },
    OwnershipNotPending(String),
    OwnershipProofMismatch(String),
    TenantMismatch,
}

impl fmt::Display for DomainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ingress domain error: {self:?}")
    }
}

impl std::error::Error for DomainError {}

/// Normalize a DNS hostname (trim optional trailing dot, lowercase ASCII).
pub fn normalize_hostname(raw: &str) -> Result<String, DomainError> {
    let trimmed = raw.trim().trim_end_matches('.');
    if trimmed.is_empty() || trimmed.len() > MAX_DNS_HOSTNAME_LEN || !trimmed.is_ascii() {
        return Err(DomainError::InvalidDomainName(raw.to_owned()));
    }
    let lower = trimmed.to_ascii_lowercase();
    let labels: Vec<&str> = lower.split('.').collect();
    if labels.len() < 2 {
        return Err(DomainError::InvalidDomainName(raw.to_owned()));
    }
    for label in labels {
        if !is_valid_dns_label(label) {
            return Err(DomainError::InvalidDomainName(raw.to_owned()));
        }
    }
    Ok(lower)
}

/// Check whether `label` is a valid single lowercase ASCII DNS label (`1..=63` bytes,
/// `[a-z0-9-]`, no leading/trailing hyphen, no dots).
pub fn is_valid_dns_label(label: &str) -> bool {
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

/// Deterministically derive a single wildcard-safe DNS label (`<= 63` bytes) from
/// `(member, app, tenant)` using the canonical [`crate::service_domains::format_service_label`]
/// format (Issue #210):
/// - Canonical format: `<tenant>--<app>--<member>` (or `<tenant>--<app>` when `member` is `None`).
/// - If the canonical label exceeds 63 bytes, truncates the prefix to at most 56 bytes
///   (trimming trailing `-`) and appends `-<6-hex-sha256>` so the result is always `1..=63`
///   bytes, starts/ends with `[a-z0-9]`, and avoids collisions deterministically.
pub fn derive_service_label(
    member: Option<&str>,
    app: &str,
    tenant: &str,
) -> Result<String, DomainError> {
    let result = match member {
        Some(m) => {
            let spec = ServiceUrlSpec::new(tenant, None, app, m);
            format_service_label(&spec)
        }
        None => format_service_label_parts(tenant, None, app, None),
    };
    result.map_err(|err| match err {
        ServiceDomainError::InvalidComponent { value, .. } => DomainError::InvalidDnsLabel(value),
        ServiceDomainError::InvalidDomainName(d) | ServiceDomainError::HostnameTooLong(d) => {
            DomainError::InvalidDomainName(d)
        }
    })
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

fn is_same_or_subdomain(candidate: &str, domain: &str) -> bool {
    candidate == domain
        || candidate
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

impl DomainConfig {
    /// Construct a validated [`DomainConfig`] enforcing strict separation between
    /// `apps_domain` and the platform `api_domain` / `console_domain`.
    pub fn new(
        apps_domain: &str,
        api_domain: &str,
        console_domain: &str,
    ) -> Result<Self, DomainError> {
        let apps = normalize_hostname(apps_domain)?;
        let api = normalize_hostname(api_domain)?;
        let console = normalize_hostname(console_domain)?;

        for reserved in [&api, &console] {
            if is_same_or_subdomain(&apps, reserved) || is_same_or_subdomain(reserved, &apps) {
                return Err(DomainError::DomainOverlapWithPlatform {
                    apps_domain: apps,
                    reserved_domain: reserved.clone(),
                });
            }
        }
        Ok(Self {
            apps_domain: apps,
            api_domain: api,
            console_domain: console,
        })
    }

    /// Return `true` if `hostname` equals or sits beneath `api_domain` or `console_domain`.
    pub fn is_reserved_platform_hostname(&self, hostname: &str) -> bool {
        let lower = hostname.trim().trim_end_matches('.').to_ascii_lowercase();
        is_same_or_subdomain(&lower, &self.api_domain)
            || is_same_or_subdomain(&lower, &self.console_domain)
    }

    /// Validate that `hostname` is a single-label wildcard name `<label>.<apps_domain>`,
    /// strictly separated from platform API/console domains.
    pub fn validate_wildcard_hostname(&self, hostname: &str) -> Result<String, DomainError> {
        let normalized = normalize_hostname(hostname)?;
        if self.is_reserved_platform_hostname(&normalized) {
            return Err(DomainError::ReservedPlatformDomain(normalized));
        }
        let suffix = format!(".{}", self.apps_domain);
        let Some(prefix) = normalized.strip_suffix(&suffix) else {
            return Err(DomainError::WrongAppsDomain {
                hostname: normalized,
                expected_suffix: suffix,
            });
        };
        if prefix.contains('.') {
            return Err(DomainError::MultiLabelNotCoveredByWildcard(normalized));
        }
        if !is_valid_dns_label(prefix) {
            return Err(DomainError::InvalidDnsLabel(prefix.to_owned()));
        }
        Ok(normalized)
    }

    /// Build the canonical single-label wildcard hostname for `(member, app, tenant)`.
    pub fn wildcard_hostname_for(
        &self,
        member: Option<&str>,
        app: &str,
        tenant: &str,
    ) -> Result<String, DomainError> {
        let label = derive_service_label(member, app, tenant)?;
        let full = format!("{label}.{}", self.apps_domain);
        self.validate_wildcard_hostname(&full)
    }
}

/// Ownership lifecycle for a tenant-supplied custom domain (fail-closed + dangling-CNAME defense).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CustomDomainState {
    /// Ownership challenge issued; proxy MUST refuse to serve until TXT record is verified.
    PendingOwnership {
        tenant_id: TenantId,
        txt_record_name: String,
        expected_txt_value: String,
        created_at_ms: u64,
    },
    /// TXT ownership proved; proxy may serve traffic for this domain.
    Verified {
        tenant_id: TenantId,
        verified_at_ms: u64,
    },
    /// Revoked/deleted domain; quarantined against dangling-CNAME takeover by other tenants.
    Revoked {
        previous_tenant_id: TenantId,
        revoked_at_ms: u64,
        quarantine_until_ms: u64,
    },
}

/// Directory record for a tenant's custom domain.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CustomDomainRecord {
    pub hostname: String,
    pub service_id: String,
    pub state: CustomDomainState,
}

/// Failure reasons when resolving a hostname in [`IngressDirectory`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IngressResolveError {
    NotFound,
    ReservedPlatformDomain,
    CustomDomainUnverified,
    CustomDomainRevoked,
    /// No answer for now (the lookup failed or timed out, or was refused over budget); retry.
    Unavailable,
}

/// Specification used to register a service in [`InMemoryIngressDirectory`].
#[derive(Clone, Debug)]
pub struct ServiceSpec {
    pub service_id: String,
    pub tenant_id: TenantId,
    pub exposure: ExposureMode,
    /// Single-label wildcard hostname (`<label>.<apps_domain>`) for `SharedProxy`/`DedicatedUrl`,
    /// or `None` if exposed exclusively via `PublicIpv6`.
    pub wildcard_hostname: Option<String>,
    /// Dedicated public IPv6 address when `exposure == ExposureMode::PublicIpv6`.
    pub public_ipv6: Option<std::net::Ipv6Addr>,
    pub policy: BalancingPolicy,
    pub scale_from_zero: bool,
}

/// Resolved ingress routing entry returned by [`IngressDirectory::resolve_hostname`].
#[derive(Clone)]
pub struct ResolvedService {
    pub service_id: String,
    pub tenant_id: TenantId,
    pub exposure: ExposureMode,
    pub matched_hostname: String,
    pub is_custom_domain: bool,
    /// Per-domain certificate the directory binds to `matched_hostname`, when it names one.
    pub cert_id: Option<u64>,
    pub pool: Arc<ServicePool>,
}

/// Pluggable directory mapping incoming SNI/Host hostnames to replica-pool services.
pub trait IngressDirectory: Send + Sync {
    fn resolve_hostname(&self, hostname: &str) -> Result<ResolvedService, IngressResolveError>;
    fn get_service_pool(&self, service_id: &str) -> Option<Arc<ServicePool>>;

    /// Answer without blocking on I/O, or `None` when only [`Self::resolve_hostname`] can.
    /// Directories that never block keep the default.
    fn resolve_hostname_cached(
        &self,
        hostname: &str,
    ) -> Option<Result<ResolvedService, IngressResolveError>> {
        Some(self.resolve_hostname(hostname))
    }
}

struct RegisteredService {
    spec: ServiceSpec,
    pool: Arc<ServicePool>,
}

struct DirectoryState {
    services: HashMap<String, RegisteredService>,
    wildcard_to_service: HashMap<String, String>,
    custom_domains: HashMap<String, CustomDomainRecord>,
}

/// Thread-safe in-memory [`IngressDirectory`] enforcing platform domain separation,
/// single-label wildcard rules, fail-closed custom domains, and dangling-CNAME quarantine.
pub struct InMemoryIngressDirectory {
    domains: DomainConfig,
    state: RwLock<DirectoryState>,
}

impl InMemoryIngressDirectory {
    pub fn new(domains: DomainConfig) -> Self {
        Self {
            domains,
            state: RwLock::new(DirectoryState {
                services: HashMap::new(),
                wildcard_to_service: HashMap::new(),
                custom_domains: HashMap::new(),
            }),
        }
    }

    pub fn domain_config(&self) -> &DomainConfig {
        &self.domains
    }

    /// Register a service and return its live [`ServicePool`].
    pub fn register_service(&self, mut spec: ServiceSpec) -> Result<Arc<ServicePool>, DomainError> {
        let validated_wildcard = match &spec.wildcard_hostname {
            Some(h) => Some(self.domains.validate_wildcard_hostname(h)?),
            None => None,
        };
        spec.wildcard_hostname = validated_wildcard.clone();

        let mut st = self.state.write().unwrap();
        if st.services.contains_key(&spec.service_id) {
            return Err(DomainError::ServiceAlreadyExists(spec.service_id));
        }
        if let Some(ref host) = validated_wildcard
            && st.wildcard_to_service.contains_key(host)
        {
            return Err(DomainError::HostnameAlreadyRegistered(host.clone()));
        }

        let pool = Arc::new(ServicePool::new(
            spec.service_id.clone(),
            spec.tenant_id,
            spec.policy.clone(),
            spec.scale_from_zero,
        ));
        if let Some(host) = validated_wildcard {
            st.wildcard_to_service.insert(host, spec.service_id.clone());
        }
        st.services.insert(
            spec.service_id.clone(),
            RegisteredService {
                spec,
                pool: Arc::clone(&pool),
            },
        );
        Ok(pool)
    }

    /// Request binding a tenant's custom domain to `service_id`.
    ///
    /// Transitions to `PendingOwnership` with a fresh TXT challenge token.
    /// Enforces dangling-CNAME quarantine if another tenant previously revoked this name.
    pub fn request_custom_domain(
        &self,
        hostname: &str,
        service_id: &str,
        tenant_id: TenantId,
        now_ms: u64,
    ) -> Result<CustomDomainRecord, DomainError> {
        let normalized = normalize_hostname(hostname)?;
        if self.domains.is_reserved_platform_hostname(&normalized) {
            return Err(DomainError::ReservedPlatformDomain(normalized));
        }
        if is_same_or_subdomain(&normalized, &self.domains.apps_domain) {
            return Err(DomainError::CustomDomainCannotUsePlatformDomain(normalized));
        }

        let mut st = self.state.write().unwrap();
        let Some(svc) = st.services.get(service_id) else {
            return Err(DomainError::ServiceNotFound(service_id.to_owned()));
        };
        if svc.spec.tenant_id != tenant_id {
            return Err(DomainError::TenantMismatch);
        }

        if let Some(existing) = st.custom_domains.get(&normalized) {
            match &existing.state {
                CustomDomainState::Verified {
                    tenant_id: owner, ..
                } if *owner != tenant_id => {
                    return Err(DomainError::AlreadyOwnedByAnotherTenant {
                        hostname: normalized,
                    });
                }
                CustomDomainState::PendingOwnership {
                    tenant_id: owner, ..
                } if *owner != tenant_id => {
                    return Err(DomainError::AlreadyOwnedByAnotherTenant {
                        hostname: normalized,
                    });
                }
                CustomDomainState::Revoked {
                    previous_tenant_id,
                    quarantine_until_ms,
                    ..
                } if *previous_tenant_id != tenant_id && now_ms < *quarantine_until_ms => {
                    return Err(DomainError::DomainQuarantined {
                        hostname: normalized,
                        quarantine_until_ms: *quarantine_until_ms,
                    });
                }
                _ => {}
            }
        }

        let txt_record_name = format!("_rvisor-verify.{normalized}");
        let challenge_seed =
            format!("rvisor-custom-domain-v1|{normalized}|{service_id}|{tenant_id}|{now_ms}");
        let digest = sha256(challenge_seed.as_bytes());
        let expected_txt_value = format!("rvisor-verify={}", hex_lower(&digest[..16]));

        let record = CustomDomainRecord {
            hostname: normalized.clone(),
            service_id: service_id.to_owned(),
            state: CustomDomainState::PendingOwnership {
                tenant_id,
                txt_record_name,
                expected_txt_value,
                created_at_ms: now_ms,
            },
        };
        st.custom_domains.insert(normalized, record.clone());
        Ok(record)
    }

    /// Verify DNS TXT ownership proof for a `PendingOwnership` custom domain.
    pub fn verify_custom_domain_txt(
        &self,
        hostname: &str,
        tenant_id: TenantId,
        observed_txt_values: &[&str],
        now_ms: u64,
    ) -> Result<CustomDomainRecord, DomainError> {
        let normalized = normalize_hostname(hostname)?;
        let mut st = self.state.write().unwrap();
        let Some(rec) = st.custom_domains.get_mut(&normalized) else {
            return Err(DomainError::OwnershipNotPending(normalized));
        };
        let expected = match &rec.state {
            CustomDomainState::PendingOwnership {
                tenant_id: owner,
                expected_txt_value,
                ..
            } => {
                if *owner != tenant_id {
                    return Err(DomainError::TenantMismatch);
                }
                expected_txt_value.clone()
            }
            _ => return Err(DomainError::OwnershipNotPending(normalized)),
        };

        let matched = observed_txt_values
            .iter()
            .any(|v| ct_eq(v.trim().as_bytes(), expected.as_bytes()));
        if !matched {
            return Err(DomainError::OwnershipProofMismatch(normalized));
        }

        rec.state = CustomDomainState::Verified {
            tenant_id,
            verified_at_ms: now_ms,
        };
        Ok(rec.clone())
    }

    /// Revoke/delete a custom domain, immediately stopping proxy serving and placing it
    /// in quarantine for `quarantine_ms` against dangling-CNAME takeover.
    pub fn revoke_custom_domain(
        &self,
        hostname: &str,
        tenant_id: TenantId,
        now_ms: u64,
        quarantine_ms: u64,
    ) -> Result<CustomDomainRecord, DomainError> {
        let normalized = normalize_hostname(hostname)?;
        let mut st = self.state.write().unwrap();
        let Some(rec) = st.custom_domains.get_mut(&normalized) else {
            return Err(DomainError::InvalidDomainName(normalized));
        };
        let owner = match &rec.state {
            CustomDomainState::PendingOwnership { tenant_id, .. }
            | CustomDomainState::Verified { tenant_id, .. } => *tenant_id,
            CustomDomainState::Revoked {
                previous_tenant_id, ..
            } => *previous_tenant_id,
        };
        if owner != tenant_id {
            return Err(DomainError::TenantMismatch);
        }
        rec.state = CustomDomainState::Revoked {
            previous_tenant_id: tenant_id,
            revoked_at_ms: now_ms,
            quarantine_until_ms: now_ms.saturating_add(quarantine_ms),
        };
        Ok(rec.clone())
    }

    /// Inspect a custom domain's current ownership record.
    pub fn custom_domain_record(&self, hostname: &str) -> Option<CustomDomainRecord> {
        let normalized = normalize_hostname(hostname).ok()?;
        self.state
            .read()
            .unwrap()
            .custom_domains
            .get(&normalized)
            .cloned()
    }
}

impl IngressDirectory for InMemoryIngressDirectory {
    fn resolve_hostname(&self, hostname: &str) -> Result<ResolvedService, IngressResolveError> {
        let Ok(normalized) = normalize_hostname(hostname) else {
            return Err(IngressResolveError::NotFound);
        };
        if self.domains.is_reserved_platform_hostname(&normalized) {
            return Err(IngressResolveError::ReservedPlatformDomain);
        }

        let st = self.state.read().unwrap();

        // 1. Platform wildcard hostname lookup.
        if let Some(service_id) = st.wildcard_to_service.get(&normalized)
            && let Some(svc) = st.services.get(service_id)
        {
            return Ok(ResolvedService {
                service_id: svc.spec.service_id.clone(),
                tenant_id: svc.spec.tenant_id,
                exposure: svc.spec.exposure,
                matched_hostname: normalized,
                is_custom_domain: false,
                cert_id: None,
                pool: Arc::clone(&svc.pool),
            });
        }

        // 2. Custom tenant domain lookup (strictly fail-closed unless Verified!).
        if let Some(custom) = st.custom_domains.get(&normalized) {
            return match &custom.state {
                CustomDomainState::Verified { .. } => {
                    let Some(svc) = st.services.get(&custom.service_id) else {
                        return Err(IngressResolveError::NotFound);
                    };
                    Ok(ResolvedService {
                        service_id: svc.spec.service_id.clone(),
                        tenant_id: svc.spec.tenant_id,
                        exposure: ExposureMode::DedicatedUrl,
                        matched_hostname: normalized,
                        is_custom_domain: true,
                        cert_id: None,
                        pool: Arc::clone(&svc.pool),
                    })
                }
                CustomDomainState::PendingOwnership { .. } => {
                    Err(IngressResolveError::CustomDomainUnverified)
                }
                CustomDomainState::Revoked { .. } => Err(IngressResolveError::CustomDomainRevoked),
            };
        }

        Err(IngressResolveError::NotFound)
    }

    fn get_service_pool(&self, service_id: &str) -> Option<Arc<ServicePool>> {
        self.state
            .read()
            .unwrap()
            .services
            .get(service_id)
            .map(|s| Arc::clone(&s.pool))
    }
}
