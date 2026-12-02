//! Shared-Address Port-443 Proxy Tier & Replica-Pool Ingress (Issue #101).
//!
//! Pure-Rust, `#![forbid(unsafe_code)]`, zero extra workspace dependencies.
//!
//! Covers all six Issue #101 production building blocks:
//! 1. **Exposure & Domain Directory** (`ExposureMode`, `DomainConfig`, `IngressDirectory`,
//!    `InMemoryIngressDirectory`): strict API/console vs platform apps domain separation,
//!    single-label wildcard DNS/cert validation with deterministic `> 63`-byte SHA-256
//!    truncation, fail-closed custom domain TXT ownership verification, dangling-CNAME
//!    quarantine/anti-takeover, and port-80 ACME HTTP-01 challenge responder.
//! 2. **Named Balancing Policies** (`BalancingPolicy`, `ServicePool`, `InFlightLease`):
//!    `RoundRobin`, `LeastInFlight`, Mirrokni/Google `BoundedConsistentHash` over
//!    `ClientAddr | Header | Cookie`, and `LeastLoadedReported` over guest-published scores.
//!    Zero tenant code runs in the proxy.
//! 3. **Scale-From-Zero First-Bytes Hold** (`ScaleFromZeroCoordinator`, `ReplicaWakeup`):
//!    bounded connection & byte buffers, coalesced wakeup, seamless ClientHello / request
//!    replay once a replica attaches, and explicit client-visible errors on timeout.
//! 4. **Graceful Draining (Hazard B:F4.1)**: departing replica drain (existing long-lived
//!    WebSocket/SSE/gRPC streams finish cleanly while new traffic avoids the draining replica)
//!    and departing proxy node drain (`StickyFrontBalancer` + `StickyTcpFrontBalancer`).
//! 5. **Client Address Preservation on Every Path**: PROXY v2 + authority TLV on pass-through,
//!    chained PROXY v2 through `PerServiceTenantRouter`, RFC 7239 `Forwarded` + anti-spoofing
//!    `X-Forwarded-For` on L7 HTTP legs, and native L3 source IP on `PublicIpv6`.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{JobId, TenantId};

use crate::crypto::{ct_eq, sha256};
use crate::service_domains::{
    ServiceDomainError, ServiceUrlSpec, format_service_label, format_service_label_parts,
};
use crate::sni_proxy::{
    DEFAULT_HELLO_READ_TIMEOUT, DEFAULT_MAX_CLIENT_HELLO_BYTES, DrainReport, ProxyV2Header,
    read_client_hello_sni,
};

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
    pub network_id: u64,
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
    pub network_id: u64,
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
            spec.network_id,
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
                network_id: svc.spec.network_id,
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
                        network_id: svc.spec.network_id,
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

/// Pluggable lookup for ACME HTTP-01 challenge tokens (`/.well-known/acme-challenge/<token>`).
pub trait AcmeChallengeLookup: Send + Sync {
    /// Resolve `key_authorization` for an incoming ACME HTTP-01 request carrying optional
    /// normalized HTTP `Host` header (port stripped) and challenge `token`.
    fn lookup_challenge(&self, host: Option<&str>, token: &str) -> Option<String>;
}

/// Thread-safe registry for active ACME HTTP-01 challenge tokens (`/.well-known/acme-challenge/<token>`).
#[derive(Default)]
pub struct AcmeHttp01Registry {
    tokens: RwLock<HashMap<String, String>>,
}

impl AcmeHttp01Registry {
    pub fn insert_challenge(
        &self,
        token: &str,
        key_authorization: &str,
    ) -> Result<(), DomainError> {
        if !is_valid_acme_token(token) {
            return Err(DomainError::InvalidDnsLabel(token.to_owned()));
        }
        self.tokens
            .write()
            .unwrap()
            .insert(token.to_owned(), key_authorization.to_owned());
        Ok(())
    }

    pub fn remove_challenge(&self, token: &str) {
        self.tokens.write().unwrap().remove(token);
    }

    pub fn lookup(&self, token: &str) -> Option<String> {
        if !is_valid_acme_token(token) {
            return None;
        }
        self.tokens.read().unwrap().get(token).cloned()
    }
}

impl AcmeChallengeLookup for AcmeHttp01Registry {
    fn lookup_challenge(&self, _host: Option<&str>, token: &str) -> Option<String> {
        self.lookup(token)
    }
}

/// Validate that `token` is a safe ACME HTTP-01 token (`1..=128` ASCII `[A-Za-z0-9-_]`).
pub fn is_valid_acme_token(token: &str) -> bool {
    let bytes = token.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Minimal, `#![forbid(unsafe_code)]` HTTP/1.1 responder serving ACME HTTP-01
/// `GET /.well-known/acme-challenge/<token>` requests (port 80 in production; `127.0.0.1:0` in tests).
pub struct AcmeHttp01Server {
    listen_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl AcmeHttp01Server {
    pub fn start(listen_addr: SocketAddr, registry: Arc<AcmeHttp01Registry>) -> io::Result<Self> {
        let lookup: Arc<dyn AcmeChallengeLookup> = registry;
        Self::start_with_lookup(listen_addr, lookup)
    }

    /// Start an ACME HTTP-01 responder backed by any pluggable [`AcmeChallengeLookup`]
    /// (such as [`crate::api_client::ApiIngressDirectory`] or [`AcmeHttp01Registry`]).
    pub fn start_with_lookup(
        listen_addr: SocketAddr,
        lookup: Arc<dyn AcmeChallengeLookup>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(listen_addr)?;
        let actual_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let accept_thread = thread::Builder::new()
            .name("rvisor-acme-http01".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let lkp = Arc::clone(&lookup);
                            let _ = thread::Builder::new()
                                .name("rvisor-acme-conn".into())
                                .spawn(move || handle_acme_http01_conn(stream, lkp.as_ref()));
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            })?;

        Ok(Self {
            listen_addr: actual_addr,
            stop,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for AcmeHttp01Server {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn strip_host_header_port(raw_host: &str) -> &str {
    let trimmed = raw_host.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((ip, _)) = rest.split_once(']') {
            return ip;
        }
        return trimmed;
    }
    let host_only = match trimmed.split_once(':') {
        Some((h, _port)) => h,
        None => trimmed,
    };
    host_only.trim_end_matches('.')
}

fn handle_acme_http01_conn(mut stream: TcpStream, lookup: &dyn AcmeChallengeLookup) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut buf = [0u8; 4096];
    let mut filled = 0usize;
    while filled < buf.len() {
        match stream.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => {
                filled += n;
                if buf[..filled].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let req_text = String::from_utf8_lossy(&buf[..filled]);
    let mut lines = req_text.lines();
    let Some(first_line) = lines.next() else {
        return;
    };
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("");
    let path = raw_target.split('?').next().unwrap_or(raw_target);

    let mut host_header: Option<String> = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("host")
        {
            let host = strip_host_header_port(v);
            if !host.is_empty() {
                host_header = Some(host.to_ascii_lowercase());
            }
            break;
        }
    }

    let response = if method != "GET" {
        "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            .to_owned()
    } else if let Some(token) = path.strip_prefix("/.well-known/acme-challenge/") {
        if is_valid_acme_token(token)
            && let Some(key_auth) = lookup.lookup_challenge(host_header.as_deref(), token)
        {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                key_auth.len(),
                key_auth
            )
        } else {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
        }
    } else {
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
    };

    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
}

// ===========================================================================
// 2. Named Balancing Policies & Replica Pool (Zero Tenant Code in Proxy!)
// ===========================================================================

/// Source of the hash key for [`BalancingPolicy::BoundedConsistentHash`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HashKeySource {
    /// Hash the external client IP address.
    ClientAddr,
    /// Hash the value of an HTTP request header (case-insensitive name).
    Header(String),
    /// Hash the value of a named cookie inside the HTTP `Cookie` header.
    Cookie(String),
}

/// Named set of first-party balancing policies. Zero tenant code runs in the proxy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BalancingPolicy {
    /// Strict round robin across eligible healthy active replicas.
    RoundRobin,
    /// Select the eligible replica with the fewest active in-flight connections/requests.
    LeastInFlight,
    /// Mirrokni/Google Bounded-Load Consistent Hashing: pins keys to their hash-ring primary
    /// until that replica reaches `ceil(load_bound_pct/100 * average_load)`, then spills
    /// clockwise to the next healthy replica with headroom.
    BoundedConsistentHash {
        key_source: HashKeySource,
        /// Percentage of mean load allowed per replica (clamped `>= 100`, e.g., `125` = `1.25x`).
        load_bound_pct: u32,
    },
    /// Select the eligible replica reporting the lowest guest-published load score
    /// (written by the workload via `/run/rvisor`), breaking ties by least in-flight and
    /// falling back cleanly to `LeastInFlight` if scores are stale or absent.
    LeastLoadedReported { max_staleness_ms: u64 },
}

/// Per-connection or per-request context supplied to [`ServicePool::acquire_replica`].
#[derive(Clone, Debug)]
pub struct RequestContext {
    pub client_addr: SocketAddr,
    pub headers: Vec<(String, String)>,
    pub now_ms: u64,
}

impl RequestContext {
    pub fn from_client_addr(client_addr: SocketAddr) -> Self {
        Self {
            client_addr,
            headers: Vec::new(),
            now_ms: current_unix_ms(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn with_now_ms(mut self, now_ms: u64) -> Self {
        self.now_ms = now_ms;
        self
    }

    /// Extract the hash key bytes for `source`, falling back deterministically to client IP.
    pub fn extract_hash_key(&self, source: &HashKeySource) -> Vec<u8> {
        match source {
            HashKeySource::ClientAddr => ip_key_bytes(self.client_addr.ip()),
            HashKeySource::Header(target_name) => {
                for (k, v) in &self.headers {
                    if k.eq_ignore_ascii_case(target_name) && !v.trim().is_empty() {
                        return v.trim().as_bytes().to_vec();
                    }
                }
                ip_key_bytes(self.client_addr.ip())
            }
            HashKeySource::Cookie(cookie_name) => {
                for (k, v) in &self.headers {
                    if k.eq_ignore_ascii_case("cookie") {
                        for pair in v.split(';') {
                            if let Some((ck, cv)) = pair.split_once('=')
                                && ck.trim() == cookie_name
                                && !cv.trim().is_empty()
                            {
                                return cv.trim().as_bytes().to_vec();
                            }
                        }
                    }
                }
                ip_key_bytes(self.client_addr.ip())
            }
        }
    }
}

fn ip_key_bytes(ip: IpAddr) -> Vec<u8> {
    match ip {
        IpAddr::V4(v4) => v4.octets().to_vec(),
        IpAddr::V6(v6) => v6.octets().to_vec(),
    }
}

/// Lifecycle state of a replica inside a [`ServicePool`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ReplicaState {
    Active,
    Draining { deadline: Instant },
    Removed,
}

/// Health status of a replica.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ReplicaHealth {
    Healthy,
    Unhealthy,
}

const STATE_ACTIVE: u8 = 0;
const STATE_DRAINING: u8 = 1;
const STATE_REMOVED: u8 = 2;

/// Runtime descriptor for one replica inside a [`ServicePool`].
pub struct ReplicaRuntime {
    pub replica_id: JobId,
    pub addr: SocketAddr,
    state: Mutex<ReplicaState>,
    state_tag: AtomicU8,
    healthy: AtomicBool,
    in_flight: AtomicU64,
    reported_load_score: AtomicU64,
    reported_load_updated_ms: AtomicU64,
    reported_load_mono_ns: AtomicU64,
    has_reported_load: AtomicBool,
    has_mono_load: AtomicBool,
}

impl ReplicaRuntime {
    fn new(replica_id: JobId, addr: SocketAddr) -> Self {
        Self {
            replica_id,
            addr,
            state: Mutex::new(ReplicaState::Active),
            state_tag: AtomicU8::new(STATE_ACTIVE),
            healthy: AtomicBool::new(true),
            in_flight: AtomicU64::new(0),
            reported_load_score: AtomicU64::new(0),
            reported_load_updated_ms: AtomicU64::new(0),
            reported_load_mono_ns: AtomicU64::new(0),
            has_reported_load: AtomicBool::new(false),
            has_mono_load: AtomicBool::new(false),
        }
    }

    fn set_state_locked(st: &mut ReplicaState, tag: &AtomicU8, next: ReplicaState) {
        *st = next;
        let encoded = match next {
            ReplicaState::Active => STATE_ACTIVE,
            ReplicaState::Draining { .. } => STATE_DRAINING,
            ReplicaState::Removed => STATE_REMOVED,
        };
        tag.store(encoded, Ordering::Release);
    }

    pub fn state(&self) -> ReplicaState {
        *self.state.lock().unwrap()
    }

    pub fn is_eligible(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
            && self.state_tag.load(Ordering::Acquire) == STATE_ACTIVE
    }

    pub fn is_draining(&self) -> bool {
        self.state_tag.load(Ordering::Acquire) == STATE_DRAINING
    }

    pub fn in_flight(&self) -> u64 {
        self.in_flight.load(Ordering::Acquire)
    }

    pub fn reported_load(&self) -> Option<(u32, u64)> {
        if self.has_reported_load.load(Ordering::Acquire) {
            let raw = self.reported_load_score.load(Ordering::Acquire);
            Some((
                raw.min(u64::from(u32::MAX)) as u32,
                self.reported_load_updated_ms.load(Ordering::Acquire),
            ))
        } else {
            None
        }
    }

    pub fn reported_load_u64(&self) -> Option<(u64, u64)> {
        if self.has_reported_load.load(Ordering::Acquire) {
            Some((
                self.reported_load_score.load(Ordering::Acquire),
                self.reported_load_updated_ms.load(Ordering::Acquire),
            ))
        } else {
            None
        }
    }
}

/// RAII lease representing one active connection/request assigned to a replica.
/// Automatically decrements the replica's atomic `in_flight` counter on Drop.
pub struct InFlightLease {
    replica: Arc<ReplicaRuntime>,
}

impl InFlightLease {
    pub fn replica_id(&self) -> JobId {
        self.replica.replica_id
    }

    pub fn addr(&self) -> SocketAddr {
        self.replica.addr
    }

    pub fn current_in_flight(&self) -> u64 {
        self.replica.in_flight()
    }
}

impl Drop for InFlightLease {
    fn drop(&mut self) {
        self.replica.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

struct CachedHashRing {
    generation: u64,
    eligible: Vec<Arc<ReplicaRuntime>>,
    ring: Vec<(u64, usize)>,
}

/// Thread-safe replica pool for one service implementing all four named balancing policies
/// and atomic draining/health filtering.
pub struct ServicePool {
    service_id: String,
    tenant_id: TenantId,
    network_id: u64,
    created_at: Instant,
    policy: RwLock<BalancingPolicy>,
    scale_from_zero: AtomicBool,
    hold_timeout_ms: AtomicU64,
    max_held: AtomicUsize,
    replicas: RwLock<Vec<Arc<ReplicaRuntime>>>,
    topology_gen: AtomicU64,
    hash_ring: RwLock<CachedHashRing>,
    rr_cursor: AtomicUsize,
}

impl ServicePool {
    pub fn new(
        service_id: String,
        tenant_id: TenantId,
        network_id: u64,
        policy: BalancingPolicy,
        scale_from_zero: bool,
    ) -> Self {
        Self {
            service_id,
            tenant_id,
            network_id,
            created_at: Instant::now(),
            policy: RwLock::new(policy),
            scale_from_zero: AtomicBool::new(scale_from_zero),
            hold_timeout_ms: AtomicU64::new(0),
            max_held: AtomicUsize::new(0),
            replicas: RwLock::new(Vec::new()),
            topology_gen: AtomicU64::new(1),
            hash_ring: RwLock::new(CachedHashRing {
                generation: 0,
                eligible: Vec::new(),
                ring: Vec::new(),
            }),
            rr_cursor: AtomicUsize::new(0),
        }
    }

    pub fn service_id(&self) -> &str {
        &self.service_id
    }

    pub const fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }

    pub const fn network_id(&self) -> u64 {
        self.network_id
    }

    pub fn policy(&self) -> BalancingPolicy {
        self.policy.read().unwrap().clone()
    }

    pub fn set_policy(&self, policy: BalancingPolicy) {
        *self.policy.write().unwrap() = policy;
    }

    pub fn scale_from_zero(&self) -> bool {
        self.scale_from_zero.load(Ordering::Acquire)
    }

    pub fn set_scale_from_zero(&self, enabled: bool) {
        self.scale_from_zero.store(enabled, Ordering::Release);
    }

    pub fn hold_timeout(&self) -> Option<Duration> {
        match self.hold_timeout_ms.load(Ordering::Acquire) {
            0 => None,
            ms => Some(Duration::from_millis(ms)),
        }
    }

    pub fn max_held(&self) -> Option<usize> {
        match self.max_held.load(Ordering::Acquire) {
            0 => None,
            n => Some(n),
        }
    }

    /// Set or clear per-service scale-from-zero hold overrides (`hold_timeout` and `max_held`).
    ///
    /// `None` clears the corresponding override back to the edge-wide default. Because `0` is the
    /// internal sentinel for unset, passing `Some(Duration::ZERO)` or `Some(0)` also clears the
    /// override (and triggers a `debug_assert!` in debug builds).
    pub fn set_hold_settings(&self, hold_timeout: Option<Duration>, max_held: Option<usize>) {
        debug_assert!(
            hold_timeout.is_none_or(|d| !d.is_zero()),
            "hold_timeout must be non-zero; pass None to clear"
        );
        debug_assert!(
            max_held.is_none_or(|n| n > 0),
            "max_held must be non-zero; pass None to clear"
        );
        // 0 encodes unset; non-zero sub-millisecond durations clamp to 1 ms.
        let timeout_ms = match hold_timeout {
            Some(d) if !d.is_zero() => u64::try_from(d.as_millis()).unwrap_or(u64::MAX).max(1),
            _ => 0,
        };
        let max_held = max_held.unwrap_or(0);
        // Called per request by the router: leave the cache line clean when nothing changed.
        if self.hold_timeout_ms.load(Ordering::Relaxed) != timeout_ms {
            self.hold_timeout_ms.store(timeout_ms, Ordering::Release);
        }
        if self.max_held.load(Ordering::Relaxed) != max_held {
            self.max_held.store(max_held, Ordering::Release);
        }
    }

    /// Add or update an active healthy replica in the pool.
    /// Preserves the existing [`ReplicaRuntime`] (and its atomic `in_flight` counter)
    /// when `replica_id` already exists at the same `addr`.
    pub fn add_replica(&self, replica_id: JobId, addr: SocketAddr) {
        self.upsert_replica_state(replica_id, addr, true, None);
    }

    /// Atomically add or reconcile a replica with explicit health and optional draining state.
    ///
    /// Preserves the existing `Arc<ReplicaRuntime>` (including any active [`InFlightLease`]
    /// counters) when `replica_id` already exists at `addr`, and avoids any transient
    /// `Active`/`Healthy` window when inserting a replica that starts out draining or unhealthy.
    pub fn upsert_replica_state(
        &self,
        replica_id: JobId,
        addr: SocketAddr,
        healthy: bool,
        draining_timeout: Option<Duration>,
    ) {
        let mut list = self.replicas.write().unwrap();
        if let Some(pos) = list.iter().position(|r| r.replica_id == replica_id) {
            if list[pos].addr == addr {
                let existing = &list[pos];
                existing.healthy.store(healthy, Ordering::Release);
                let mut st = existing.state.lock().unwrap();
                match draining_timeout {
                    Some(timeout) => {
                        if !matches!(*st, ReplicaState::Draining { .. }) {
                            ReplicaRuntime::set_state_locked(
                                &mut st,
                                &existing.state_tag,
                                ReplicaState::Draining {
                                    deadline: Instant::now() + timeout,
                                },
                            );
                        }
                    }
                    None => {
                        ReplicaRuntime::set_state_locked(
                            &mut st,
                            &existing.state_tag,
                            ReplicaState::Active,
                        );
                    }
                }
                self.topology_gen.fetch_add(1, Ordering::Release);
                return;
            }
            {
                let mut st = list[pos].state.lock().unwrap();
                ReplicaRuntime::set_state_locked(
                    &mut st,
                    &list[pos].state_tag,
                    ReplicaState::Removed,
                );
            }
            list.remove(pos);
        }

        let runtime = ReplicaRuntime::new(replica_id, addr);
        runtime.healthy.store(healthy, Ordering::Release);
        if let Some(timeout) = draining_timeout {
            let mut st = runtime.state.lock().unwrap();
            ReplicaRuntime::set_state_locked(
                &mut st,
                &runtime.state_tag,
                ReplicaState::Draining {
                    deadline: Instant::now() + timeout,
                },
            );
        }
        list.push(Arc::new(runtime));
        list.sort_by_key(|r| (r.replica_id.shard, r.replica_id.sequence));
        self.topology_gen.fetch_add(1, Ordering::Release);
    }

    /// Mark a replica healthy or unhealthy.
    pub fn set_replica_health(&self, replica_id: JobId, health: ReplicaHealth) -> bool {
        let list = self.replicas.read().unwrap();
        if let Some(r) = list.iter().find(|r| r.replica_id == replica_id) {
            r.healthy
                .store(health == ReplicaHealth::Healthy, Ordering::Release);
            self.topology_gen.fetch_add(1, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// Publish a replica's self-reported load score (written by the guest via `/run/rvisor`)
    /// with an explicit wall-clock timestamp `now_ms`.
    pub fn update_reported_load(&self, replica_id: JobId, score: u32, now_ms: u64) -> bool {
        let list = self.replicas.read().unwrap();
        if let Some(r) = list.iter().find(|r| r.replica_id == replica_id) {
            r.reported_load_score
                .store(u64::from(score), Ordering::Release);
            r.reported_load_updated_ms.store(now_ms, Ordering::Release);
            r.has_mono_load.store(false, Ordering::Release);
            r.has_reported_load.store(true, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// Publish a replica's self-reported `u64` load score (modeling `/run/rvisor/load` ingestion),
    /// timestamped monotonically via `Instant::now()` for TTL expiration checks.
    pub fn update_replica_load(&self, replica_id: JobId, score: u64) -> bool {
        let now_ms = current_unix_ms();
        let mono_ns = Instant::now()
            .saturating_duration_since(self.created_at)
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64;
        let list = self.replicas.read().unwrap();
        if let Some(r) = list.iter().find(|r| r.replica_id == replica_id) {
            r.reported_load_score.store(score, Ordering::Release);
            r.reported_load_updated_ms.store(now_ms, Ordering::Release);
            r.reported_load_mono_ns.store(mono_ns, Ordering::Release);
            r.has_mono_load.store(true, Ordering::Release);
            r.has_reported_load.store(true, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// Inspect a replica's last reported `(score, updated_ms)`, if any.
    pub fn replica_reported_load(&self, replica_id: JobId) -> Option<(u32, u64)> {
        let list = self.replicas.read().unwrap();
        list.iter()
            .find(|r| r.replica_id == replica_id)
            .and_then(|r| r.reported_load())
    }

    /// Inspect a replica's last monotonically timestamped `(score, Instant)`, if reported via
    /// [`Self::update_replica_load`].
    pub fn replica_reported_load_instant(&self, replica_id: JobId) -> Option<(u64, Instant)> {
        let list = self.replicas.read().unwrap();
        list.iter()
            .find(|r| r.replica_id == replica_id)
            .and_then(|r| {
                if r.has_mono_load.load(Ordering::Acquire) {
                    let score = r.reported_load_score.load(Ordering::Acquire);
                    let ns = r.reported_load_mono_ns.load(Ordering::Acquire);
                    Some((score, self.created_at + Duration::from_nanos(ns)))
                } else {
                    None
                }
            })
    }

    /// Mark a replica `Draining { deadline }`: immediately excluded from new balancing choices.
    pub fn mark_replica_draining(&self, replica_id: JobId, deadline: Instant) -> bool {
        let list = self.replicas.read().unwrap();
        if let Some(r) = list.iter().find(|r| r.replica_id == replica_id) {
            let mut st = r.state.lock().unwrap();
            ReplicaRuntime::set_state_locked(
                &mut st,
                &r.state_tag,
                ReplicaState::Draining { deadline },
            );
            self.topology_gen.fetch_add(1, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// Begin draining a replica for `drain_timeout` without resetting an already-active drain
    /// deadline or disturbing existing [`InFlightLease`] counters.
    pub fn begin_replica_drain(&self, replica_id: JobId, drain_timeout: Duration) -> bool {
        let list = self.replicas.read().unwrap();
        if let Some(r) = list.iter().find(|r| r.replica_id == replica_id) {
            let mut st = r.state.lock().unwrap();
            if !matches!(*st, ReplicaState::Draining { .. }) {
                ReplicaRuntime::set_state_locked(
                    &mut st,
                    &r.state_tag,
                    ReplicaState::Draining {
                        deadline: Instant::now() + drain_timeout,
                    },
                );
                self.topology_gen.fetch_add(1, Ordering::Release);
            }
            true
        } else {
            false
        }
    }

    /// Mark a replica `Removed` and remove it from the pool table.
    pub fn remove_replica(&self, replica_id: JobId) -> bool {
        let mut list = self.replicas.write().unwrap();
        if let Some(pos) = list.iter().position(|r| r.replica_id == replica_id) {
            {
                let mut st = list[pos].state.lock().unwrap();
                ReplicaRuntime::set_state_locked(
                    &mut st,
                    &list[pos].state_tag,
                    ReplicaState::Removed,
                );
            }
            list.remove(pos);
            self.topology_gen.fetch_add(1, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// Count currently eligible (Active & Healthy) replicas.
    pub fn eligible_replica_count(&self) -> usize {
        self.replicas
            .read()
            .unwrap()
            .iter()
            .filter(|r| r.is_eligible())
            .count()
    }

    /// Count currently draining replicas.
    pub fn draining_replica_count(&self) -> usize {
        self.replicas
            .read()
            .unwrap()
            .iter()
            .filter(|r| r.is_draining())
            .count()
    }

    /// Sum active in-flight leases across all replicas currently tracked by the pool.
    pub fn total_in_flight(&self) -> u64 {
        self.replicas
            .read()
            .unwrap()
            .iter()
            .map(|r| r.in_flight())
            .sum()
    }

    /// Snapshot `(replica_id, in_flight, state)` for observability/tests.
    pub fn replica_snapshot(&self) -> Vec<(JobId, u64, ReplicaState)> {
        self.replicas
            .read()
            .unwrap()
            .iter()
            .map(|r| (r.replica_id, r.in_flight(), r.state()))
            .collect()
    }

    /// Snapshot `(replica_id, addr)` for every currently eligible (Active & Healthy) replica.
    pub fn eligible_replicas(&self) -> Vec<(JobId, SocketAddr)> {
        self.replicas
            .read()
            .unwrap()
            .iter()
            .filter(|r| r.is_eligible())
            .map(|r| (r.replica_id, r.addr))
            .collect()
    }

    /// Select one eligible replica according to the pool's [`BalancingPolicy`] and
    /// atomically acquire an [`InFlightLease`] (incrementing `in_flight` until dropped).
    pub fn acquire_replica(&self, ctx: &RequestContext) -> Option<InFlightLease> {
        self.acquire_replica_with_load_ttl(ctx, None)
    }

    /// Select one eligible replica, optionally enforcing an upper-bound `load_ttl` override
    /// for [`BalancingPolicy::LeastLoadedReported`].
    pub fn acquire_replica_with_load_ttl(
        &self,
        ctx: &RequestContext,
        load_ttl: Option<Duration>,
    ) -> Option<InFlightLease> {
        let list = self.replicas.read().unwrap();
        let eligible_count = list.iter().filter(|r| r.is_eligible()).count();
        if eligible_count == 0 {
            return None;
        }

        let policy = self.policy.read().unwrap().clone();
        let chosen = match policy {
            BalancingPolicy::RoundRobin => {
                let idx = self.rr_cursor.fetch_add(1, Ordering::Relaxed) % eligible_count;
                if eligible_count == list.len() {
                    Arc::clone(&list[idx])
                } else {
                    Arc::clone(list.iter().filter(|r| r.is_eligible()).nth(idx)?)
                }
            }
            BalancingPolicy::LeastInFlight => self.pick_least_in_flight_from_list(&list)?,
            BalancingPolicy::BoundedConsistentHash {
                key_source,
                load_bound_pct,
            } => {
                let key = ctx.extract_hash_key(&key_source);
                self.pick_bounded_consistent_hash_cached(&list, &key, load_bound_pct)?
            }
            BalancingPolicy::LeastLoadedReported { max_staleness_ms } => self
                .pick_least_loaded_reported_from_list(
                    &list,
                    ctx.now_ms,
                    max_staleness_ms,
                    load_ttl,
                )?,
        };

        chosen.in_flight.fetch_add(1, Ordering::AcqRel);
        Some(InFlightLease { replica: chosen })
    }

    fn pick_least_in_flight_from_list(
        &self,
        list: &[Arc<ReplicaRuntime>],
    ) -> Option<Arc<ReplicaRuntime>> {
        let n = list.len();
        if n == 0 {
            return None;
        }
        let start = self.rr_cursor.fetch_add(1, Ordering::Relaxed) % n;
        let mut best: Option<(usize, u64)> = None;
        for offset in 0..n {
            let idx = (start + offset) % n;
            let r = &list[idx];
            if !r.is_eligible() {
                continue;
            }
            let load = r.in_flight();
            match best {
                None => best = Some((idx, load)),
                Some((_, best_load)) if load < best_load => best = Some((idx, load)),
                _ => {}
            }
        }
        best.map(|(idx, _)| Arc::clone(&list[idx]))
    }

    fn pick_least_in_flight(&self, eligible: &[Arc<ReplicaRuntime>]) -> Arc<ReplicaRuntime> {
        let n = eligible.len();
        let start = self.rr_cursor.fetch_add(1, Ordering::Relaxed) % n;
        let mut best_idx = start;
        let mut best_load = eligible[start].in_flight();
        for offset in 1..n {
            let idx = (start + offset) % n;
            let load = eligible[idx].in_flight();
            if load < best_load {
                best_load = load;
                best_idx = idx;
            }
        }
        Arc::clone(&eligible[best_idx])
    }

    fn pick_bounded_consistent_hash_cached(
        &self,
        list: &[Arc<ReplicaRuntime>],
        key: &[u8],
        load_bound_pct: u32,
    ) -> Option<Arc<ReplicaRuntime>> {
        let cur_gen = self.topology_gen.load(Ordering::Acquire);
        {
            let cached = self.hash_ring.read().unwrap();
            if cached.generation == cur_gen && !cached.eligible.is_empty() {
                return Some(self.walk_bounded_ring(
                    &cached.eligible,
                    &cached.ring,
                    key,
                    load_bound_pct,
                ));
            }
        }

        // Rebuild cached deterministic SHA-256 virtual-node ring once per topology change.
        let eligible: Vec<Arc<ReplicaRuntime>> =
            list.iter().filter(|r| r.is_eligible()).cloned().collect();
        if eligible.is_empty() {
            return None;
        }
        const VNODES: u32 = 64;
        let mut ring: Vec<(u64, usize)> = Vec::with_capacity(eligible.len() * (VNODES as usize));
        for (idx, r) in eligible.iter().enumerate() {
            let id_bytes = r.replica_id.to_le_bytes();
            for v in 0..VNODES {
                let mut vkey = [0u8; 14];
                vkey[..10].copy_from_slice(&id_bytes);
                vkey[10..14].copy_from_slice(&v.to_le_bytes());
                let digest = sha256(&vkey);
                let pt = u64::from_le_bytes(digest[0..8].try_into().unwrap());
                ring.push((pt, idx));
            }
        }
        ring.sort_unstable_by_key(|&(pt, _)| pt);

        let chosen = self.walk_bounded_ring(&eligible, &ring, key, load_bound_pct);
        let mut cache = self.hash_ring.write().unwrap();
        cache.generation = cur_gen;
        cache.eligible = eligible;
        cache.ring = ring;
        Some(chosen)
    }

    fn walk_bounded_ring(
        &self,
        eligible: &[Arc<ReplicaRuntime>],
        ring: &[(u64, usize)],
        key: &[u8],
        load_bound_pct: u32,
    ) -> Arc<ReplicaRuntime> {
        let n = eligible.len();
        if n == 1 || ring.is_empty() {
            return Arc::clone(&eligible[0]);
        }

        let total_load: u64 = eligible.iter().map(|r| r.in_flight()).sum();
        let factor = (load_bound_pct.max(100) as f64) / 100.0;
        let cap = (((total_load + 1) as f64 / (n as f64)) * factor)
            .ceil()
            .max(1.0) as u64;

        let key_digest = sha256(key);
        let target = u64::from_le_bytes(key_digest[0..8].try_into().unwrap());
        let start = match ring.binary_search_by_key(&target, |&(pt, _)| pt) {
            Ok(i) | Err(i) => i % ring.len(),
        };

        let mut seen = vec![false; n];
        let mut seen_count = 0usize;
        for step in 0..ring.len() {
            let idx = ring[(start + step) % ring.len()].1;
            if seen[idx] {
                continue;
            }
            seen[idx] = true;
            seen_count += 1;
            if eligible[idx].in_flight() < cap {
                return Arc::clone(&eligible[idx]);
            }
            if seen_count == n {
                break;
            }
        }

        // Rounding fallback: select least in-flight replica.
        self.pick_least_in_flight(eligible)
    }

    fn pick_least_loaded_reported_from_list(
        &self,
        list: &[Arc<ReplicaRuntime>],
        now_ms: u64,
        max_staleness_ms: u64,
        load_ttl: Option<Duration>,
    ) -> Option<Arc<ReplicaRuntime>> {
        let n = list.len();
        if n == 0 {
            return None;
        }
        let mono_now_ns = Instant::now()
            .saturating_duration_since(self.created_at)
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64;

        let (eff_ms, eff_ns) = match load_ttl {
            Some(ttl) => {
                let ttl_ms = ttl.as_millis().min(u128::from(u64::MAX)) as u64;
                let ttl_ns = ttl.as_nanos().min(u128::from(u64::MAX)) as u64;
                if max_staleness_ms == 0 {
                    (ttl_ms, ttl_ns)
                } else {
                    (
                        max_staleness_ms.min(ttl_ms),
                        max_staleness_ms.saturating_mul(1_000_000).min(ttl_ns),
                    )
                }
            }
            None => (max_staleness_ms, max_staleness_ms.saturating_mul(1_000_000)),
        };

        let start = self.rr_cursor.fetch_add(1, Ordering::Relaxed) % n;
        let mut best: Option<(u64, u64, usize)> = None;
        let mut any_missing_or_stale = false;

        for offset in 0..n {
            let idx = (start + offset) % n;
            let r = &list[idx];
            if !r.is_eligible() {
                continue;
            }
            let fresh_score = if r.has_mono_load.load(Ordering::Acquire) {
                let updated_ns = r.reported_load_mono_ns.load(Ordering::Acquire);
                if mono_now_ns.saturating_sub(updated_ns) <= eff_ns {
                    Some(r.reported_load_score.load(Ordering::Acquire))
                } else {
                    None
                }
            } else if r.has_reported_load.load(Ordering::Acquire) {
                let updated_ms = r.reported_load_updated_ms.load(Ordering::Acquire);
                if now_ms.saturating_sub(updated_ms) <= eff_ms {
                    Some(r.reported_load_score.load(Ordering::Acquire))
                } else {
                    None
                }
            } else {
                None
            };

            let Some(score) = fresh_score else {
                any_missing_or_stale = true;
                break;
            };

            let in_flight = r.in_flight();
            let candidate = (score, in_flight, idx);
            let is_better = match best {
                None => true,
                Some((b_score, b_inflight, _)) => {
                    score < b_score || (score == b_score && in_flight < b_inflight)
                }
            };
            if is_better {
                best = Some(candidate);
            }
        }

        if any_missing_or_stale {
            return self.pick_least_in_flight_from_list(list);
        }

        match best {
            Some((_, _, idx)) => Some(Arc::clone(&list[idx])),
            None => self.pick_least_in_flight_from_list(list),
        }
    }
}

// ===========================================================================
// 3. Scale-From-Zero First-Bytes Hold Coordinator
// ===========================================================================

/// Error returned by [`ReplicaWakeup::ensure_replica`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WakeupError(pub String);

impl fmt::Display for WakeupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "replica wakeup error: {}", self.0)
    }
}

impl std::error::Error for WakeupError {}

/// Demand snapshot passed to [`ReplicaWakeup::ensure_replica`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WakeDemand {
    /// Requests held for the service, the one that triggered this call included.
    pub queued: usize,
    /// How long the triggering request can still be held; earlier holds have less.
    pub wait: Duration,
}

/// Pluggable control-plane hook invoked when traffic arrives for a service with 0 ready replicas.
pub trait ReplicaWakeup: Send + Sync {
    fn ensure_replica(&self, service_id: &str, demand: WakeDemand) -> Result<(), WakeupError>;
}

/// No-op wakeup hook returning an error (used when scale-from-zero is disabled).
#[derive(Default)]
pub struct NoopReplicaWakeup;

impl ReplicaWakeup for NoopReplicaWakeup {
    fn ensure_replica(&self, service_id: &str, _demand: WakeDemand) -> Result<(), WakeupError> {
        Err(WakeupError(format!(
            "scale-from-zero wakeup not configured for service `{service_id}`"
        )))
    }
}

/// Default upper bound on a cold-start hold when no periodic load reporter is running
/// (the single wake post's demand entry at the control plane lives at most 60 s).
pub const DEFAULT_MAX_COLD_START_TIMEOUT: Duration = Duration::from_secs(60);

/// Default upper bound on a cold-start hold when a periodic [`crate::load_report::LoadReporter`]
/// is running and refreshes demand every period.
pub const DEFAULT_MAX_COLD_START_TIMEOUT_WITH_REPORTER: Duration = Duration::from_secs(600);

/// Bounds and timeouts protecting the proxy against DoS while holding scale-from-zero bytes.
#[derive(Clone, Debug)]
pub struct ScaleFromZeroConfig {
    pub cold_start_timeout: Duration,
    /// Upper bound on how long a request may be held waiting for a cold start. Defaults to 60 s
    /// without a periodic load reporter ([`DEFAULT_MAX_COLD_START_TIMEOUT`]) and 600 s with one
    /// ([`ScaleFromZeroConfig::with_load_reporter`], [`DEFAULT_MAX_COLD_START_TIMEOUT_WITH_REPORTER`]).
    pub max_cold_start_timeout: Duration,
    pub max_held_connections_per_service: usize,
    pub max_held_per_service_cap: usize,
    pub max_held_connections_global: usize,
    pub max_held_bytes_global: usize,
    pub max_in_flight_demand_updates: usize,
}

impl ScaleFromZeroConfig {
    /// Default configuration when a periodic [`crate::load_report::LoadReporter`] is running to
    /// refresh demand while requests are held (`max_cold_start_timeout` = 600 s).
    pub fn with_load_reporter() -> Self {
        Self {
            max_cold_start_timeout: DEFAULT_MAX_COLD_START_TIMEOUT_WITH_REPORTER,
            ..Self::default()
        }
    }
}

impl Default for ScaleFromZeroConfig {
    fn default() -> Self {
        Self {
            cold_start_timeout: Duration::from_secs(5),
            max_cold_start_timeout: DEFAULT_MAX_COLD_START_TIMEOUT,
            max_held_connections_per_service: 128,
            max_held_per_service_cap: 1024,
            max_held_connections_global: 4096,
            max_held_bytes_global: 64 * 1024 * 1024,
            max_in_flight_demand_updates: 64,
        }
    }
}

/// Error returned while waiting for a scale-from-zero replica.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScaleFromZeroError {
    NoReadyReplicas,
    HoldLimitExceeded,
    ColdStartTimeout,
    WakeupFailed(String),
}

struct ServiceHoldState {
    held: usize,
    wake_gen: Option<u64>,
    reported_depth: usize,
    wake_error: Option<String>,
}

struct ScaleFromZeroState {
    global_held_conns: usize,
    global_held_bytes: usize,
    next_wake_gen: u64,
    in_flight_demand_updates: usize,
    services: HashMap<String, ServiceHoldState>,
}

struct DemandUpdateSlotGuard {
    inner: Arc<ScaleFromZeroInner>,
}

impl Drop for DemandUpdateSlotGuard {
    fn drop(&mut self) {
        let mut st = self.inner.state.lock().unwrap();
        st.in_flight_demand_updates = st.in_flight_demand_updates.saturating_sub(1);
    }
}

enum WakeAction {
    None,
    Initial {
        demand: WakeDemand,
        wake_gen: u64,
    },
    DemandUpdate {
        demand: WakeDemand,
        wake_gen: u64,
        slot: DemandUpdateSlotGuard,
    },
}

/// Snapshot of currently held scale-from-zero resources.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct HoldStats {
    pub global_held_conns: usize,
    pub global_held_bytes: usize,
}

struct ScaleFromZeroInner {
    state: Mutex<ScaleFromZeroState>,
    cv: Condvar,
    async_notify: tokio::sync::Notify,
    demand_update_failures: AtomicU64,
    demand_updates_dropped: AtomicU64,
}

impl ScaleFromZeroInner {
    fn notify_replica_ready(&self, service_id: &str) {
        let mut st = self.state.lock().unwrap();
        let Some(entry) = st.services.get_mut(service_id) else {
            return;
        };
        entry.wake_gen = None;
        entry.wake_error = None;
        self.cv.notify_all();
        self.async_notify.notify_waiters();
    }

    fn notify_wakeup_failed(&self, service_id: &str, reason: impl Into<String>) {
        let mut st = self.state.lock().unwrap();
        let Some(entry) = st.services.get_mut(service_id) else {
            return;
        };
        entry.wake_gen = None;
        entry.wake_error = Some(reason.into());
        self.cv.notify_all();
        self.async_notify.notify_waiters();
    }

    fn notify_wakeup_failed_for_gen(
        &self,
        service_id: &str,
        wake_gen: u64,
        reason: impl Into<String>,
    ) -> bool {
        let mut st = self.state.lock().unwrap();
        let Some(entry) = st.services.get_mut(service_id) else {
            return false;
        };
        if entry.wake_gen != Some(wake_gen) {
            return false;
        }
        entry.wake_gen = None;
        entry.wake_error = Some(reason.into());
        self.cv.notify_all();
        self.async_notify.notify_waiters();
        true
    }

    fn is_wake_gen_active(&self, service_id: &str, wake_gen: u64) -> bool {
        let st = self.state.lock().unwrap();
        st.services
            .get(service_id)
            .is_some_and(|entry| entry.wake_gen == Some(wake_gen))
    }
}

/// Coordinates bounded first-bytes holding and coalesced clone wakeup for scale-from-zero services.
pub struct ScaleFromZeroCoordinator {
    config: ScaleFromZeroConfig,
    wakeup: Arc<dyn ReplicaWakeup>,
    inner: Arc<ScaleFromZeroInner>,
}

impl ScaleFromZeroCoordinator {
    pub fn new(config: ScaleFromZeroConfig, wakeup: Arc<dyn ReplicaWakeup>) -> Self {
        Self {
            config,
            wakeup,
            inner: Arc::new(ScaleFromZeroInner {
                state: Mutex::new(ScaleFromZeroState {
                    global_held_conns: 0,
                    global_held_bytes: 0,
                    next_wake_gen: 1,
                    in_flight_demand_updates: 0,
                    services: HashMap::new(),
                }),
                cv: Condvar::new(),
                async_notify: tokio::sync::Notify::new(),
                demand_update_failures: AtomicU64::new(0),
                demand_updates_dropped: AtomicU64::new(0),
            }),
        }
    }

    pub fn config(&self) -> &ScaleFromZeroConfig {
        &self.config
    }

    pub fn hold_stats(&self) -> HoldStats {
        let st = self.inner.state.lock().unwrap();
        HoldStats {
            global_held_conns: st.global_held_conns,
            global_held_bytes: st.global_held_bytes,
        }
    }

    /// Return the number of requests currently held for `service_id`.
    pub fn held_count(&self, service_id: &str) -> usize {
        let st = self.inner.state.lock().unwrap();
        st.services.get(service_id).map_or(0, |s| s.held)
    }

    pub fn demand_update_failures(&self) -> u64 {
        self.inner.demand_update_failures.load(Ordering::Acquire)
    }

    pub fn demand_updates_dropped(&self) -> u64 {
        self.inner.demand_updates_dropped.load(Ordering::Acquire)
    }

    /// Notify waiters that at least one replica for `service_id` is now attached and ready.
    pub fn notify_replica_ready(&self, service_id: &str) {
        self.inner.notify_replica_ready(service_id);
    }

    /// Notify waiters that waking `service_id` failed so held clients fail fast.
    pub fn notify_wakeup_failed(&self, service_id: &str, reason: impl Into<String>) {
        self.inner.notify_wakeup_failed(service_id, reason);
    }

    fn effective_hold_timeout(&self, pool: &ServicePool) -> Duration {
        pool.hold_timeout()
            .unwrap_or(self.config.cold_start_timeout)
            .min(self.config.max_cold_start_timeout)
    }

    fn effective_max_held_per_service(&self, pool: &ServicePool) -> usize {
        pool.max_held()
            .unwrap_or(self.config.max_held_connections_per_service)
            .min(self.config.max_held_per_service_cap)
    }

    fn register_hold(
        &self,
        service_id: &str,
        held_bytes_len: usize,
        hold_timeout: Duration,
        max_held_per_service: usize,
    ) -> Result<WakeAction, ScaleFromZeroError> {
        let mut st = self.inner.state.lock().unwrap();
        let svc_held = st.services.get(service_id).map_or(0, |s| s.held);
        if st.global_held_conns >= self.config.max_held_connections_global
            || svc_held >= max_held_per_service
            || st.global_held_bytes.saturating_add(held_bytes_len)
                > self.config.max_held_bytes_global
        {
            return Err(ScaleFromZeroError::HoldLimitExceeded);
        }
        st.global_held_conns += 1;
        st.global_held_bytes += held_bytes_len;
        let new_held = svc_held + 1;
        let demand = WakeDemand {
            queued: new_held,
            wait: hold_timeout,
        };

        // A wake is due on the first hold or when an earlier one was satisfied/failed and holds remain.
        let need_initial = st
            .services
            .get(service_id)
            .is_none_or(|s| s.wake_gen.is_none());
        if need_initial {
            let wake_gen = st.next_wake_gen;
            st.next_wake_gen = st.next_wake_gen.wrapping_add(1);
            let entry = st
                .services
                .entry(service_id.to_owned())
                .or_insert(ServiceHoldState {
                    held: 0,
                    wake_gen: None,
                    reported_depth: 0,
                    wake_error: None,
                });
            entry.held = new_held;
            entry.wake_gen = Some(wake_gen);
            entry.reported_depth = new_held;
            entry.wake_error = None;
            return Ok(WakeAction::Initial { demand, wake_gen });
        }

        let (wake_gen, should_update) = {
            let entry = st.services.get_mut(service_id).unwrap();
            entry.held = new_held;
            let wake_gen = entry.wake_gen.unwrap();
            let should_update = new_held >= entry.reported_depth.saturating_mul(2);
            (wake_gen, should_update)
        };
        if should_update {
            if st.in_flight_demand_updates >= self.config.max_in_flight_demand_updates {
                self.inner
                    .demand_updates_dropped
                    .fetch_add(1, Ordering::AcqRel);
                return Ok(WakeAction::None);
            }
            st.services.get_mut(service_id).unwrap().reported_depth = new_held;
            st.in_flight_demand_updates += 1;
            Ok(WakeAction::DemandUpdate {
                demand,
                wake_gen,
                slot: DemandUpdateSlotGuard {
                    inner: Arc::clone(&self.inner),
                },
            })
        } else {
            Ok(WakeAction::None)
        }
    }

    /// Acquire a ready replica immediately, or if the service has 0 ready replicas and
    /// `scale_from_zero == true`, hold the client's first bytes up to `cold_start_timeout`
    /// while invoking [`ReplicaWakeup::ensure_replica`] (coalesced across concurrent arrivals).
    pub fn acquire_or_hold(
        &self,
        pool: &ServicePool,
        held_bytes_len: usize,
        ctx: &RequestContext,
    ) -> Result<InFlightLease, ScaleFromZeroError> {
        if let Some(lease) = pool.acquire_replica(ctx) {
            return Ok(lease);
        }
        if !pool.scale_from_zero() {
            return Err(ScaleFromZeroError::NoReadyReplicas);
        }

        let service_id = pool.service_id().to_owned();
        let hold_timeout = self.effective_hold_timeout(pool);
        let max_held_per_service = self.effective_max_held_per_service(pool);
        let wake_action = self.register_hold(
            &service_id,
            held_bytes_len,
            hold_timeout,
            max_held_per_service,
        )?;

        // RAII guard ensures held connection/byte budgets are ALWAYS released on every exit path.
        let _budget = HoldBudgetGuard {
            inner: Arc::clone(&self.inner),
            service_id: service_id.clone(),
            held_bytes_len,
        };
        let deadline = Instant::now() + hold_timeout;

        match wake_action {
            WakeAction::None => {}
            WakeAction::Initial { demand, wake_gen } => {
                if self.inner.is_wake_gen_active(&service_id, wake_gen)
                    && let Err(err) = self.wakeup.ensure_replica(&service_id, demand)
                    && self
                        .inner
                        .notify_wakeup_failed_for_gen(&service_id, wake_gen, err.0.clone())
                {
                    return Err(ScaleFromZeroError::WakeupFailed(err.0));
                }
            }
            WakeAction::DemandUpdate {
                demand,
                wake_gen,
                slot,
            } => {
                let _slot = slot;
                if self.inner.is_wake_gen_active(&service_id, wake_gen) {
                    if self.wakeup.ensure_replica(&service_id, demand).is_err() {
                        self.inner
                            .demand_update_failures
                            .fetch_add(1, Ordering::AcqRel);
                    } else {
                        self.inner.cv.notify_all();
                        self.inner.async_notify.notify_waiters();
                    }
                }
            }
        }

        let mut st = self.inner.state.lock().unwrap();
        loop {
            if let Some(lease) = pool.acquire_replica(ctx) {
                if let Some(entry) = st.services.get_mut(&service_id)
                    && entry.wake_gen.take().is_some()
                {
                    self.inner.cv.notify_all();
                    self.inner.async_notify.notify_waiters();
                }
                return Ok(lease);
            }
            if let Some(err) = st
                .services
                .get(&service_id)
                .and_then(|entry| entry.wake_error.as_ref())
            {
                return Err(ScaleFromZeroError::WakeupFailed(err.clone()));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(ScaleFromZeroError::ColdStartTimeout);
            }
            let wait_for = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(25));
            let (new_st, _) = self.inner.cv.wait_timeout(st, wait_for).unwrap();
            st = new_st;
        }
    }

    /// Non-blocking async variant of [`Self::acquire_or_hold`] for Tokio-based L7 routers.
    ///
    /// Runs [`ReplicaWakeup::ensure_replica`] on a blocking worker thread (coalesced across
    /// concurrent HTTP/1.1 requests and HTTP/2 streams) so single-core Tokio reactors never stall,
    /// and enforces the exact same hold budgets and `cold_start_timeout`.
    pub async fn acquire_or_hold_async(
        &self,
        pool: &ServicePool,
        held_bytes_len: usize,
        ctx: &RequestContext,
        load_ttl: Option<Duration>,
        wakeup_override: Option<&Arc<dyn ReplicaWakeup>>,
    ) -> Result<InFlightLease, ScaleFromZeroError> {
        if let Some(lease) = pool.acquire_replica_with_load_ttl(ctx, load_ttl) {
            return Ok(lease);
        }
        if !pool.scale_from_zero() {
            return Err(ScaleFromZeroError::NoReadyReplicas);
        }

        let service_id = pool.service_id().to_owned();
        let hold_timeout = self.effective_hold_timeout(pool);
        let max_held_per_service = self.effective_max_held_per_service(pool);
        let wake_action = self.register_hold(
            &service_id,
            held_bytes_len,
            hold_timeout,
            max_held_per_service,
        )?;

        let _budget = HoldBudgetGuard {
            inner: Arc::clone(&self.inner),
            service_id: service_id.clone(),
            held_bytes_len,
        };

        match wake_action {
            WakeAction::None => {}
            WakeAction::Initial { demand, wake_gen } => {
                let wakeup = wakeup_override
                    .map(Arc::clone)
                    .unwrap_or_else(|| Arc::clone(&self.wakeup));
                let inner_bg = Arc::clone(&self.inner);
                let svc_bg = service_id.clone();
                tokio::task::spawn_blocking(move || {
                    if !inner_bg.is_wake_gen_active(&svc_bg, wake_gen) {
                        return;
                    }
                    match wakeup.ensure_replica(&svc_bg, demand) {
                        Ok(()) => {
                            if inner_bg.is_wake_gen_active(&svc_bg, wake_gen) {
                                inner_bg.cv.notify_all();
                                inner_bg.async_notify.notify_waiters();
                            }
                        }
                        Err(err) => {
                            inner_bg.notify_wakeup_failed_for_gen(&svc_bg, wake_gen, err.0);
                        }
                    }
                });
            }
            WakeAction::DemandUpdate {
                demand,
                wake_gen,
                slot,
            } => {
                let wakeup = wakeup_override
                    .map(Arc::clone)
                    .unwrap_or_else(|| Arc::clone(&self.wakeup));
                let inner_bg = Arc::clone(&self.inner);
                let svc_bg = service_id.clone();
                tokio::task::spawn_blocking(move || {
                    let _slot = slot;
                    if !inner_bg.is_wake_gen_active(&svc_bg, wake_gen) {
                        return;
                    }
                    match wakeup.ensure_replica(&svc_bg, demand) {
                        Ok(()) => {
                            if inner_bg.is_wake_gen_active(&svc_bg, wake_gen) {
                                inner_bg.cv.notify_all();
                                inner_bg.async_notify.notify_waiters();
                            }
                        }
                        Err(_) => {
                            inner_bg
                                .demand_update_failures
                                .fetch_add(1, Ordering::AcqRel);
                        }
                    }
                });
            }
        }

        let deadline = Instant::now() + hold_timeout;
        loop {
            // Register waiter BEFORE checking pool/error state to avoid lost wakeups.
            let notified = self.inner.async_notify.notified();
            if let Some(lease) = pool.acquire_replica_with_load_ttl(ctx, load_ttl) {
                let mut st = self.inner.state.lock().unwrap();
                if let Some(entry) = st.services.get_mut(&service_id)
                    && entry.wake_gen.take().is_some()
                {
                    self.inner.cv.notify_all();
                    self.inner.async_notify.notify_waiters();
                }
                return Ok(lease);
            }
            {
                let st = self.inner.state.lock().unwrap();
                if let Some(err) = st
                    .services
                    .get(&service_id)
                    .and_then(|entry| entry.wake_error.as_ref())
                {
                    return Err(ScaleFromZeroError::WakeupFailed(err.clone()));
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(ScaleFromZeroError::ColdStartTimeout);
            }
            let wait_for = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(5));
            let _ = tokio::time::timeout(wait_for, notified).await;
        }
    }
}

struct HoldBudgetGuard {
    inner: Arc<ScaleFromZeroInner>,
    service_id: String,
    held_bytes_len: usize,
}

impl Drop for HoldBudgetGuard {
    fn drop(&mut self) {
        let mut st = self.inner.state.lock().unwrap();
        st.global_held_conns = st.global_held_conns.saturating_sub(1);
        st.global_held_bytes = st.global_held_bytes.saturating_sub(self.held_bytes_len);
        if let Some(entry) = st.services.get_mut(&self.service_id) {
            entry.held = entry.held.saturating_sub(1);
            if entry.held == 0 {
                st.services.remove(&self.service_id);
            }
        }
    }
}

/// Format an explicit HTTP/1.1 `503 Service Unavailable` response with `Retry-After`.
pub fn format_http_503_retry_after(retry_after_secs: u64, reason: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 503 Service Unavailable\r\nRetry-After: {retry_after_secs}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        reason.len(),
        reason
    )
    .into_bytes()
}

// ===========================================================================
// 4. Production Shared-Address Port-443 Proxy Tier Server (with Replica & Node Drain)
// ===========================================================================

/// Configuration for [`ProxyTierServer`].
#[derive(Clone, Debug)]
pub struct ProxyTierConfig {
    pub listen_addr: SocketAddr,
    pub max_client_hello_bytes: usize,
    pub hello_read_timeout: Duration,
    pub backend_connect_timeout: Duration,
    /// When `true`, prepend `PP2_TYPE_AUTHORITY` TLV containing the SNI hostname to PROXY v2.
    pub include_authority_tlv: bool,
}

impl Default for ProxyTierConfig {
    fn default() -> Self {
        Self {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            max_client_hello_bytes: DEFAULT_MAX_CLIENT_HELLO_BYTES,
            hello_read_timeout: DEFAULT_HELLO_READ_TIMEOUT,
            backend_connect_timeout: Duration::from_secs(3),
            include_authority_tlv: true,
        }
    }
}

/// Result returned by [`ProxyTierServer::begin_replica_drain`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplicaDrainReport {
    pub service_id: String,
    pub replica_id: JobId,
    pub drained_gracefully: usize,
    pub forcibly_reset: usize,
    pub elapsed: Duration,
}

/// Metrics tracked by [`ProxyTierServer`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProxyTierMetrics {
    pub connections_accepted: u64,
    pub connections_routed: u64,
    pub connections_sni_failed: u64,
    pub connections_rejected_unverified_or_unknown: u64,
    pub connections_scale_from_zero_held: u64,
    pub connections_scale_from_zero_timeout: u64,
    pub connections_scale_from_zero_cap_rejected: u64,
    pub connections_backend_failed: u64,
    pub replica_drain_resets: u64,
    pub node_drain_resets: u64,
}

struct TrackedConn {
    service_id: Option<String>,
    replica_id: Option<JobId>,
    client: TcpStream,
    backend: Option<TcpStream>,
}

struct TierSharedState {
    draining_node: AtomicBool,
    force_reset_all: AtomicBool,
    next_conn_id: AtomicU64,
    active: Mutex<HashMap<u64, TrackedConn>>,
    active_cv: Condvar,
    metrics: Mutex<ProxyTierMetrics>,
}

/// Production shared-address port-443 SNI pass-through proxy tier supporting:
/// - Domain directory lookup (single-label wildcard + fail-closed custom domains)
/// - Replica-pool balancing (`RoundRobin`, `LeastInFlight`, `BoundedConsistentHash`, `LeastLoadedReported`)
/// - Scale-from-zero first-bytes ClientHello hold & replay
/// - Independent departing-replica drain AND departing-proxy-node drain
/// - Compliant PROXY protocol v2 + authority TLV carrying exact external client IP
pub struct ProxyTierServer {
    listen_addr: SocketAddr,
    directory: Arc<dyn IngressDirectory>,
    scale_from_zero: Arc<ScaleFromZeroCoordinator>,
    shared: Arc<TierSharedState>,
    accept_thread: Option<JoinHandle<()>>,
}

impl ProxyTierServer {
    pub fn start(
        config: ProxyTierConfig,
        directory: Arc<dyn IngressDirectory>,
        scale_from_zero: Arc<ScaleFromZeroCoordinator>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(config.listen_addr)?;
        let listen_addr = listener.local_addr()?;

        let shared = Arc::new(TierSharedState {
            draining_node: AtomicBool::new(false),
            force_reset_all: AtomicBool::new(false),
            next_conn_id: AtomicU64::new(1),
            active: Mutex::new(HashMap::new()),
            active_cv: Condvar::new(),
            metrics: Mutex::new(ProxyTierMetrics::default()),
        });

        let shared_bg = Arc::clone(&shared);
        let dir_bg = Arc::clone(&directory);
        let s0_bg = Arc::clone(&scale_from_zero);

        let accept_thread = thread::Builder::new()
            .name("rvisor-proxy-tier-accept".into())
            .spawn(move || {
                loop {
                    if shared_bg.draining_node.load(Ordering::Acquire) {
                        break;
                    }
                    match listener.accept() {
                        Ok((stream, client_addr)) => {
                            if shared_bg.draining_node.load(Ordering::Acquire) {
                                let _ = stream.shutdown(Shutdown::Both);
                                break;
                            }
                            let conn_id = shared_bg.next_conn_id.fetch_add(1, Ordering::Relaxed);
                            shared_bg.metrics.lock().unwrap().connections_accepted += 1;
                            if let Ok(client_clone) = stream.try_clone() {
                                shared_bg.active.lock().unwrap().insert(
                                    conn_id,
                                    TrackedConn {
                                        service_id: None,
                                        replica_id: None,
                                        client: client_clone,
                                        backend: None,
                                    },
                                );
                            }
                            let cfg = config.clone();
                            let d = Arc::clone(&dir_bg);
                            let s0 = Arc::clone(&s0_bg);
                            let st = Arc::clone(&shared_bg);
                            let _ = thread::Builder::new()
                                .name(format!("rvisor-proxy-tier-{conn_id}"))
                                .spawn(move || {
                                    handle_tier_connection(
                                        conn_id,
                                        stream,
                                        client_addr,
                                        listen_addr,
                                        cfg,
                                        d,
                                        s0,
                                        st,
                                    );
                                });
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            if shared_bg.draining_node.load(Ordering::Acquire) {
                                break;
                            }
                            thread::sleep(Duration::from_millis(1));
                        }
                    }
                }
                drop(listener);
            })?;

        Ok(Self {
            listen_addr,
            directory,
            scale_from_zero,
            shared,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub fn metrics(&self) -> ProxyTierMetrics {
        self.shared.metrics.lock().unwrap().clone()
    }

    pub fn active_connections(&self) -> usize {
        self.shared.active.lock().unwrap().len()
    }

    /// Notify scale-from-zero waiters that a replica for `service_id` is now ready.
    pub fn notify_replica_ready(&self, service_id: &str) {
        self.scale_from_zero.notify_replica_ready(service_id);
    }

    /// Gracefully drain one departing replica of `service_id`:
    /// 1. Marks replica `Draining` immediately so zero new connections choose it.
    /// 2. Keeps existing long-lived connections pinned to that replica alive up to `timeout`.
    /// 3. At `timeout`, forcibly shuts down only remaining connections on that departing replica
    ///    (never disturbing connections on healthy replicas) and removes the replica from the pool.
    pub fn begin_replica_drain(
        &self,
        service_id: &str,
        replica_id: JobId,
        timeout: Duration,
    ) -> ReplicaDrainReport {
        let start = Instant::now();
        let deadline = start + timeout;

        if let Some(pool) = self.directory.get_service_pool(service_id) {
            pool.mark_replica_draining(replica_id, deadline);
        }

        let count_matching = |map: &HashMap<u64, TrackedConn>| -> usize {
            map.values()
                .filter(|c| {
                    c.service_id.as_deref() == Some(service_id) && c.replica_id == Some(replica_id)
                })
                .count()
        };

        let mut active = self.shared.active.lock().unwrap();
        let initial = count_matching(&active);

        while count_matching(&active) > 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait_for = deadline.saturating_duration_since(now);
            let (next, _) = self
                .shared
                .active_cv
                .wait_timeout(active, wait_for)
                .unwrap();
            active = next;
        }

        let remaining = count_matching(&active);
        let drained_gracefully = initial.saturating_sub(remaining);

        if remaining > 0 {
            for conn in active.values() {
                if conn.service_id.as_deref() == Some(service_id)
                    && conn.replica_id == Some(replica_id)
                {
                    let _ = conn.client.shutdown(Shutdown::Both);
                    if let Some(ref b) = conn.backend {
                        let _ = b.shutdown(Shutdown::Both);
                    }
                }
            }
            self.shared.metrics.lock().unwrap().replica_drain_resets += remaining as u64;
            let cleanup_deadline = Instant::now() + Duration::from_secs(2);
            while count_matching(&active) > 0 && Instant::now() < cleanup_deadline {
                let wait_for = cleanup_deadline.saturating_duration_since(Instant::now());
                let (next, _) = self
                    .shared
                    .active_cv
                    .wait_timeout(active, wait_for)
                    .unwrap();
                active = next;
            }
        }
        drop(active);

        if let Some(pool) = self.directory.get_service_pool(service_id) {
            pool.remove_replica(replica_id);
        }

        ReplicaDrainReport {
            service_id: service_id.to_owned(),
            replica_id,
            drained_gracefully,
            forcibly_reset: remaining,
            elapsed: start.elapsed(),
        }
    }

    /// Begin a bounded graceful drain of this entire proxy node.
    pub fn begin_node_drain(&mut self, timeout: Duration) -> DrainReport {
        let start = Instant::now();
        self.shared.draining_node.store(true, Ordering::Release);

        if self.accept_thread.is_some() {
            let wake_addr = match self.listen_addr {
                SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), v4.port())
                }
                SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
                    SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), v6.port())
                }
                other => other,
            };
            let _ = TcpStream::connect_timeout(&wake_addr, Duration::from_millis(200));
        }

        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }

        let deadline = start + timeout;
        let mut active = self.shared.active.lock().unwrap();
        let initial = active.len();

        while !active.is_empty() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait_for = deadline.saturating_duration_since(now);
            let (next, _) = self
                .shared
                .active_cv
                .wait_timeout(active, wait_for)
                .unwrap();
            active = next;
        }

        let forcibly_reset = active.len();
        let drained_gracefully = initial.saturating_sub(forcibly_reset);
        if forcibly_reset > 0 {
            self.shared.force_reset_all.store(true, Ordering::Release);
            for conn in active.values() {
                let _ = conn.client.shutdown(Shutdown::Both);
                if let Some(ref b) = conn.backend {
                    let _ = b.shutdown(Shutdown::Both);
                }
            }
            self.shared.metrics.lock().unwrap().node_drain_resets += forcibly_reset as u64;
            let cleanup_deadline = Instant::now() + Duration::from_secs(2);
            while !active.is_empty() && Instant::now() < cleanup_deadline {
                let wait_for = cleanup_deadline.saturating_duration_since(Instant::now());
                let (next, _) = self
                    .shared
                    .active_cv
                    .wait_timeout(active, wait_for)
                    .unwrap();
                active = next;
            }
        }
        drop(active);

        DrainReport {
            drained_gracefully,
            forcibly_reset,
            elapsed: start.elapsed(),
        }
    }
}

impl Drop for ProxyTierServer {
    fn drop(&mut self) {
        if self.accept_thread.is_some() || !self.shared.active.lock().unwrap().is_empty() {
            let _ = self.begin_node_drain(Duration::from_millis(200));
        }
    }
}

struct TierConnGuard {
    conn_id: u64,
    shared: Arc<TierSharedState>,
}

impl Drop for TierConnGuard {
    fn drop(&mut self) {
        self.shared.active.lock().unwrap().remove(&self.conn_id);
        self.shared.active_cv.notify_all();
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_tier_connection(
    conn_id: u64,
    mut client: TcpStream,
    client_addr: SocketAddr,
    local_addr: SocketAddr,
    config: ProxyTierConfig,
    directory: Arc<dyn IngressDirectory>,
    scale_from_zero: Arc<ScaleFromZeroCoordinator>,
    shared: Arc<TierSharedState>,
) {
    let _guard = TierConnGuard {
        conn_id,
        shared: Arc::clone(&shared),
    };
    let _ = client.set_nodelay(true);

    // 1. Streaming bounded TLS ClientHello SNI extraction.
    let (sni, raw_hello) = match read_client_hello_sni(
        &mut client,
        config.max_client_hello_bytes,
        config.hello_read_timeout,
    ) {
        Ok(res) => res,
        Err(_) => {
            shared.metrics.lock().unwrap().connections_sni_failed += 1;
            let _ = client.shutdown(Shutdown::Both);
            return;
        }
    };

    // 2. Fail-closed directory lookup (rejects platform API/console, unverified/revoked custom domains).
    let resolved = match directory.resolve_hostname(&sni) {
        Ok(r) => r,
        Err(_) => {
            shared
                .metrics
                .lock()
                .unwrap()
                .connections_rejected_unverified_or_unknown += 1;
            let _ = client.write_all(&TLS_ALERT_FATAL_UNRECOGNIZED_NAME);
            let _ = client.shutdown(Shutdown::Both);
            return;
        }
    };

    // 3. Acquire an eligible replica via the service's BalancingPolicy, holding ClientHello
    //    bytes up to `cold_start_timeout` if scale-from-zero is active.
    let ctx = RequestContext::from_client_addr(client_addr);
    let was_zero = resolved.pool.eligible_replica_count() == 0 && resolved.pool.scale_from_zero();
    if was_zero {
        shared
            .metrics
            .lock()
            .unwrap()
            .connections_scale_from_zero_held += 1;
    }

    let lease = match scale_from_zero.acquire_or_hold(&resolved.pool, raw_hello.len(), &ctx) {
        Ok(l) => l,
        Err(ScaleFromZeroError::HoldLimitExceeded) => {
            shared
                .metrics
                .lock()
                .unwrap()
                .connections_scale_from_zero_cap_rejected += 1;
            let _ = client.write_all(&TLS_ALERT_FATAL_INTERNAL_ERROR);
            let _ = client.shutdown(Shutdown::Both);
            return;
        }
        Err(ScaleFromZeroError::ColdStartTimeout) => {
            shared
                .metrics
                .lock()
                .unwrap()
                .connections_scale_from_zero_timeout += 1;
            let _ = client.write_all(&TLS_ALERT_FATAL_INTERNAL_ERROR);
            let _ = client.shutdown(Shutdown::Both);
            return;
        }
        Err(_) => {
            shared.metrics.lock().unwrap().connections_backend_failed += 1;
            let _ = client.write_all(&TLS_ALERT_FATAL_INTERNAL_ERROR);
            let _ = client.shutdown(Shutdown::Both);
            return;
        }
    };

    // 4. Connect to chosen replica and tag active registry entry with `(service_id, replica_id)`.
    let mut backend =
        match TcpStream::connect_timeout(&lease.addr(), config.backend_connect_timeout) {
            Ok(s) => s,
            Err(_) => {
                shared.metrics.lock().unwrap().connections_backend_failed += 1;
                let _ = client.write_all(&TLS_ALERT_FATAL_INTERNAL_ERROR);
                let _ = client.shutdown(Shutdown::Both);
                return;
            }
        };
    let _ = backend.set_nodelay(true);

    if let Ok(backend_clone) = backend.try_clone() {
        let mut active = shared.active.lock().unwrap();
        if let Some(entry) = active.get_mut(&conn_id) {
            entry.service_id = Some(resolved.service_id.clone());
            entry.replica_id = Some(lease.replica_id());
            entry.backend = Some(backend_clone);
        }
    }
    if shared.force_reset_all.load(Ordering::Acquire) {
        let _ = client.shutdown(Shutdown::Both);
        let _ = backend.shutdown(Shutdown::Both);
        return;
    }
    let _ = client.set_read_timeout(None);

    // 5. Write compliant PROXY protocol v2 binary preamble carrying exact client IP + optional SNI TLV,
    //    then replay the exact buffered ClientHello bytes verbatim.
    let mut proxy_hdr = match ProxyV2Header::proxy(client_addr, local_addr) {
        Ok(h) => h,
        Err(_) => {
            let _ = client.shutdown(Shutdown::Both);
            let _ = backend.shutdown(Shutdown::Both);
            return;
        }
    };
    if config.include_authority_tlv {
        proxy_hdr = proxy_hdr.with_authority(&sni);
    }
    let encoded_hdr = proxy_hdr.encode();
    if backend.write_all(&encoded_hdr).is_err() || backend.write_all(&raw_hello).is_err() {
        shared.metrics.lock().unwrap().connections_backend_failed += 1;
        let _ = client.shutdown(Shutdown::Both);
        let _ = backend.shutdown(Shutdown::Both);
        return;
    }
    shared.metrics.lock().unwrap().connections_routed += 1;

    // 6. Full-duplex verbatim encrypted splice (in-flight lease held until connection closes!).
    splice_streams(client, backend);
    drop(lease);
}

fn splice_streams(mut client: TcpStream, mut backend: TcpStream) {
    let Ok(mut client_r) = client.try_clone() else {
        return;
    };
    let Ok(mut backend_w) = backend.try_clone() else {
        return;
    };

    let c2b = thread::spawn(move || {
        let mut buf = [0u8; 16_384];
        loop {
            match client_r.read(&mut buf) {
                Ok(0) => {
                    let _ = backend_w.shutdown(Shutdown::Write);
                    break;
                }
                Ok(n) => {
                    if backend_w.write_all(&buf[..n]).is_err() {
                        let _ = client_r.shutdown(Shutdown::Both);
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    let _ = backend_w.shutdown(Shutdown::Both);
                    break;
                }
            }
        }
    });

    let mut buf = [0u8; 16_384];
    loop {
        match backend.read(&mut buf) {
            Ok(0) => {
                let _ = client.shutdown(Shutdown::Write);
                break;
            }
            Ok(n) => {
                if client.write_all(&buf[..n]).is_err() {
                    let _ = backend.shutdown(Shutdown::Both);
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                let _ = client.shutdown(Shutdown::Both);
                break;
            }
        }
    }
    let _ = c2b.join();
}

// ===========================================================================
// 5. Departing Proxy Node Drain: Sticky Front-End Balancer (Hazard B:F4.1)
// ===========================================================================

/// Lifecycle state of an edge proxy node behind [`StickyFrontBalancer`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ProxyNodeState {
    Active,
    Draining { deadline: Instant },
    Stopped,
}

/// Front-end descriptor for one proxy node.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProxyNodeInfo {
    pub node_id: String,
    pub addr: SocketAddr,
    pub state: ProxyNodeState,
}

/// 5-tuple TCP flow identity (protocol fixed to TCP) pinned by [`StickyFrontBalancer`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct FlowTuple {
    pub client_addr: SocketAddr,
    pub dst_addr: SocketAddr,
}

impl FlowTuple {
    fn key_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(40);
        out.extend_from_slice(&ip_key_bytes(self.client_addr.ip()));
        out.extend_from_slice(&self.client_addr.port().to_be_bytes());
        out.extend_from_slice(&ip_key_bytes(self.dst_addr.ip()));
        out.extend_from_slice(&self.dst_addr.port().to_be_bytes());
        out
    }
}

/// Stateful sticky front-end balancer implementing two-phase proxy node draining
/// (`Active -> Draining(deadline) -> Stopped`) to resolve Hazard B:F4.1.
///
/// Consistent hashing alone cannot drain a proxy node because removing a node from the
/// ring immediately reroutes existing long-lived TCP/WebSocket/SSE/gRPC flows to another
/// proxy node that has no TCP/TLS state for them. `StickyFrontBalancer` combines consistent
/// hashing for **new** flows with a stateful sticky flow table keeping **existing** flows
/// pinned to their departing proxy node until they close or the drain deadline expires.
pub struct StickyFrontBalancer {
    nodes: HashMap<String, ProxyNodeInfo>,
    flow_table: HashMap<FlowTuple, String>,
    vnodes_per_node: u32,
}

impl StickyFrontBalancer {
    pub fn new(nodes: Vec<(String, SocketAddr)>, vnodes_per_node: u32) -> Self {
        let mut map = HashMap::new();
        for (node_id, addr) in nodes {
            map.insert(
                node_id.clone(),
                ProxyNodeInfo {
                    node_id,
                    addr,
                    state: ProxyNodeState::Active,
                },
            );
        }
        Self {
            nodes: map,
            flow_table: HashMap::new(),
            vnodes_per_node: vnodes_per_node.max(1),
        }
    }

    pub fn node_state(&self, node_id: &str) -> Option<ProxyNodeState> {
        self.nodes.get(node_id).map(|n| n.state)
    }

    pub fn pinned_flow_count(&self, node_id: &str) -> usize {
        self.flow_table
            .values()
            .filter(|id| id.as_str() == node_id)
            .count()
    }

    /// Transition `node_id` from `Active` to `Draining { deadline }`.
    /// Immediately withdraws it from new placements while keeping existing sticky flows pinned.
    pub fn begin_node_drain(&mut self, node_id: &str, deadline: Instant) -> bool {
        let pinned = self.pinned_flow_count(node_id);
        let Some(node) = self.nodes.get_mut(node_id) else {
            return false;
        };
        if node.state == ProxyNodeState::Active {
            node.state = if pinned == 0 {
                ProxyNodeState::Stopped
            } else {
                ProxyNodeState::Draining { deadline }
            };
            true
        } else {
            false
        }
    }

    /// Route `flow` using the sticky flow table + consistent hashing over `Active` nodes.
    pub fn route_flow(&mut self, flow: FlowTuple, now: Instant) -> Option<ProxyNodeInfo> {
        if let Some(pinned_id) = self.flow_table.get(&flow).cloned()
            && let Some(node) = self.nodes.get(&pinned_id)
        {
            match node.state {
                ProxyNodeState::Active => return Some(node.clone()),
                ProxyNodeState::Draining { deadline } if now < deadline => {
                    return Some(node.clone());
                }
                _ => {
                    self.flow_table.remove(&flow);
                }
            }
        }

        let chosen = self.stateless_consistent_hash_route(flow)?;
        self.flow_table.insert(flow, chosen.node_id.clone());
        Some(chosen)
    }

    /// Naive stateless consistent-hash routing across currently `Active` nodes ONLY
    /// (demonstrates Hazard B:F4.1: withdrawing a node reroutes existing flows immediately).
    pub fn stateless_consistent_hash_route(&self, flow: FlowTuple) -> Option<ProxyNodeInfo> {
        let mut active_nodes: Vec<&ProxyNodeInfo> = self
            .nodes
            .values()
            .filter(|n| n.state == ProxyNodeState::Active)
            .collect();
        if active_nodes.is_empty() {
            return None;
        }
        active_nodes.sort_by(|a, b| a.node_id.cmp(&b.node_id));

        let mut ring: Vec<(u64, usize)> =
            Vec::with_capacity(active_nodes.len() * (self.vnodes_per_node as usize));
        for (idx, n) in active_nodes.iter().enumerate() {
            for v in 0..self.vnodes_per_node {
                let mut key = Vec::with_capacity(n.node_id.len() + 8);
                key.extend_from_slice(n.node_id.as_bytes());
                key.push(b'#');
                key.extend_from_slice(&v.to_le_bytes());
                let digest = sha256(&key);
                let pt = u64::from_le_bytes(digest[0..8].try_into().unwrap());
                ring.push((pt, idx));
            }
        }
        ring.sort_unstable_by_key(|&(pt, _)| pt);

        let fdigest = sha256(&flow.key_bytes());
        let target = u64::from_le_bytes(fdigest[0..8].try_into().unwrap());
        let pos = match ring.binary_search_by_key(&target, |&(pt, _)| pt) {
            Ok(i) | Err(i) => i % ring.len(),
        };
        Some(active_nodes[ring[pos].1].clone())
    }

    /// Mark an active flow closed; if its draining node now has 0 pinned flows, transition to `Stopped`.
    pub fn close_flow(&mut self, flow: &FlowTuple) {
        if let Some(node_id) = self.flow_table.remove(flow)
            && self.pinned_flow_count(&node_id) == 0
            && let Some(node) = self.nodes.get_mut(&node_id)
            && matches!(node.state, ProxyNodeState::Draining { .. })
        {
            node.state = ProxyNodeState::Stopped;
        }
    }

    /// Expire any flows pinned to draining nodes whose deadline has passed, transitioning those
    /// nodes to `Stopped`. Returns the number of expired flows.
    pub fn reap_expired_drains(&mut self, now: Instant) -> usize {
        let expired_nodes: HashSet<String> = self
            .nodes
            .values()
            .filter_map(|n| match n.state {
                ProxyNodeState::Draining { deadline } if now >= deadline => Some(n.node_id.clone()),
                _ => None,
            })
            .collect();
        if expired_nodes.is_empty() {
            return 0;
        }
        let before = self.flow_table.len();
        self.flow_table
            .retain(|_, node_id| !expired_nodes.contains(node_id));
        let removed = before - self.flow_table.len();
        for id in expired_nodes {
            if let Some(n) = self.nodes.get_mut(&id) {
                n.state = ProxyNodeState::Stopped;
            }
        }
        removed
    }
}

/// Live TCP front-end balancer backed by [`StickyFrontBalancer`] for end-to-end draining tests.
pub struct StickyTcpFrontBalancer {
    listen_addr: SocketAddr,
    balancer: Arc<Mutex<StickyFrontBalancer>>,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl StickyTcpFrontBalancer {
    pub fn start(listen_addr: SocketAddr, nodes: Vec<(String, SocketAddr)>) -> io::Result<Self> {
        let listener = TcpListener::bind(listen_addr)?;
        let actual_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let balancer = Arc::new(Mutex::new(StickyFrontBalancer::new(nodes, 64)));
        let stop = Arc::new(AtomicBool::new(false));
        let bal_bg = Arc::clone(&balancer);
        let stop_bg = Arc::clone(&stop);

        let accept_thread = thread::Builder::new()
            .name("rvisor-sticky-front".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((client, client_addr)) => {
                            let flow = FlowTuple {
                                client_addr,
                                dst_addr: actual_addr,
                            };
                            let target = {
                                let mut b = bal_bg.lock().unwrap();
                                b.route_flow(flow, Instant::now())
                            };
                            let Some(node) = target else {
                                let _ = client.shutdown(Shutdown::Both);
                                continue;
                            };
                            let bal_c = Arc::clone(&bal_bg);
                            let _ = thread::Builder::new()
                                .name("rvisor-sticky-flow".into())
                                .spawn(move || {
                                    if let Ok(backend) = TcpStream::connect_timeout(
                                        &node.addr,
                                        Duration::from_secs(2),
                                    ) {
                                        let _ = client.set_nodelay(true);
                                        let _ = backend.set_nodelay(true);
                                        splice_streams(client, backend);
                                    } else {
                                        let _ = client.shutdown(Shutdown::Both);
                                    }
                                    bal_c.lock().unwrap().close_flow(&flow);
                                });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => break,
                    }
                }
            })?;

        Ok(Self {
            listen_addr: actual_addr,
            balancer,
            stop,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub fn begin_node_drain(&self, node_id: &str, deadline: Instant) -> bool {
        self.balancer
            .lock()
            .unwrap()
            .begin_node_drain(node_id, deadline)
    }

    pub fn node_state(&self, node_id: &str) -> Option<ProxyNodeState> {
        self.balancer.lock().unwrap().node_state(node_id)
    }

    pub fn pinned_flow_count(&self, node_id: &str) -> usize {
        self.balancer.lock().unwrap().pinned_flow_count(node_id)
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for StickyTcpFrontBalancer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ===========================================================================
// 6. Client Address Preservation (L7 Headers & Per-Service Tenant Router)
// ===========================================================================

/// Configuration for L7 client-IP forwarding headers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClientIpForwardingConfig {
    /// When `false` (default at internet edge), strips untrusted client-supplied
    /// `X-Forwarded-For` and `Forwarded` headers to prevent IP spoofing.
    pub trust_existing_xff: bool,
    /// Emit RFC 7239 `Forwarded: for=...;proto=...` in addition to `X-Forwarded-For`.
    pub emit_forwarded: bool,
    /// Also prepend a PROXY protocol v2 binary preamble on the upstream TCP connection.
    pub emit_proxy_v2: bool,
}

impl Default for ClientIpForwardingConfig {
    fn default() -> Self {
        Self {
            trust_existing_xff: false,
            emit_forwarded: true,
            emit_proxy_v2: false,
        }
    }
}

/// Format an IP address as an RFC 7239 §6 `for=` node identifier
/// (`for=203.0.113.7` for IPv4, `for="[2001:db8::1]"` for IPv6).
pub fn format_rfc7239_for(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => format!("for={v4}"),
        IpAddr::V6(v6) => format!("for=\"[{v6}]\""),
    }
}

/// Rewrite HTTP headers to preserve the real external `client_ip` via `X-Forwarded-For`
/// and optional RFC 7239 `Forwarded`, stripping spoofed incoming headers when
/// `config.trust_existing_xff == false`.
pub fn inject_client_ip_headers(
    incoming_headers: &[(String, String)],
    client_ip: IpAddr,
    proto: &str,
    host: Option<&str>,
    config: &ClientIpForwardingConfig,
) -> Vec<(String, String)> {
    let mut existing_xff: Vec<String> = Vec::new();
    let mut existing_fwd: Vec<String> = Vec::new();
    let mut out: Vec<(String, String)> = Vec::with_capacity(incoming_headers.len() + 2);

    for (name, val) in incoming_headers {
        if name.eq_ignore_ascii_case("x-forwarded-for") {
            if config.trust_existing_xff && !val.trim().is_empty() {
                existing_xff.push(val.trim().to_owned());
            }
            continue;
        }
        if name.eq_ignore_ascii_case("forwarded") {
            if config.trust_existing_xff && !val.trim().is_empty() {
                existing_fwd.push(val.trim().to_owned());
            }
            continue;
        }
        out.push((name.clone(), val.clone()));
    }

    let ip_str = client_ip.to_string();
    let xff_val = if existing_xff.is_empty() {
        ip_str
    } else {
        format!("{}, {ip_str}", existing_xff.join(", "))
    };
    out.push(("X-Forwarded-For".to_owned(), xff_val));

    if config.emit_forwarded {
        let mut elem = format!("{};proto={proto}", format_rfc7239_for(client_ip));
        if let Some(h) = host
            && !h.is_empty()
        {
            elem.push_str(&format!(";host={h}"));
        }
        let fwd_val = if existing_fwd.is_empty() {
            elem
        } else {
            format!("{}, {elem}", existing_fwd.join(", "))
        };
        out.push(("Forwarded".to_owned(), fwd_val));
    }

    out
}

/// Forwarding mode for [`PerServiceTenantRouter`] (Candidate (c) tenant-boundary router).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TenantRouterMode {
    /// Decodes PROXY v2 from the shared pass-through proxy and re-emits PROXY v2 carrying
    /// the original external client IP:port to the chosen replica (zero IP loss across 2 hops).
    ChainedProxyV2,
    /// Decodes PROXY v2 from the shared pass-through proxy, reads HTTP/1.1 request headers,
    /// balances using the pool's L7 policy (`Header`/`Cookie`/`LeastInFlight`/etc.), injects
    /// `X-Forwarded-For` + `Forwarded` (and optional upstream PROXY v2), and forwards to replica.
    HttpL7(ClientIpForwardingConfig),
}

/// First-party per-service router sitting inside the tenant's boundary behind [`ProxyTierServer`]
/// (Candidate (c) architecture).
///
/// Decodes the incoming PROXY protocol v2 preamble written by the shared pass-through proxy
/// so the **original external client address** (never the shared proxy's loopback/internal IP)
/// reaches the service's replicas across both hops.
pub struct PerServiceTenantRouter {
    listen_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl PerServiceTenantRouter {
    pub fn start(
        listen_addr: SocketAddr,
        pool: Arc<ServicePool>,
        mode: TenantRouterMode,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(listen_addr)?;
        let actual_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let accept_thread = thread::Builder::new()
            .name("rvisor-tenant-router".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _peer)) => {
                            let p = Arc::clone(&pool);
                            let m = mode.clone();
                            let _ = thread::Builder::new()
                                .name("rvisor-tenant-router-conn".into())
                                .spawn(move || {
                                    handle_tenant_router_conn(stream, actual_addr, p, m);
                                });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => break,
                    }
                }
            })?;

        Ok(Self {
            listen_addr: actual_addr,
            stop,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for PerServiceTenantRouter {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn handle_tenant_router_conn(
    mut incoming: TcpStream,
    router_addr: SocketAddr,
    pool: Arc<ServicePool>,
    mode: TenantRouterMode,
) {
    let _ = incoming.set_nodelay(true);
    let _ = incoming.set_read_timeout(Some(Duration::from_secs(3)));

    // 1. Decode PROXY v2 preamble from the shared pass-through proxy to recover original client IP.
    let Ok(in_hdr) = ProxyV2Header::read_from(&mut incoming) else {
        let _ = incoming.shutdown(Shutdown::Both);
        return;
    };
    let original_client = in_hdr.src_addr.unwrap_or(router_addr);
    let original_dst = in_hdr.dst_addr.unwrap_or(router_addr);
    let authority = in_hdr.authority().map(str::to_owned);

    match mode {
        TenantRouterMode::ChainedProxyV2 => {
            let ctx = RequestContext::from_client_addr(original_client);
            let Some(lease) = pool.acquire_replica(&ctx) else {
                let _ = incoming.shutdown(Shutdown::Both);
                return;
            };
            let Ok(mut backend) = TcpStream::connect_timeout(&lease.addr(), Duration::from_secs(3))
            else {
                let _ = incoming.shutdown(Shutdown::Both);
                return;
            };
            let _ = backend.set_nodelay(true);
            let _ = incoming.set_read_timeout(None);

            // Re-emit PROXY v2 carrying the ORIGINAL external client address (never the proxy IP!).
            let Ok(mut out_hdr) = ProxyV2Header::proxy(original_client, original_dst) else {
                let _ = incoming.shutdown(Shutdown::Both);
                let _ = backend.shutdown(Shutdown::Both);
                return;
            };
            if let Some(ref auth) = authority {
                out_hdr = out_hdr.with_authority(auth);
            }
            if backend.write_all(&out_hdr.encode()).is_err() {
                let _ = incoming.shutdown(Shutdown::Both);
                let _ = backend.shutdown(Shutdown::Both);
                return;
            }
            splice_streams(incoming, backend);
            drop(lease);
        }
        TenantRouterMode::HttpL7(fwd_cfg) => {
            let mut raw = Vec::with_capacity(2048);
            let mut buf = [0u8; 4096];
            let header_end = loop {
                match incoming.read(&mut buf) {
                    Ok(0) => return,
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos;
                        }
                        if raw.len() > 64 * 1024 {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            };

            let header_text = String::from_utf8_lossy(&raw[..header_end]);
            let mut lines = header_text.split("\r\n");
            let Some(request_line) = lines.next() else {
                return;
            };
            let mut parsed_headers = Vec::new();
            let mut host_hdr: Option<String> = None;
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim().to_owned();
                    let val = v.trim().to_owned();
                    if key.eq_ignore_ascii_case("host") {
                        host_hdr = Some(val.clone());
                    }
                    parsed_headers.push((key, val));
                }
            }

            let mut ctx = RequestContext::from_client_addr(original_client);
            ctx.headers = parsed_headers.clone();
            let Some(lease) = pool.acquire_replica(&ctx) else {
                let resp = format_http_503_retry_after(1, "no healthy replicas");
                let _ = incoming.write_all(&resp);
                let _ = incoming.shutdown(Shutdown::Both);
                return;
            };

            let Ok(mut backend) = TcpStream::connect_timeout(&lease.addr(), Duration::from_secs(3))
            else {
                let resp = format_http_503_retry_after(1, "upstream connect failed");
                let _ = incoming.write_all(&resp);
                let _ = incoming.shutdown(Shutdown::Both);
                return;
            };
            let _ = backend.set_nodelay(true);
            let _ = incoming.set_read_timeout(None);

            if fwd_cfg.emit_proxy_v2
                && let Ok(mut out_hdr) = ProxyV2Header::proxy(original_client, original_dst)
            {
                if let Some(ref auth) = authority {
                    out_hdr = out_hdr.with_authority(auth);
                }
                if backend.write_all(&out_hdr.encode()).is_err() {
                    return;
                }
            }

            let rewritten = inject_client_ip_headers(
                &parsed_headers,
                original_client.ip(),
                "https",
                host_hdr.as_deref().or(authority.as_deref()),
                &fwd_cfg,
            );
            let mut out_req = Vec::with_capacity(raw.len() + 128);
            out_req.extend_from_slice(request_line.as_bytes());
            out_req.extend_from_slice(b"\r\n");
            for (k, v) in rewritten {
                out_req.extend_from_slice(k.as_bytes());
                out_req.extend_from_slice(b": ");
                out_req.extend_from_slice(v.as_bytes());
                out_req.extend_from_slice(b"\r\n");
            }
            out_req.extend_from_slice(b"\r\n");
            out_req.extend_from_slice(&raw[header_end + 4..]);

            if backend.write_all(&out_req).is_err() {
                let _ = incoming.shutdown(Shutdown::Both);
                let _ = backend.shutdown(Shutdown::Both);
                return;
            }
            splice_streams(incoming, backend);
            drop(lease);
        }
    }
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_derivation_and_wildcard_domain_isolation() {
        let cfg = DomainConfig::new("rvisorapps.dev", "api.rvisor.dev", "console.rvisor.dev")
            .expect("valid separate domains");

        // Reject overlapping domains.
        assert!(
            DomainConfig::new("apps.api.rvisor.dev", "api.rvisor.dev", "c.rvisor.dev").is_err()
        );
        assert!(DomainConfig::new("rvisor.dev", "api.rvisor.dev", "console.rvisor.dev").is_err());

        // Short canonical label (`tenant--app--member`, unified with `service_domains`).
        let short = cfg
            .wildcard_hostname_for(Some("infer"), "chat", "acme")
            .unwrap();
        assert_eq!(short, "acme--chat--infer.rvisorapps.dev");
        assert_eq!(
            derive_service_label(Some("infer"), "chat", "acme").unwrap(),
            format_service_label(&ServiceUrlSpec::new("acme", None, "chat", "infer")).unwrap(),
        );
        let short_no_member = cfg.wildcard_hostname_for(None, "chat", "acme").unwrap();
        assert_eq!(short_no_member, "acme--chat.rvisorapps.dev");

        // > 63 byte label deterministically truncated + hashed, matching `service_domains`.
        let long_a = derive_service_label(
            Some("very-long-inference-middleware-member-name"),
            "production-chat-application",
            "enterprise-tenant-organization-alpha",
        )
        .unwrap();
        let long_b = derive_service_label(
            Some("very-long-inference-middleware-member-name"),
            "production-chat-application",
            "enterprise-tenant-organization-beta",
        )
        .unwrap();
        assert!(long_a.len() <= 63 && is_valid_dns_label(&long_a));
        assert!(long_b.len() <= 63 && is_valid_dns_label(&long_b));
        assert_ne!(long_a, long_b);
        assert_eq!(
            long_a,
            format_service_label(&ServiceUrlSpec::new(
                "enterprise-tenant-organization-alpha",
                None,
                "production-chat-application",
                "very-long-inference-middleware-member-name",
            ))
            .unwrap(),
        );
        assert_eq!(
            long_b,
            format_service_label(&ServiceUrlSpec::new(
                "enterprise-tenant-organization-beta",
                None,
                "production-chat-application",
                "very-long-inference-middleware-member-name",
            ))
            .unwrap(),
        );
        assert_eq!(
            long_a,
            derive_service_label(
                Some("very-long-inference-middleware-member-name"),
                "production-chat-application",
                "enterprise-tenant-organization-alpha",
            )
            .unwrap()
        );

        // `member: None` > 63 bytes uses the same truncation/hash rules cleanly.
        let long_no_member_a = derive_service_label(
            None,
            "production-chat-application-service-alpha",
            "enterprise-tenant-organization-alpha",
        )
        .unwrap();
        let long_no_member_b = derive_service_label(
            None,
            "production-chat-application-service-beta",
            "enterprise-tenant-organization-alpha",
        )
        .unwrap();
        assert!(long_no_member_a.len() <= 63 && is_valid_dns_label(&long_no_member_a));
        assert!(long_no_member_b.len() <= 63 && is_valid_dns_label(&long_no_member_b));
        assert_ne!(long_no_member_a, long_no_member_b);

        // Multi-label under wildcard rejected.
        assert!(matches!(
            cfg.validate_wildcard_hostname("a.b.rvisorapps.dev"),
            Err(DomainError::MultiLabelNotCoveredByWildcard(_))
        ));
        // Platform API / console rejected.
        assert!(matches!(
            cfg.validate_wildcard_hostname("api.rvisor.dev"),
            Err(DomainError::ReservedPlatformDomain(_))
        ));
        assert!(matches!(
            cfg.validate_wildcard_hostname("sub.console.rvisor.dev"),
            Err(DomainError::ReservedPlatformDomain(_))
        ));
    }

    #[test]
    fn rfc7239_and_anti_spoofing_headers() {
        let incoming = vec![
            ("Host".into(), "app.example.com".into()),
            ("X-Forwarded-For".into(), "1.2.3.4".into()),
            ("Forwarded".into(), "for=1.2.3.4".into()),
        ];

        // Edge anti-spoofing mode strips untrusted headers.
        let stripped = inject_client_ip_headers(
            &incoming,
            "2001:db8::42".parse().unwrap(),
            "https",
            Some("app.example.com"),
            &ClientIpForwardingConfig::default(),
        );
        assert!(
            stripped
                .iter()
                .any(|(k, v)| k == "X-Forwarded-For" && v == "2001:db8::42")
        );
        assert!(stripped.iter().any(|(k, v)| {
            k == "Forwarded" && v == "for=\"[2001:db8::42]\";proto=https;host=app.example.com"
        }));

        // Trusted chain appends.
        let chained = inject_client_ip_headers(
            &incoming,
            "198.51.100.9".parse().unwrap(),
            "https",
            None,
            &ClientIpForwardingConfig {
                trust_existing_xff: true,
                emit_forwarded: true,
                emit_proxy_v2: false,
            },
        );
        assert!(
            chained
                .iter()
                .any(|(k, v)| k == "X-Forwarded-For" && v == "1.2.3.4, 198.51.100.9")
        );
        assert!(
            chained
                .iter()
                .any(|(k, v)| k == "Forwarded" && v == "for=1.2.3.4, for=198.51.100.9;proto=https")
        );
    }

    struct RecordingWakeup {
        demands: Mutex<Vec<WakeDemand>>,
        fail_after_first: bool,
    }

    impl RecordingWakeup {
        fn new(fail_after_first: bool) -> Self {
            Self {
                demands: Mutex::new(Vec::new()),
                fail_after_first,
            }
        }

        fn recorded_queued(&self) -> Vec<usize> {
            self.demands
                .lock()
                .unwrap()
                .iter()
                .map(|d| d.queued)
                .collect()
        }
    }

    impl ReplicaWakeup for RecordingWakeup {
        fn ensure_replica(&self, _service_id: &str, demand: WakeDemand) -> Result<(), WakeupError> {
            self.demands.lock().unwrap().push(demand);
            if self.fail_after_first && demand.queued > 1 {
                return Err(WakeupError("demand update failed".into()));
            }
            Ok(())
        }
    }

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) {
        let deadline = Instant::now() + timeout;
        while !pred() {
            assert!(Instant::now() < deadline, "timed out waiting for condition");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn scale_from_zero_wakes_again_after_a_satisfied_wake_leaves_holds() {
        let pool = Arc::new(ServicePool::new(
            "svc-rewake".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let wakeup = Arc::new(RecordingWakeup::new(false));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));
        let hold = |n: usize, expected_calls: usize| {
            let pool_bg = Arc::clone(&pool);
            let coord_bg = Arc::clone(&coord);
            let h = thread::spawn(move || {
                let ctx = RequestContext::from_client_addr("127.0.0.1:40010".parse().unwrap());
                coord_bg.acquire_or_hold(&pool_bg, 64, &ctx)
            });
            wait_until(Duration::from_secs(10), || {
                coord.hold_stats().global_held_conns == n
                    && wakeup.recorded_queued().len() == expected_calls
            });
            h
        };

        let mut handles = vec![hold(1, 1), hold(2, 2)];
        assert_eq!(wakeup.recorded_queued(), vec![1, 2]);

        // The wake is reported satisfied, yet no replica can take the holds.
        coord.notify_replica_ready("svc-rewake");
        handles.push(hold(3, 3));
        assert_eq!(wakeup.recorded_queued(), vec![1, 2, 3]);

        pool.add_replica(JobId::new(1, 1), "127.0.0.1:41010".parse().unwrap());
        coord.notify_replica_ready("svc-rewake");
        for h in handles {
            assert!(h.join().unwrap().is_ok());
        }
        assert_eq!(coord.hold_stats(), HoldStats::default());
    }

    #[test]
    fn scale_from_zero_doubling_rule_sync() {
        let cold_start_timeout = Duration::from_secs(10);
        let pool = Arc::new(ServicePool::new(
            "svc-sync-doubling".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let wakeup = Arc::new(RecordingWakeup::new(false));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout,
                max_held_connections_per_service: 32,
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));

        let mut handles = Vec::new();
        let mut expected_calls = 0usize;
        for expected_held in 1usize..=8 {
            if expected_held.is_power_of_two() {
                expected_calls += 1;
            }
            let pool_bg = Arc::clone(&pool);
            let coord_bg = Arc::clone(&coord);
            handles.push(thread::spawn(move || {
                let ctx = RequestContext::from_client_addr("127.0.0.1:40000".parse().unwrap());
                coord_bg.acquire_or_hold(&pool_bg, 64, &ctx)
            }));
            wait_until(Duration::from_secs(10), || {
                coord.hold_stats().global_held_conns == expected_held
                    && wakeup.recorded_queued().len() == expected_calls
            });
        }

        {
            let recorded = wakeup.demands.lock().unwrap();
            let depths: Vec<usize> = recorded.iter().map(|d| d.queued).collect();
            assert_eq!(depths, vec![1, 2, 4, 8]);
            assert!(recorded.iter().all(|d| d.wait == cold_start_timeout));
        }

        let rep = JobId::new(1, 1);
        let addr: SocketAddr = "127.0.0.1:41001".parse().unwrap();
        pool.add_replica(rep, addr);
        coord.notify_replica_ready("svc-sync-doubling");
        for h in handles {
            assert!(h.join().unwrap().is_ok());
        }
        assert_eq!(coord.hold_stats(), HoldStats::default());

        // Second episode after draining to zero starts fresh at queued == 1.
        pool.remove_replica(rep);
        let pool2 = Arc::clone(&pool);
        let coord2 = Arc::clone(&coord);
        let h = thread::spawn(move || {
            let ctx = RequestContext::from_client_addr("127.0.0.1:40001".parse().unwrap());
            coord2.acquire_or_hold(&pool2, 64, &ctx)
        });
        wait_until(Duration::from_secs(10), || {
            coord.hold_stats().global_held_conns == 1 && wakeup.recorded_queued().len() == 5
        });
        assert_eq!(wakeup.recorded_queued(), vec![1, 2, 4, 8, 1]);
        pool.add_replica(rep, addr);
        coord.notify_replica_ready("svc-sync-doubling");
        assert!(h.join().unwrap().is_ok());
        assert_eq!(coord.hold_stats(), HoldStats::default());

        // Demand-update failures on sync path must not fail held waiters.
        let pool_err = Arc::new(ServicePool::new(
            "svc-sync-err".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let failing = Arc::new(RecordingWakeup::new(true));
        let coord_err = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout,
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&failing) as Arc<dyn ReplicaWakeup>,
        ));
        let mut err_handles = Vec::new();
        let mut expected_err_calls = 0usize;
        for expected_held in 1usize..=4 {
            if expected_held.is_power_of_two() {
                expected_err_calls += 1;
            }
            let pool_bg = Arc::clone(&pool_err);
            let coord_bg = Arc::clone(&coord_err);
            err_handles.push(thread::spawn(move || {
                let ctx = RequestContext::from_client_addr("127.0.0.1:40002".parse().unwrap());
                coord_bg.acquire_or_hold(&pool_bg, 64, &ctx)
            }));
            wait_until(Duration::from_secs(10), || {
                coord_err.hold_stats().global_held_conns == expected_held
                    && failing.recorded_queued().len() == expected_err_calls
            });
        }
        wait_until(Duration::from_secs(10), || {
            coord_err.demand_update_failures() == 2
        });
        assert_eq!(failing.recorded_queued(), vec![1, 2, 4]);
        assert_eq!(coord_err.demand_update_failures(), 2);
        assert_eq!(coord_err.hold_stats().global_held_conns, 4);
        pool_err.add_replica(rep, addr);
        coord_err.notify_replica_ready("svc-sync-err");
        for h in err_handles {
            assert!(h.join().unwrap().is_ok());
        }
    }

    #[test]
    fn scale_from_zero_doubling_rule_async() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test tokio runtime");

        rt.block_on(async {
            let cold_start_timeout = Duration::from_secs(10);
            let pool = Arc::new(ServicePool::new(
                "svc-async-doubling".into(),
                1,
                1,
                BalancingPolicy::LeastInFlight,
                true,
            ));
            let wakeup = Arc::new(RecordingWakeup::new(false));
            let coord = Arc::new(ScaleFromZeroCoordinator::new(
                ScaleFromZeroConfig {
                    cold_start_timeout,
                    max_held_connections_per_service: 32,
                    ..ScaleFromZeroConfig::default()
                },
                Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
            ));

            let mut tasks = Vec::new();
            for expected_held in 1..=16 {
                let pool_bg = Arc::clone(&pool);
                let coord_bg = Arc::clone(&coord);
                tasks.push(tokio::spawn(async move {
                    let ctx = RequestContext::from_client_addr("127.0.0.1:40010".parse().unwrap());
                    coord_bg
                        .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                        .await
                }));
                let deadline = Instant::now() + Duration::from_secs(10);
                while coord.hold_stats().global_held_conns < expected_held {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for hold {expected_held}"
                    );
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }

            let deadline = Instant::now() + Duration::from_secs(10);
            while wakeup.demands.lock().unwrap().len() < 5 {
                assert!(Instant::now() < deadline, "timed out waiting for 5 wakeups");
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            {
                let recorded = wakeup.demands.lock().unwrap();
                let mut depths: Vec<usize> = recorded.iter().map(|d| d.queued).collect();
                depths.sort_unstable();
                assert_eq!(depths, vec![1, 2, 4, 8, 16]);
                assert!(recorded.iter().all(|d| d.wait == cold_start_timeout));
            }

            let rep = JobId::new(1, 2);
            let addr: SocketAddr = "127.0.0.1:41002".parse().unwrap();
            pool.add_replica(rep, addr);
            coord.notify_replica_ready("svc-async-doubling");
            for t in tasks {
                assert!(t.await.unwrap().is_ok());
            }
            assert_eq!(coord.hold_stats(), HoldStats::default());

            // Fresh episode starts at queued == 1.
            pool.remove_replica(rep);
            let pool2 = Arc::clone(&pool);
            let coord2 = Arc::clone(&coord);
            let t = tokio::spawn(async move {
                let ctx = RequestContext::from_client_addr("127.0.0.1:40011".parse().unwrap());
                coord2
                    .acquire_or_hold_async(&pool2, 64, &ctx, None, None)
                    .await
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            while wakeup.demands.lock().unwrap().len() < 6 {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for episode 2 wake"
                );
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            assert_eq!(wakeup.demands.lock().unwrap()[5].queued, 1);
            pool.add_replica(rep, addr);
            coord.notify_replica_ready("svc-async-doubling");
            assert!(t.await.unwrap().is_ok());

            // Demand-update failure on async path must not fail held waiters.
            let pool_err = Arc::new(ServicePool::new(
                "svc-async-err".into(),
                1,
                1,
                BalancingPolicy::LeastInFlight,
                true,
            ));
            let failing = Arc::new(RecordingWakeup::new(true));
            let coord_err = Arc::new(ScaleFromZeroCoordinator::new(
                ScaleFromZeroConfig {
                    cold_start_timeout,
                    ..ScaleFromZeroConfig::default()
                },
                Arc::clone(&failing) as Arc<dyn ReplicaWakeup>,
            ));
            let mut err_tasks = Vec::new();
            for expected_held in 1..=4 {
                let pool_bg = Arc::clone(&pool_err);
                let coord_bg = Arc::clone(&coord_err);
                err_tasks.push(tokio::spawn(async move {
                    let ctx = RequestContext::from_client_addr("127.0.0.1:40012".parse().unwrap());
                    coord_bg
                        .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                        .await
                }));
                let deadline = Instant::now() + Duration::from_secs(10);
                while coord_err.hold_stats().global_held_conns < expected_held {
                    assert!(Instant::now() < deadline, "timed out waiting for err hold");
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            while coord_err.demand_update_failures() < 2 {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for 2 demand update failures"
                );
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            assert_eq!(coord_err.hold_stats().global_held_conns, 4);
            pool_err.add_replica(rep, addr);
            coord_err.notify_replica_ready("svc-async-err");
            for t in err_tasks {
                assert!(t.await.unwrap().is_ok());
            }
        });
    }

    struct GatedWakeupState {
        calls: Vec<(String, WakeDemand)>,
        decisions: Vec<Option<Result<(), WakeupError>>>,
        exited: Vec<bool>,
        closed: bool,
    }

    struct GatedWakeup {
        state: Mutex<GatedWakeupState>,
        cv: Condvar,
    }

    impl GatedWakeup {
        fn new() -> Self {
            Self {
                state: Mutex::new(GatedWakeupState {
                    calls: Vec::new(),
                    decisions: Vec::new(),
                    exited: Vec::new(),
                    closed: false,
                }),
                cv: Condvar::new(),
            }
        }

        fn wait_entered(
            &self,
            expected_count: usize,
            timeout: Duration,
        ) -> Vec<(String, WakeDemand)> {
            let deadline = Instant::now() + timeout;
            let mut st = self.state.lock().unwrap();
            while st.calls.len() < expected_count {
                let now = Instant::now();
                assert!(
                    now < deadline,
                    "timed out waiting for {expected_count} wake calls (got {:?})",
                    st.calls
                );
                let (next, _) = self
                    .cv
                    .wait_timeout(st, deadline.saturating_duration_since(now))
                    .unwrap();
                st = next;
            }
            st.calls.clone()
        }

        fn release(&self, call_idx: usize, result: Result<(), WakeupError>) {
            let mut st = self.state.lock().unwrap();
            assert!(call_idx < st.decisions.len(), "call {call_idx} not entered");
            st.decisions[call_idx] = Some(result);
            self.cv.notify_all();
        }

        fn wait_exited(&self, call_idx: usize, timeout: Duration) {
            let deadline = Instant::now() + timeout;
            let mut st = self.state.lock().unwrap();
            while !st.exited.get(call_idx).copied().unwrap_or(false) {
                let now = Instant::now();
                assert!(
                    now < deadline,
                    "timed out waiting for wake call {call_idx} to exit"
                );
                let (next, _) = self
                    .cv
                    .wait_timeout(st, deadline.saturating_duration_since(now))
                    .unwrap();
                st = next;
            }
        }

        fn calls(&self) -> Vec<(String, WakeDemand)> {
            self.state.lock().unwrap().calls.clone()
        }

        fn close(&self) {
            let mut st = self.state.lock().unwrap();
            st.closed = true;
            self.cv.notify_all();
        }
    }

    struct CloseGatedWakeupGuard(Arc<GatedWakeup>);

    impl Drop for CloseGatedWakeupGuard {
        fn drop(&mut self) {
            self.0.close();
        }
    }

    impl ReplicaWakeup for GatedWakeup {
        fn ensure_replica(&self, service_id: &str, demand: WakeDemand) -> Result<(), WakeupError> {
            let mut st = self.state.lock().unwrap();
            let idx = st.calls.len();
            st.calls.push((service_id.to_owned(), demand));
            st.decisions.push(None);
            st.exited.push(false);
            self.cv.notify_all();

            let result = loop {
                if let Some(res) = st.decisions[idx].take() {
                    break res;
                }
                if st.closed {
                    break Ok(());
                }
                st = self.cv.wait(st).unwrap();
            };
            st.exited[idx] = true;
            self.cv.notify_all();
            result
        }
    }

    #[test]
    fn scale_from_zero_late_failure_from_old_episode_does_not_fail_new_episode() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test tokio runtime");

        rt.block_on(async {
            let pool = Arc::new(ServicePool::new(
                "svc-late-fail".into(),
                1,
                1,
                BalancingPolicy::LeastInFlight,
                true,
            ));
            let wakeup = Arc::new(GatedWakeup::new());
            let _close = CloseGatedWakeupGuard(Arc::clone(&wakeup));
            let coord = Arc::new(ScaleFromZeroCoordinator::new(
                ScaleFromZeroConfig {
                    cold_start_timeout: Duration::from_secs(10),
                    ..ScaleFromZeroConfig::default()
                },
                Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
            ));

            // Episode 1 starts and blocks inside its Initial wake hook (call 0).
            let ep1 = {
                let pool_bg = Arc::clone(&pool);
                let coord_bg = Arc::clone(&coord);
                tokio::spawn(async move {
                    let ctx = RequestContext::from_client_addr("127.0.0.1:40100".parse().unwrap());
                    coord_bg
                        .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                        .await
                })
            };
            wakeup.wait_entered(1, Duration::from_secs(10));
            wait_until(Duration::from_secs(10), || {
                coord.hold_stats().global_held_conns == 1
            });

            // End episode 1 while its Initial wake hook is still in flight.
            ep1.abort();
            let _ = ep1.await;
            wait_until(Duration::from_secs(10), || {
                coord.hold_stats() == HoldStats::default()
            });

            // Episode 2 starts with its own Initial wake (call 1) plus a second held waiter.
            let ep2_a = {
                let pool_bg = Arc::clone(&pool);
                let coord_bg = Arc::clone(&coord);
                tokio::spawn(async move {
                    let ctx = RequestContext::from_client_addr("127.0.0.1:40101".parse().unwrap());
                    coord_bg
                        .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                        .await
                })
            };
            wakeup.wait_entered(2, Duration::from_secs(10));
            wait_until(Duration::from_secs(10), || {
                coord.hold_stats().global_held_conns == 1
            });

            let ep2_b = {
                let pool_bg = Arc::clone(&pool);
                let coord_bg = Arc::clone(&coord);
                tokio::spawn(async move {
                    let ctx = RequestContext::from_client_addr("127.0.0.1:40102".parse().unwrap());
                    coord_bg
                        .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                        .await
                })
            };
            wakeup.wait_entered(3, Duration::from_secs(10));
            wait_until(Duration::from_secs(10), || {
                coord.hold_stats().global_held_conns == 2
            });

            // Episode 1's Initial wake (call 0) now fails late.
            wakeup.release(0, Err(WakeupError("stale ep1 failure".into())));
            wakeup.wait_exited(0, Duration::from_secs(10));
            // Wait for call 0's spawn_blocking closure to finish applying (or ignoring) its result:
            // strong_count == 1 (local) + 1 (guard) + 1 (coord) + 2 (still-blocked calls 1 & 2) == 5.
            wait_until(Duration::from_secs(10), || Arc::strong_count(&wakeup) == 5);

            // Episode 2's holds must still be waiting and free of errors.
            assert_eq!(coord.hold_stats().global_held_conns, 2);
            {
                let st = coord.inner.state.lock().unwrap();
                let entry = st.services.get("svc-late-fail").expect("ep2 entry present");
                assert_eq!(entry.held, 2);
                assert!(entry.wake_gen.is_some());
                assert!(entry.wake_error.is_none());
            }

            // A replica appears: both episode 2 holds are served.
            pool.add_replica(JobId::new(1, 10), "127.0.0.1:41100".parse().unwrap());
            coord.notify_replica_ready("svc-late-fail");
            assert!(ep2_a.await.unwrap().is_ok());
            assert!(ep2_b.await.unwrap().is_ok());

            wakeup.release(1, Ok(()));
            wakeup.release(2, Ok(()));
            wakeup.wait_exited(1, Duration::from_secs(10));
            wakeup.wait_exited(2, Duration::from_secs(10));
            assert_eq!(coord.hold_stats(), HoldStats::default());
        });
    }

    #[test]
    fn scale_from_zero_late_failure_with_no_holds_leaves_no_state() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test tokio runtime");

        rt.block_on(async {
            let pool = Arc::new(ServicePool::new(
                "svc-late-empty".into(),
                1,
                1,
                BalancingPolicy::LeastInFlight,
                true,
            ));
            let wakeup = Arc::new(GatedWakeup::new());
            let _close = CloseGatedWakeupGuard(Arc::clone(&wakeup));
            let coord = Arc::new(ScaleFromZeroCoordinator::new(
                ScaleFromZeroConfig {
                    cold_start_timeout: Duration::from_secs(10),
                    ..ScaleFromZeroConfig::default()
                },
                Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
            ));

            // Episode 1 starts and blocks inside call 0.
            let ep1 = {
                let pool_bg = Arc::clone(&pool);
                let coord_bg = Arc::clone(&coord);
                tokio::spawn(async move {
                    let ctx = RequestContext::from_client_addr("127.0.0.1:40200".parse().unwrap());
                    coord_bg
                        .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                        .await
                })
            };
            wakeup.wait_entered(1, Duration::from_secs(10));
            wait_until(Duration::from_secs(10), || {
                coord.hold_stats().global_held_conns == 1
            });

            // End episode 1 before call 0 finishes.
            ep1.abort();
            let _ = ep1.await;
            wait_until(Duration::from_secs(10), || {
                coord.hold_stats() == HoldStats::default()
            });

            // Public notify_wakeup_failed with no entry must also be a no-op.
            coord.notify_wakeup_failed("svc-late-empty", "stray failure");
            assert!(coord.inner.state.lock().unwrap().services.is_empty());

            // Call 0 fails late with no active holds.
            wakeup.release(0, Err(WakeupError("late empty failure".into())));
            wakeup.wait_exited(0, Duration::from_secs(10));
            // strong_count == 1 (local) + 1 (guard) + 1 (coord) == 3 once spawn_blocking finishes.
            wait_until(Duration::from_secs(10), || Arc::strong_count(&wakeup) == 3);

            assert_eq!(coord.hold_stats(), HoldStats::default());
            assert!(coord.inner.state.lock().unwrap().services.is_empty());

            // A following episode starts clean and succeeds when a replica appears.
            let ep2 = {
                let pool_bg = Arc::clone(&pool);
                let coord_bg = Arc::clone(&coord);
                tokio::spawn(async move {
                    let ctx = RequestContext::from_client_addr("127.0.0.1:40201".parse().unwrap());
                    coord_bg
                        .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                        .await
                })
            };
            let calls = wakeup.wait_entered(2, Duration::from_secs(10));
            assert_eq!(calls[1].1.queued, 1);
            wait_until(Duration::from_secs(10), || {
                coord.hold_stats().global_held_conns == 1
            });

            pool.add_replica(JobId::new(1, 11), "127.0.0.1:41200".parse().unwrap());
            coord.notify_replica_ready("svc-late-empty");
            assert!(ep2.await.unwrap().is_ok());

            wakeup.release(1, Ok(()));
            wakeup.wait_exited(1, Duration::from_secs(10));
            assert_eq!(coord.hold_stats(), HoldStats::default());
            assert!(coord.inner.state.lock().unwrap().services.is_empty());
        });
    }

    #[test]
    fn scale_from_zero_stale_demand_update_is_skipped_after_episode_ends() {
        // One blocking thread lets us hold the Initial wake inside the hook while a
        // DemandUpdate closure sits queued behind it, then end the episode before releasing.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("build test tokio runtime");

        rt.block_on(async {
            let pool = Arc::new(ServicePool::new(
                "svc-stale-update".into(),
                1,
                1,
                BalancingPolicy::LeastInFlight,
                true,
            ));
            let wakeup = Arc::new(GatedWakeup::new());
            let _close = CloseGatedWakeupGuard(Arc::clone(&wakeup));
            let coord = Arc::new(ScaleFromZeroCoordinator::new(
                ScaleFromZeroConfig {
                    cold_start_timeout: Duration::from_secs(10),
                    ..ScaleFromZeroConfig::default()
                },
                Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
            ));

            // Hold 1 starts Initial wake (call 0), occupying the sole blocking thread.
            let h1 = {
                let pool_bg = Arc::clone(&pool);
                let coord_bg = Arc::clone(&coord);
                tokio::spawn(async move {
                    let ctx = RequestContext::from_client_addr("127.0.0.1:40300".parse().unwrap());
                    coord_bg
                        .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                        .await
                })
            };
            wakeup.wait_entered(1, Duration::from_secs(10));
            wait_until(Duration::from_secs(10), || {
                coord.hold_stats().global_held_conns == 1
            });

            // Hold 2 queues a DemandUpdate behind call 0 on the single blocking thread.
            let h2 = {
                let pool_bg = Arc::clone(&pool);
                let coord_bg = Arc::clone(&coord);
                tokio::spawn(async move {
                    let ctx = RequestContext::from_client_addr("127.0.0.1:40301".parse().unwrap());
                    coord_bg
                        .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                        .await
                })
            };
            wait_until(Duration::from_secs(10), || {
                coord.hold_stats().global_held_conns == 2
                    && coord.inner.state.lock().unwrap().in_flight_demand_updates == 1
            });

            // End episode 1 completely while the DemandUpdate is still queued.
            pool.add_replica(JobId::new(1, 12), "127.0.0.1:41300".parse().unwrap());
            coord.notify_replica_ready("svc-stale-update");
            assert!(h1.await.unwrap().is_ok());
            assert!(h2.await.unwrap().is_ok());
            assert_eq!(coord.hold_stats(), HoldStats::default());

            // Release call 0 so the queued DemandUpdate runs, observes stale gen, and skips.
            wakeup.release(0, Ok(()));
            wakeup.wait_exited(0, Duration::from_secs(10));
            wait_until(Duration::from_secs(10), || {
                coord.inner.state.lock().unwrap().in_flight_demand_updates == 0
                    && Arc::strong_count(&wakeup) == 3
            });

            let calls = wakeup.calls();
            assert_eq!(
                calls.len(),
                1,
                "stale demand update after episode ended must be skipped, got {calls:?}"
            );
            assert_eq!(calls[0].1.queued, 1);
        });
    }

    #[test]
    fn scale_from_zero_bounds_concurrent_demand_updates() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test tokio runtime");

        rt.block_on(async {
            let pool_a = Arc::new(ServicePool::new(
                "svc-bound-a".into(),
                1,
                1,
                BalancingPolicy::LeastInFlight,
                true,
            ));
            let pool_b = Arc::new(ServicePool::new(
                "svc-bound-b".into(),
                1,
                1,
                BalancingPolicy::LeastInFlight,
                true,
            ));
            let wakeup = Arc::new(GatedWakeup::new());
            let _close = CloseGatedWakeupGuard(Arc::clone(&wakeup));
            let coord = Arc::new(ScaleFromZeroCoordinator::new(
                ScaleFromZeroConfig {
                    cold_start_timeout: Duration::from_secs(10),
                    max_in_flight_demand_updates: 1,
                    ..ScaleFromZeroConfig::default()
                },
                Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
            ));

            let spawn_hold = |pool: &Arc<ServicePool>, port: u16| {
                let pool_bg = Arc::clone(pool);
                let coord_bg = Arc::clone(&coord);
                tokio::spawn(async move {
                    let ctx =
                        RequestContext::from_client_addr(SocketAddr::from(([127, 0, 0, 1], port)));
                    coord_bg
                        .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                        .await
                })
            };

            // svc-a hold 1: Initial wake (unbounded). Complete it so wake_gen remains active.
            let a1 = spawn_hold(&pool_a, 40401);
            wakeup.wait_entered(1, Duration::from_secs(10));
            wakeup.release(0, Ok(()));
            wakeup.wait_exited(0, Duration::from_secs(10));

            // svc-a hold 2: DemandUpdate occupies the sole demand-update slot (call 1).
            let a2 = spawn_hold(&pool_a, 40402);
            let calls = wakeup.wait_entered(2, Duration::from_secs(10));
            assert_eq!(calls[1].0, "svc-bound-a");
            assert_eq!(calls[1].1.queued, 2);
            assert_eq!(
                coord.inner.state.lock().unwrap().in_flight_demand_updates,
                1
            );

            // svc-b hold 1: Initial wake is never bounded even while the demand-update slot is full.
            let b1 = spawn_hold(&pool_b, 40403);
            let calls = wakeup.wait_entered(3, Duration::from_secs(10));
            assert_eq!(calls[2].0, "svc-bound-b");
            assert_eq!(calls[2].1.queued, 1);
            wakeup.release(2, Ok(()));
            wakeup.wait_exited(2, Duration::from_secs(10));

            // svc-b hold 2: DemandUpdate is dropped and counted without advancing reported_depth.
            let b2 = spawn_hold(&pool_b, 40404);
            wait_until(Duration::from_secs(10), || {
                coord.hold_stats().global_held_conns == 4
            });
            assert_eq!(coord.demand_updates_dropped(), 1);
            assert_eq!(wakeup.calls().len(), 3);

            // Release svc-a's DemandUpdate (call 1) so the slot is freed.
            wakeup.release(1, Ok(()));
            wakeup.wait_exited(1, Duration::from_secs(10));
            wait_until(Duration::from_secs(10), || {
                coord.inner.state.lock().unwrap().in_flight_demand_updates == 0
            });

            // svc-b hold 3: reported_depth remained 1, so queued=3 >= 2*1 now sends a DemandUpdate.
            let b3 = spawn_hold(&pool_b, 40405);
            let calls = wakeup.wait_entered(4, Duration::from_secs(10));
            assert_eq!(calls[3].0, "svc-bound-b");
            assert_eq!(calls[3].1.queued, 3);
            wakeup.release(3, Ok(()));
            wakeup.wait_exited(3, Duration::from_secs(10));

            pool_a.add_replica(JobId::new(1, 20), "127.0.0.1:41400".parse().unwrap());
            pool_b.add_replica(JobId::new(1, 21), "127.0.0.1:41401".parse().unwrap());
            coord.notify_replica_ready("svc-bound-a");
            coord.notify_replica_ready("svc-bound-b");
            for h in [a1, a2, b1, b2, b3] {
                assert!(h.await.unwrap().is_ok());
            }
            wait_until(Duration::from_secs(10), || {
                coord.inner.state.lock().unwrap().in_flight_demand_updates == 0
            });
            assert_eq!(coord.hold_stats(), HoldStats::default());
            assert_eq!(coord.demand_updates_dropped(), 1);
        });
    }

    #[test]
    fn scale_from_zero_per_service_hold_settings_sync() {
        let default_cfg = ScaleFromZeroConfig::default();
        assert_eq!(default_cfg.max_cold_start_timeout, Duration::from_secs(60));
        assert_eq!(
            ScaleFromZeroConfig::with_load_reporter().max_cold_start_timeout,
            Duration::from_secs(600)
        );
        assert_eq!(default_cfg.max_held_per_service_cap, 1024);
        assert_eq!(default_cfg.max_held_connections_global, 4096);

        let ctx = RequestContext::from_client_addr("127.0.0.1:40500".parse().unwrap());

        // 1. Pool hold_timeout shorter than edge default times out at its own value.
        let pool_to = Arc::new(ServicePool::new(
            "svc-sync-timeout".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        pool_to.set_hold_settings(Some(Duration::from_millis(200)), None);
        assert_eq!(pool_to.hold_timeout(), Some(Duration::from_millis(200)));
        assert_eq!(pool_to.max_held(), None);

        let wakeup_to = Arc::new(RecordingWakeup::new(false));
        let coord_to = ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(30),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup_to) as Arc<dyn ReplicaWakeup>,
        );
        let t0 = Instant::now();
        let err = coord_to.acquire_or_hold(&pool_to, 64, &ctx).err();
        let elapsed = t0.elapsed();
        assert_eq!(err, Some(ScaleFromZeroError::ColdStartTimeout));
        assert!(
            elapsed >= Duration::from_millis(150),
            "expected timeout to wait near 200ms (not zero deadline), elapsed={elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "expected timeout well before 30s default, elapsed={elapsed:?}"
        );
        {
            let recorded = wakeup_to.demands.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].wait, Duration::from_millis(200));
        }

        // 2. Pool max_held = 1 refuses the second concurrent request below edge default,
        //    and clamping bounds both pool values and edge defaults to max_cold_start_timeout.
        let pool = Arc::new(ServicePool::new(
            "svc-sync-settings".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        pool.set_hold_settings(Some(Duration::from_secs(600)), Some(1));
        assert_eq!(pool.hold_timeout(), Some(Duration::from_secs(600)));
        assert_eq!(pool.max_held(), Some(1));

        let wakeup = Arc::new(RecordingWakeup::new(false));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                max_cold_start_timeout: Duration::from_secs(45),
                max_held_connections_per_service: 8,
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));

        let pool_bg = Arc::clone(&pool);
        let coord_bg = Arc::clone(&coord);
        let h1 = thread::spawn(move || {
            let ctx1 = RequestContext::from_client_addr("127.0.0.1:40501".parse().unwrap());
            coord_bg.acquire_or_hold(&pool_bg, 64, &ctx1)
        });
        wait_until(Duration::from_secs(10), || {
            coord.hold_stats().global_held_conns == 1 && wakeup.recorded_queued().len() == 1
        });
        assert_eq!(
            wakeup.demands.lock().unwrap()[0].wait,
            Duration::from_secs(45)
        );
        assert_eq!(
            coord.acquire_or_hold(&pool, 64, &ctx).err(),
            Some(ScaleFromZeroError::HoldLimitExceeded)
        );

        let rep = JobId::new(1, 30);
        pool.add_replica(rep, "127.0.0.1:41500".parse().unwrap());
        coord.notify_replica_ready("svc-sync-settings");
        assert!(h1.join().unwrap().is_ok());
        assert_eq!(coord.hold_stats(), HoldStats::default());

        // 3. Clearing hold settings restores edge defaults (cold_start_timeout=10s, max_held=8).
        pool.remove_replica(rep);
        pool.set_hold_settings(None, None);
        assert_eq!(pool.hold_timeout(), None);
        assert_eq!(pool.max_held(), None);

        let mut handles = Vec::new();
        for i in 0..2u16 {
            let pool_bg = Arc::clone(&pool);
            let coord_bg = Arc::clone(&coord);
            handles.push(thread::spawn(move || {
                let ctx_i =
                    RequestContext::from_client_addr(SocketAddr::from(([127, 0, 0, 1], 40510 + i)));
                coord_bg.acquire_or_hold(&pool_bg, 64, &ctx_i)
            }));
        }
        wait_until(Duration::from_secs(10), || {
            coord.hold_stats().global_held_conns == 2 && wakeup.recorded_queued().len() == 3
        });
        {
            let recorded = wakeup.demands.lock().unwrap();
            assert_eq!(recorded[1].wait, Duration::from_secs(10));
            assert_eq!(recorded[2].wait, Duration::from_secs(10));
        }

        pool.add_replica(JobId::new(1, 31), "127.0.0.1:41501".parse().unwrap());
        coord.notify_replica_ready("svc-sync-settings");
        for h in handles {
            assert!(h.join().unwrap().is_ok());
        }
        assert_eq!(coord.hold_stats(), HoldStats::default());

        // 4. Edge default cold_start_timeout above max_cold_start_timeout is also clamped.
        let pool_cfg_clamp = Arc::new(ServicePool::new(
            "svc-cfg-clamp".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let wakeup_cfg_clamp = Arc::new(RecordingWakeup::new(false));
        let coord_cfg_clamp = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(600),
                max_cold_start_timeout: Duration::from_secs(40),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup_cfg_clamp) as Arc<dyn ReplicaWakeup>,
        ));
        let pool_bg = Arc::clone(&pool_cfg_clamp);
        let coord_bg = Arc::clone(&coord_cfg_clamp);
        let h_clamp = thread::spawn(move || {
            let ctx_c = RequestContext::from_client_addr("127.0.0.1:40520".parse().unwrap());
            coord_bg.acquire_or_hold(&pool_bg, 64, &ctx_c)
        });
        wait_until(Duration::from_secs(10), || {
            coord_cfg_clamp.hold_stats().global_held_conns == 1
                && wakeup_cfg_clamp.recorded_queued().len() == 1
        });
        assert_eq!(
            wakeup_cfg_clamp.demands.lock().unwrap()[0].wait,
            Duration::from_secs(40)
        );
        pool_cfg_clamp.add_replica(JobId::new(1, 32), "127.0.0.1:41502".parse().unwrap());
        coord_cfg_clamp.notify_replica_ready("svc-cfg-clamp");
        assert!(h_clamp.join().unwrap().is_ok());
        assert_eq!(coord_cfg_clamp.hold_stats(), HoldStats::default());
    }

    #[test]
    fn scale_from_zero_max_held_per_service_cap_clamps_pool_and_default() {
        let ctx = RequestContext::from_client_addr("127.0.0.1:40600".parse().unwrap());

        // 1. Pool max_held above max_held_per_service_cap is clamped to the cap.
        let pool = Arc::new(ServicePool::new(
            "svc-cap-pool".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        pool.set_hold_settings(None, Some(5_000));
        assert_eq!(pool.max_held(), Some(5_000));

        let wakeup = Arc::new(RecordingWakeup::new(false));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                max_held_connections_per_service: 1,
                max_held_per_service_cap: 2,
                max_held_connections_global: 16,
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));

        let mut handles = Vec::new();
        for i in 0..2u16 {
            let pool_bg = Arc::clone(&pool);
            let coord_bg = Arc::clone(&coord);
            handles.push(thread::spawn(move || {
                let ctx_i =
                    RequestContext::from_client_addr(SocketAddr::from(([127, 0, 0, 1], 40610 + i)));
                coord_bg.acquire_or_hold(&pool_bg, 64, &ctx_i)
            }));
        }
        wait_until(Duration::from_secs(10), || {
            coord.hold_stats().global_held_conns == 2
        });
        assert_eq!(
            coord.acquire_or_hold(&pool, 64, &ctx).err(),
            Some(ScaleFromZeroError::HoldLimitExceeded)
        );
        assert_eq!(coord.hold_stats().global_held_conns, 2);

        pool.add_replica(JobId::new(1, 40), "127.0.0.1:41600".parse().unwrap());
        coord.notify_replica_ready("svc-cap-pool");
        for h in handles {
            assert!(h.join().unwrap().is_ok());
        }
        assert_eq!(coord.hold_stats(), HoldStats::default());

        // 2. Edge default max_held_connections_per_service above cap is also clamped.
        let pool_def = Arc::new(ServicePool::new(
            "svc-cap-default".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let wakeup_def = Arc::new(RecordingWakeup::new(false));
        let coord_def = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                max_held_connections_per_service: 10,
                max_held_per_service_cap: 1,
                max_held_connections_global: 16,
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup_def) as Arc<dyn ReplicaWakeup>,
        ));
        let pool_bg = Arc::clone(&pool_def);
        let coord_bg = Arc::clone(&coord_def);
        let h_def = thread::spawn(move || {
            let ctx_d = RequestContext::from_client_addr("127.0.0.1:40620".parse().unwrap());
            coord_bg.acquire_or_hold(&pool_bg, 64, &ctx_d)
        });
        wait_until(Duration::from_secs(10), || {
            coord_def.hold_stats().global_held_conns == 1
        });
        assert_eq!(
            coord_def.acquire_or_hold(&pool_def, 64, &ctx).err(),
            Some(ScaleFromZeroError::HoldLimitExceeded)
        );
        pool_def.add_replica(JobId::new(1, 41), "127.0.0.1:41601".parse().unwrap());
        coord_def.notify_replica_ready("svc-cap-default");
        assert!(h_def.join().unwrap().is_ok());
        assert_eq!(coord_def.hold_stats(), HoldStats::default());
    }

    #[test]
    fn scale_from_zero_lowering_max_held_below_current_count_rejects_new_and_drains_existing() {
        let pool = Arc::new(ServicePool::new(
            "svc-lower-max-held".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        pool.set_hold_settings(None, Some(3));

        let wakeup = Arc::new(RecordingWakeup::new(false));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                max_held_connections_per_service: 8,
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));

        let mut handles = Vec::new();
        for i in 0..3u16 {
            let pool_bg = Arc::clone(&pool);
            let coord_bg = Arc::clone(&coord);
            handles.push(thread::spawn(move || {
                let ctx_i =
                    RequestContext::from_client_addr(SocketAddr::from(([127, 0, 0, 1], 40700 + i)));
                coord_bg.acquire_or_hold(&pool_bg, 64, &ctx_i)
            }));
        }
        wait_until(Duration::from_secs(10), || {
            coord.hold_stats().global_held_conns == 3 && wakeup.recorded_queued().len() == 2
        });

        // Lower max_held below the 3 currently held requests.
        pool.set_hold_settings(None, Some(1));

        // New arrivals are rejected cleanly without perturbing existing hold counters.
        let ctx_new = RequestContext::from_client_addr("127.0.0.1:40799".parse().unwrap());
        assert_eq!(
            coord.acquire_or_hold(&pool, 64, &ctx_new).err(),
            Some(ScaleFromZeroError::HoldLimitExceeded)
        );
        assert_eq!(coord.hold_stats().global_held_conns, 3);
        assert_eq!(coord.hold_stats().global_held_bytes, 3 * 64);

        // Existing 3 holds all finish when a replica becomes ready.
        pool.add_replica(JobId::new(1, 50), "127.0.0.1:41700".parse().unwrap());
        coord.notify_replica_ready("svc-lower-max-held");
        for h in handles {
            assert!(h.join().unwrap().is_ok());
        }
        assert_eq!(coord.hold_stats(), HoldStats::default());
    }
}
